//! Run output publication: files, plots, text and JSON become ordinary
//! Artifact Cards, and declarable Cards become exact Run associations.
//!
//! Every helper publishes through the shared [`Cards`] declaration path and
//! then queues the Run association. Queue capacity is reserved before
//! anything is published, so a published Card's exact reference is always
//! returned: a later delivery failure surfaces on the next call and on
//! `end`, and the returned reference attaches again without republishing.

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use wyrd_spec::card::artifact::ArtifactSpec;
use wyrd_spec::envelope::{CardKind, Metadata};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{validate_context, validate_logical_path};
use wyrd_spec::ids::CardName;
use wyrd_spec::metadata::{Annotations, Labels};
use wyrd_spec::reference::CardRef;

use super::{CardAssociation, CardRole, ExperimentRun, RunId};
use crate::authoring::CardDefinition;
use crate::cards::Cards;

/// What [`ExperimentRun::log_artifact`] attaches: a local file or directory
/// to publish, or an Artifact already published.
#[derive(Debug, Clone)]
pub enum ArtifactSource {
    /// A regular file or a directory of regular files.
    Path(PathBuf),
    /// An exact Artifact reference, attached without uploading again.
    Card(CardRef),
}

impl From<PathBuf> for ArtifactSource {
    /// The file or directory at `path`.
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&Path> for ArtifactSource {
    /// The file or directory at `path`.
    fn from(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }
}

impl From<CardRef> for ArtifactSource {
    /// The published Artifact `card`.
    fn from(card: CardRef) -> Self {
        Self::Card(card)
    }
}

/// What [`ExperimentRun::log_card`] links: an authored Card to declare, or
/// an exact reference to a Card already registered.
#[derive(Debug, Clone)]
pub enum LoggedCard {
    /// An exact reference, linked as is.
    Exact(CardRef),
    /// An authored Card, declared through the ordinary Cards path first.
    Card(Box<CardDefinition>),
}

impl From<CardRef> for LoggedCard {
    /// The registered Card `card`.
    fn from(card: CardRef) -> Self {
        Self::Exact(card)
    }
}

impl<T: Into<CardDefinition>> From<T> for LoggedCard {
    /// The authored Card `card`.
    fn from(card: T) -> Self {
        Self::Card(Box::new(card.into()))
    }
}

impl ExperimentRun {
    /// Attach a file, directory or published Artifact to the Run at the
    /// Run-relative logical path `path`, and return its exact Artifact
    /// reference.
    ///
    /// A local file or directory is published as an ordinary Artifact Card
    /// named for this Run and `path`; `path` defaults to its basename. A
    /// directory is one collection that keeps each file's path relative to
    /// it. Publishing the same content at the same path again declares
    /// nothing new and returns the snapshot already published; changed
    /// content is a new version, and earlier snapshots stay associated. An
    /// exact Artifact reference is attached as is, without uploading it
    /// again; `path` defaults to its Card name. The association is queued
    /// once the Artifact is Active and delivered like any record.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an unsafe path, a
    /// source without a usable basename, or a reference to another kind;
    /// `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the error that
    /// stopped an earlier delivery, before anything is published; and the
    /// Cards path's own errors when the upload is refused.
    pub async fn log_artifact(
        &self,
        source: impl Into<ArtifactSource>,
        path: Option<&str>,
    ) -> Result<CardRef, WyrdError> {
        match source.into() {
            ArtifactSource::Card(card) => {
                if card.kind != CardKind::Artifact {
                    return Err(WyrdError::experiment_invalid_input(
                        "artifact",
                        "an attached reference names an Artifact Card",
                    ));
                }
                let path = path.unwrap_or_else(|| card.name.as_str()).to_owned();
                validate_logical_path(&path)?;
                self.writer.reserve()?.queue(output(card.clone(), path));
                Ok(card)
            }
            ArtifactSource::Path(source) => {
                let path = match path {
                    Some(path) => path.to_owned(),
                    None => source
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            WyrdError::experiment_invalid_input(
                                "artifact.path",
                                "a source without a UTF-8 basename needs an explicit path",
                            )
                        })?,
                };
                validate_logical_path(&path)?;
                let kind = if source.is_dir() { "directory" } else { "file" };
                self.publish(&source, &path, kind).await
            }
        }
    }

    /// Publish a rendered PNG or JPEG `image` as an Artifact at `path`,
    /// which ends in `.png`, `.jpg` or `.jpeg` matching the image's
    /// encoding, and return its exact reference. Snapshots follow
    /// [`Self::log_artifact`].
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an unsafe path, an
    /// unsupported extension, or bytes that are not an image of that
    /// encoding, before anything is published; otherwise as
    /// [`Self::log_artifact`].
    pub async fn log_plot(&self, image: &[u8], path: &str) -> Result<CardRef, WyrdError> {
        validate_logical_path(path)?;
        let extension = path
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase());
        let encoding = match extension.as_deref() {
            Some("png") => Encoding::Png,
            Some("jpg" | "jpeg") => Encoding::Jpeg,
            _ => {
                return Err(WyrdError::experiment_invalid_input(
                    "plot.path",
                    "a plot path ends in .png, .jpg or .jpeg",
                ));
            }
        };
        let owned = image.to_vec();
        let decoded = tokio::task::spawn_blocking(move || encoding.decodes(&owned))
            .await
            .map_err(|error| WyrdError::internal(format!("image decoding stopped: {error}")))?;
        if !decoded {
            return Err(WyrdError::experiment_invalid_input(
                "plot.image",
                "the bytes do not decode as the image encoding the path's extension names",
            ));
        }
        self.publish_bytes(image, path, "plot").await
    }

    /// Publish the rendered PNG or JPEG image file `file` at `path`, as
    /// [`Self::log_plot`] publishes its bytes. The file is read off the
    /// async workers.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a file that cannot be
    /// read, before anything is published; otherwise as [`Self::log_plot`].
    pub async fn log_plot_file(
        &self,
        file: impl AsRef<Path>,
        path: &str,
    ) -> Result<CardRef, WyrdError> {
        let file = file.as_ref();
        let image = tokio::fs::read(file).await.map_err(|error| {
            WyrdError::experiment_invalid_input(
                "plot.file",
                format!("{} cannot be read: {error}", file.display()),
            )
        })?;
        self.log_plot(&image, path).await
    }

    /// Publish `text` as an Artifact at `path` and return its exact
    /// reference. The text is stored as given; nothing in it is rendered or
    /// executed. Snapshots follow [`Self::log_artifact`].
    ///
    /// # Errors
    /// As [`Self::log_artifact`].
    pub async fn log_text(&self, text: &str, path: &str) -> Result<CardRef, WyrdError> {
        validate_logical_path(path)?;
        self.publish_bytes(text.as_bytes(), path, "text").await
    }

    /// Publish `value` as a JSON document at `path`, which ends in `.json`,
    /// and return its exact reference. Snapshots follow
    /// [`Self::log_artifact`].
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an unsafe path or one
    /// without the `.json` extension; otherwise as [`Self::log_artifact`].
    pub async fn log_json(
        &self,
        value: &serde_json::Value,
        path: &str,
    ) -> Result<CardRef, WyrdError> {
        validate_logical_path(path)?;
        if !path.to_ascii_lowercase().ends_with(".json") {
            return Err(WyrdError::experiment_invalid_input(
                "json.path",
                "a JSON output path ends in .json",
            ));
        }
        let document = serde_json::to_vec_pretty(value)
            .map_err(|error| WyrdError::internal(format!("JSON output: {error}")))?;
        self.publish_bytes(&document, path, "json").await
    }

    /// Link a Card to the Run as an `input` or `output` for the optional
    /// purpose `context`, and return its exact reference.
    ///
    /// An exact reference is linked as is. An authored Card is declared
    /// first through the ordinary Cards path, under the registry's version
    /// rules, and the reference it registered as is linked. The association
    /// is queued and delivered like any record.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid context,
    /// `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the error that
    /// stopped an earlier delivery, before anything is declared; and the
    /// declaration's own errors.
    pub async fn log_card(
        &self,
        card: impl Into<LoggedCard>,
        role: CardRole,
        context: Option<&str>,
    ) -> Result<CardRef, WyrdError> {
        self.link(card.into(), None, role, context).await
    }

    /// Link a Data Card to the Run, as [`Self::log_card`] does.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a Card of another
    /// kind; otherwise as [`Self::log_card`].
    pub async fn log_data(
        &self,
        card: impl Into<LoggedCard>,
        role: CardRole,
        context: Option<&str>,
    ) -> Result<CardRef, WyrdError> {
        self.link(card.into(), Some(CardKind::Data), role, context)
            .await
    }

    /// Link `card`, refused unless it is a `kind` Card when one is named.
    ///
    /// # Errors
    /// As [`Self::log_data`].
    async fn link(
        &self,
        card: LoggedCard,
        kind: Option<CardKind>,
        role: CardRole,
        context: Option<&str>,
    ) -> Result<CardRef, WyrdError> {
        let actual = match &card {
            LoggedCard::Exact(card) => &card.kind,
            LoggedCard::Card(card) => card.kind(),
        };
        if let Some(kind) = kind
            && actual != &kind
        {
            return Err(WyrdError::experiment_invalid_input(
                "card",
                format!(
                    "expected a {} Card, got {}",
                    kind.wire_name(),
                    actual.wire_name()
                ),
            ));
        }
        if let Some(context) = context {
            validate_context(context)?;
        }
        let reservation = self.writer.reserve()?;
        let card = match card {
            LoggedCard::Exact(card) => card,
            LoggedCard::Card(card) => self.cards().await?.declare(*card).await?.root,
        };
        reservation.queue(CardAssociation {
            card: card.clone(),
            role,
            context: context.map(str::to_owned),
            path: None,
        });
        Ok(card)
    }

    /// Write `content` to a scratch file named for `path`'s last segment and
    /// publish it as [`Self::publish`] does.
    ///
    /// # Errors
    /// As [`Self::publish`], and an internal error when the scratch file
    /// cannot be written.
    async fn publish_bytes(
        &self,
        content: &[u8],
        path: &str,
        kind: &str,
    ) -> Result<CardRef, WyrdError> {
        let scratch = tempfile::tempdir()
            .map_err(|error| WyrdError::internal(format!("output scratch directory: {error}")))?;
        let name = path.rsplit('/').next().unwrap_or(path);
        let file = scratch.path().join(name);
        tokio::fs::write(&file, content)
            .await
            .map_err(|error| WyrdError::internal(format!("output scratch file: {error}")))?;
        self.publish(&file, path, kind).await
    }

    /// Publish `source` as the Artifact this Run names for `path`, then
    /// queue its output association at `path`. Room for the association is
    /// held first, so a published Artifact's reference is always returned.
    ///
    /// # Errors
    /// Returns the queue's refusal before anything is published, and the
    /// Cards path's upload errors.
    async fn publish(&self, source: &Path, path: &str, kind: &str) -> Result<CardRef, WyrdError> {
        let reservation = self.writer.reserve()?;
        let metadata = Metadata {
            name: artifact_name(&self.run_id, path),
            version: None,
            bump: None,
            uid: None,
            labels: Labels::new(),
            annotations: Annotations::new(),
            spec_hash: None,
            artifact_hash: None,
            origin: None,
        };
        let spec = ArtifactSpec {
            artifact_kind: kind.to_owned(),
            ..ArtifactSpec::default()
        };
        let card = self
            .cards()
            .await?
            .upload_artifact(source, metadata, spec, false)
            .await?;
        reservation.queue(output(card.clone(), path.to_owned()));
        Ok(card)
    }

    /// The registry handle, connected through this Run's client on first use.
    ///
    /// # Errors
    /// Returns the connection's error.
    async fn cards(&self) -> Result<&Cards, WyrdError> {
        self.cards
            .get_or_try_init(|| Cards::connect_with(&self.client))
            .await
    }
}

/// The output association of the Artifact `card` at `path`.
fn output(card: CardRef, path: String) -> CardAssociation {
    CardAssociation {
        card,
        role: CardRole::Output,
        context: None,
        path: Some(path),
    }
}

/// The Artifact name of output `path` of Run `run_id`: a digest of the
/// pair, so distinct Runs and paths never share a name and repeated
/// snapshots of one path are versions of one Card, then a readable form of
/// the path, within the 64-character name limit.
fn artifact_name(run_id: &RunId, path: &str) -> CardName {
    let digest = hex::encode(Sha256::digest(format!("{run_id}/{path}")));
    let readable: String = path
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .take(47)
        .collect();
    CardName::new(format!("run-{}-{readable}", &digest[..12]))
        .expect("lowercase letters, digits and '-' after 'run-' within 64 characters form a name")
}

/// An image encoding a plot is published in.
#[derive(Debug, Clone, Copy)]
enum Encoding {
    /// Portable Network Graphics.
    Png,
    /// JPEG.
    Jpeg,
}

impl Encoding {
    /// Whether `image` decodes completely as this encoding, under each
    /// decoder's default memory limits. Decoding is CPU work; callers run
    /// it off the async workers.
    fn decodes(self, image: &[u8]) -> bool {
        match self {
            Self::Png => png::Decoder::new(std::io::Cursor::new(image))
                .read_info()
                .and_then(|mut reader| {
                    let mut pixels = vec![0; reader.output_buffer_size().unwrap_or(0)];
                    reader.next_frame(&mut pixels)
                })
                .is_ok(),
            Self::Jpeg => jpeg_decoder::Decoder::new(image).decode().is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Encoding, artifact_name};
    use wyrd_spec::vala::ids::RunId;

    /// Output names are valid, distinct per Run and path, and stable for
    /// repeated snapshots of one path.
    #[test]
    fn output_names_are_stable_per_run_and_path() {
        let run = RunId::new();
        let long = "a/".repeat(60) + "roc.png";
        let name = artifact_name(&run, &long);
        assert!(name.as_str().len() <= 64);
        assert_eq!(
            artifact_name(&run, "plots/roc.png"),
            artifact_name(&run, "plots/roc.png")
        );
        assert_ne!(
            artifact_name(&run, "plots/roc.png"),
            artifact_name(&run, "plots/pr.png")
        );
        assert_ne!(
            artifact_name(&run, "plots/roc.png"),
            artifact_name(&RunId::new(), "plots/roc.png")
        );
    }

    /// A complete PNG decodes; its truncated prefix and a PNG read as JPEG
    /// do not.
    #[test]
    fn images_decode_only_as_their_own_encoding() {
        let png = hex::decode(
            "89504e470d0a1a0a0000000d49484452000000020000000108020000007b40e8dd0000000f49444154789c63e43a21c7c0c0000004aa00f2c8dcfebd0000000049454e44ae426082",
        )
        .expect("valid hex");
        assert!(Encoding::Png.decodes(&png));
        assert!(!Encoding::Png.decodes(&png[..40]));
        assert!(!Encoding::Jpeg.decodes(&png));
        assert!(!Encoding::Jpeg.decodes(&[0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9]));
    }
}
