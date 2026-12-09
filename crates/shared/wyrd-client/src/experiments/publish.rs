//! Run output publication: files, plots, text and JSON become ordinary
//! Artifact Cards, and declarable Cards become exact Run Card links.
//!
//! Every helper publishes through the shared [`Cards`] declaration path and
//! then queues the Run artifact reference (`storage_path`) or Card link.
//! Uploaded logical paths and their SHA-256 digests are remembered on the
//! handle so repeating an unchanged upload returns the remembered reference
//! without uploading or re-enqueuing again. Queue capacity is reserved before
//! anything is published, so a published Card's exact reference is always
//! returned: a later delivery failure surfaces on the next call and on
//! `end`, and the returned reference attaches again without republishing.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::cards::CardSelector;
use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use wyrd_spec::card::artifact::ArtifactSpec;
use wyrd_spec::envelope::{CardKind, Metadata};
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{RecordArtifact, validate_logical_path};
use wyrd_spec::ids::CardName;
use wyrd_spec::metadata::{Annotations, Labels};
use wyrd_spec::reference::CardRef;

use super::{ExperimentRun, RunId, UploadedArtifact};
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
    /// it. Repeating an unchanged upload at the same logical path on this
    /// handle returns the remembered reference without uploading or
    /// re-enqueuing; changed content publishes a new snapshot and updates the
    /// remembered reference. An exact Artifact reference is attached as is,
    /// without uploading it again; `path` defaults to its Card name.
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
                self.writer.check_failed()?;
                let resolved = self.resolve_card_storage_paths(&card, &path).await?;
                let reservation = self.writer.reserve_n(resolved.len())?;
                reservation.queue_artifacts(resolved);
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

    /// Link a registered or authored Card to the Run and return its exact
    /// reference.
    ///
    /// An exact reference is linked as is. An authored Card is declared
    /// first through the ordinary Cards path, under the registry's version
    /// rules, and the reference it registered as is linked. The link is
    /// queued and delivered like any record.
    ///
    /// # Errors
    /// Returns `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the
    /// error that stopped an earlier delivery, before anything is declared;
    /// and the declaration's own errors.
    pub async fn log_card(&self, card: impl Into<LoggedCard>) -> Result<CardRef, WyrdError> {
        self.link(card.into(), None).await
    }

    /// Link a Data Card to the Run, as [`Self::log_card`] does.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a Card of another
    /// kind; otherwise as [`Self::log_card`].
    pub async fn log_data(&self, card: impl Into<LoggedCard>) -> Result<CardRef, WyrdError> {
        self.link(card.into(), Some(CardKind::Data)).await
    }

    /// Link `card`, refused unless it is a `kind` Card when one is named.
    ///
    /// # Errors
    /// As [`Self::log_data`].
    async fn link(&self, card: LoggedCard, kind: Option<CardKind>) -> Result<CardRef, WyrdError> {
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
        let reservation = self.writer.reserve()?;
        let card = match card {
            LoggedCard::Exact(card) => card,
            LoggedCard::Card(card) => self.cards().await?.declare(*card).await?.root,
        };
        reservation.queue_card(card.clone());
        Ok(card)
    }

    /// Hash `content`, return the remembered reference if unchanged at `path`,
    /// or write `content` to a scratch file and publish it.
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
        self.writer.check_failed()?;
        let digest = hex::encode(Sha256::digest(content));
        if let Some(card) = self.cached_upload(path, &digest) {
            return Ok(card);
        }
        let scratch = tempfile::tempdir()
            .map_err(|error| WyrdError::internal(format!("output scratch directory: {error}")))?;
        let name = path.rsplit('/').next().unwrap_or(path);
        let file = scratch.path().join(name);
        tokio::fs::write(&file, content)
            .await
            .map_err(|error| WyrdError::internal(format!("output scratch file: {error}")))?;
        self.publish_single_file(&file, path, kind, digest).await
    }

    /// Publish `source` as the Artifact this Run names for `path`, skipping
    /// unchanged uploads remembered on this handle, then queue its artifact
    /// reference(s).
    ///
    /// # Errors
    /// Returns the queue's refusal before anything is published, and the
    /// Cards path's upload errors.
    async fn publish(&self, source: &Path, path: &str, kind: &str) -> Result<CardRef, WyrdError> {
        self.writer.check_failed()?;
        if source.is_dir() {
            self.publish_directory(source, path, kind).await
        } else {
            let owned = source.to_path_buf();
            let digest = tokio::task::spawn_blocking(move || sha256_file(&owned))
                .await
                .map_err(|error| WyrdError::internal(format!("artifact hashing stopped: {error}")))?
                .map_err(|error| {
                    WyrdError::experiment_invalid_input(
                        "artifact",
                        format!("{} cannot be read: {error}", source.display()),
                    )
                })?;
            if let Some(card) = self.cached_upload(path, &digest) {
                return Ok(card);
            }
            self.publish_single_file(source, path, kind, digest).await
        }
    }

    /// Publish one single file at `source` for logical `path` with precomputed
    /// lowercase hex `digest`.
    ///
    /// # Errors
    /// Returns the queue's refusal before anything is published, and the
    /// Cards path's upload errors.
    async fn publish_single_file(
        &self,
        source: &Path,
        path: &str,
        kind: &str,
        digest: String,
    ) -> Result<CardRef, WyrdError> {
        let reservation = self.writer.reserve()?;
        let (metadata, spec) = self.artifact_declaration(path, kind);
        let (card, objects) = self
            .cards()
            .await?
            .upload_artifact_with_objects(source, metadata, spec, false)
            .await?;
        let (storage_path, card_inventory) = if let Some((rel, stored)) = objects.into_iter().next()
        {
            let sp = stored.storage_path;
            (sp.clone(), Some(vec![(rel.as_str().to_owned(), sp)]))
        } else {
            let resolved = self.resolve_card_storage_paths(&card, path).await?;
            match resolved.into_iter().next() {
                Some(RecordArtifact::File { storage_path, .. }) => (storage_path, None),
                _ => {
                    return Err(WyrdError::internal(
                        "published artifact returned no stored object path",
                    ));
                }
            }
        };
        if let (Some(uid), Some(inventory)) = (card.uid.clone(), card_inventory) {
            self.uploaded_cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(uid, inventory);
        }
        reservation.queue_artifact(RecordArtifact::File {
            path: path.to_owned(),
            storage_path: storage_path.clone(),
        });
        self.remember_upload(
            path.to_owned(),
            UploadedArtifact {
                sha256: digest,
                card: card.clone(),
                storage_path,
            },
        );
        Ok(card)
    }

    /// Publish a directory `source` at logical prefix `path`, skipping the
    /// upload when every file in `source` matches the remembered cache.
    ///
    /// # Errors
    /// Returns the queue's refusal before anything is published, and the
    /// Cards path's upload errors.
    async fn publish_directory(
        &self,
        source: &Path,
        path: &str,
        kind: &str,
    ) -> Result<CardRef, WyrdError> {
        let owned = source.to_path_buf();
        let files = tokio::task::spawn_blocking(move || hash_directory(&owned))
            .await
            .map_err(|error| WyrdError::internal(format!("directory hashing stopped: {error}")))?
            .map_err(|error| {
                WyrdError::experiment_invalid_input(
                    "artifact",
                    format!("{} cannot be read: {error}", source.display()),
                )
            })?;
        if !files.is_empty()
            && let Some(card) = self.cached_directory_upload(path, &files)
        {
            return Ok(card);
        }
        let reservation = self.writer.reserve_n(files.len().max(1))?;
        let (metadata, spec) = self.artifact_declaration(path, kind);
        let (card, objects) = self
            .cards()
            .await?
            .upload_artifact_with_objects(source, metadata, spec, false)
            .await?;
        let artifacts: Vec<RecordArtifact> = if objects.is_empty() {
            self.resolve_card_storage_paths(&card, path).await?
        } else {
            let mut inventory = Vec::with_capacity(objects.len());
            let mut records = Vec::with_capacity(objects.len());
            for (rel, stored) in objects {
                inventory.push((rel.as_str().to_owned(), stored.storage_path.clone()));
                records.push(RecordArtifact::File {
                    path: format!("{path}/{}", rel.as_str()),
                    storage_path: stored.storage_path,
                });
            }
            if let Some(uid) = card.uid.clone() {
                self.uploaded_cards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(uid, inventory);
            }
            records
        };
        for artifact in &artifacts {
            if let RecordArtifact::File {
                path: logical_path,
                storage_path,
            } = artifact
                && let Some(rel) = logical_path.strip_prefix(&format!("{path}/"))
                && let Some(digest) = files.get(rel)
            {
                self.remember_upload(
                    logical_path.clone(),
                    UploadedArtifact {
                        sha256: digest.clone(),
                        card: card.clone(),
                        storage_path: storage_path.clone(),
                    },
                );
            }
        }
        reservation.queue_artifacts(artifacts);
        Ok(card)
    }

    /// Build the Artifact Card metadata and spec for `path` and `kind`.
    fn artifact_declaration(&self, path: &str, kind: &str) -> (Metadata, ArtifactSpec) {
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
        (metadata, spec)
    }

    /// Return the cached Artifact reference if `path` was already uploaded with
    /// the exact same `sha256`.
    fn cached_upload(&self, path: &str, sha256: &str) -> Option<CardRef> {
        let cache = self
            .uploaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache
            .get(path)
            .filter(|entry| entry.sha256 == sha256)
            .map(|entry| entry.card.clone())
    }

    /// Return the cached Artifact reference if every file in `files` matches
    /// the remembered upload cache under `prefix/` for one consistent Card.
    fn cached_directory_upload(
        &self,
        prefix: &str,
        files: &BTreeMap<String, String>,
    ) -> Option<CardRef> {
        let cache = self
            .uploaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut shared_card: Option<&CardRef> = None;
        for (rel, digest) in files {
            let logical = format!("{prefix}/{rel}");
            let entry = cache.get(&logical)?;
            if entry.sha256 != *digest {
                return None;
            }
            match shared_card {
                None => shared_card = Some(&entry.card),
                Some(card) if card == &entry.card => {}
                Some(_) => return None,
            }
        }
        let card = shared_card?.clone();
        let dir_prefix = format!("{prefix}/");
        let cached_under_prefix = cache
            .keys()
            .filter(|key| key.starts_with(&dir_prefix))
            .count();
        if cached_under_prefix != files.len() {
            return None;
        }
        Some(card)
    }

    /// Remember an uploaded file snapshot in this handle's local cache.
    fn remember_upload(&self, path: String, uploaded: UploadedArtifact) {
        let mut cache = self
            .uploaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(path, uploaded);
    }

    /// Resolve an already-published Artifact Card's file(s) into
    /// [`RecordArtifact::File`] entries under `logical_path`.
    ///
    /// # Errors
    /// Returns the registry read error or an internal error when the tenant
    /// identity or file inventory cannot be resolved.
    async fn resolve_card_storage_paths(
        &self,
        card: &CardRef,
        logical_path: &str,
    ) -> Result<Vec<RecordArtifact>, WyrdError> {
        if let Some(uid) = &card.uid {
            let cached = self
                .uploaded_cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(uid)
                .cloned();
            if let Some(entries) = cached
                && !entries.is_empty()
            {
                let single = entries.len() == 1;
                let mut resolved = Vec::with_capacity(entries.len());
                for (rel, storage_path) in entries {
                    let path = if single {
                        logical_path.to_owned()
                    } else {
                        format!("{logical_path}/{rel}")
                    };
                    validate_logical_path(&path)?;
                    resolved.push(RecordArtifact::File { path, storage_path });
                }
                return Ok(resolved);
            }
        }
        let cards = self.cards().await?;
        let uid = match &card.uid {
            Some(uid) => uid.clone(),
            None => cards
                .get(CardSelector::exact(card.clone()))
                .await?
                .metadata
                .uid
                .ok_or_else(|| WyrdError::internal("resolved Artifact Card has no UID"))?,
        };
        let inventory = cards
            .list_artifacts(CardSelector::uid(card.kind.clone(), uid.clone()))
            .await?;
        if inventory.artifacts.is_empty() {
            return Err(WyrdError::experiment_invalid_input(
                "artifact",
                format!("{card} has no stored files to attach"),
            ));
        }
        let tenant_id = self.tenant_id_for_storage_path().await?;
        let single = inventory.artifacts.len() == 1;
        let mut resolved = Vec::with_capacity(inventory.artifacts.len());
        for entry in inventory.artifacts {
            let rel = entry.relative_path.as_str();
            let path = if single {
                logical_path.to_owned()
            } else {
                format!("{logical_path}/{rel}")
            };
            validate_logical_path(&path)?;
            let storage_path = format!("{tenant_id}/cards/{uid}/{rel}");
            resolved.push(RecordArtifact::File { path, storage_path });
        }
        Ok(resolved)
    }

    /// Derive the caller's data tenant id from the active access token JWT
    /// payload or a previously observed tenant-scoped `storage_path`.
    ///
    /// # Errors
    /// Returns an internal error when neither yields a tenant id.
    async fn tenant_id_for_storage_path(&self) -> Result<String, WyrdError> {
        if let Some(tenant) = self
            .uploaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .find_map(|entry| entry.storage_path.split('/').next().map(str::to_owned))
        {
            return Ok(tenant);
        }
        let token = self.client.access_token().await?;
        jwt_tenant_id(token.expose()).ok_or_else(|| {
            WyrdError::internal(
                "cannot resolve tenant storage path for attached Artifact from access token",
            )
        })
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

/// Extract `principal.tenant_id` from a JWT access token without verifying its
/// signature (the server verifies the token on every request).
fn jwt_tenant_id(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("principal")
        .and_then(|principal| principal.get("tenant_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Compute lowercase hex SHA-256 of one regular file using a fixed 64 KiB
/// read buffer.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Walk `root` and return `(relative_path, lowercase_hex_sha256)` for every
/// regular file beneath it.
fn hash_directory(root: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(rel, sha256_file(&path)?);
            }
        }
    }
    Ok(files)
}

/// The Artifact name of output `path` of Run `run_id`: a digest of the
/// pair, so distinct Runs and paths never share a name and repeated
/// snapshots of one path are versions of one Card, then a readable form of
/// the path, within the 64-character name limit.
pub(super) fn artifact_name(run_id: &RunId, path: &str) -> CardName {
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
