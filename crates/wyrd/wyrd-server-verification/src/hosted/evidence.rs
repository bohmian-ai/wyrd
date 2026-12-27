//! Pinned original evidence read from the execution tenant's storage.
//!
//! [`TenantEvidence`] is the one byte reader for file evidence, registered
//! Artifact files, and Artifact code, and the one citation validator over an
//! execution's pinned input slots. A file is read from the location its
//! completed File upload recorded in the object inventory; an Artifact file
//! is resolved through the registry's authorized, audited Card read and the
//! inventory files its hydration verified. Each File's location
//! and each Artifact's files are resolved once per execution, at admission,
//! and reused by every later selection, read, and workspace; each Artifact
//! use still makes its own audited `card:read` decision. Either read is
//! bounded by the expected length and the file
//! limit and returns bytes only when their length and SHA-256 match, and
//! evidence also only when its sniffed format matches, so a mismatched file
//! can never feed a pass. Every read charges the process memory ledger for
//! its declared size before a byte is fetched, refusing busy when that does
//! not fit, and returns the charge with the bytes as [`Loaded`]. Extraction,
//! citations, Artifact code, and native media read through it. Workspaces
//! and citation checks share verified document bytes within this execution.
//! A workspace streams each download to disk, retaining a charged copy
//! for citation checks only when memory permits.
//! The reader is also the Agent
//! executor's [`EvidenceReader`] and runs `extract` actions
//! ([`TenantEvidence::extract`]). Bound to an execution's state, it also reads the
//! publications that execution's steps accepted, which workspaces stage the
//! same way through `steps.<id>.publications` references.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::{TryFutureExt as _, TryStreamExt as _};
use sha2::Digest as _;
use skald_spec::{MediaFormat, MediaRef, MediaSource};
use vala_verify_agent::EvidenceMedia;
use vala_verify_eval::{ActionOutput, BlockError, EngineError, EvidenceReader, Retained};
use wyrd_extract::{EXTRACT_VERSION, Extraction, Image, Units, locates, quoted};
use wyrd_runtime::resources::{ByteCharge, ByteLedger, Workload};
use wyrd_spec::auth::{CardPermissionScope, Sha256Hex};
use wyrd_spec::card::verifier::InputSlot;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardUid, SlotName};
use wyrd_spec::reference::{CardRef, CardRefIdentity};
use wyrd_spec::registry::StoredArtifactEntry;
use wyrd_spec::storage::StoredObjectRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, InputDeclaration, Locator, Producer, PublicationFile,
};
use wyrd_spec::verification::state::AcceptedPublication;
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path::{self, ValidatedPath};

use super::index::{CitationIndex, Documents, Indexed, TenantIndex};
use super::publications::published_object;
use super::registry::refusal;
use super::workspace::Staging;
use super::{HostedLimits, extract_refused};
use crate::control::service::ScribeRecording;
use crate::domain_state::VerificationState;
use vala_verify::{ClaimRecording, RunState};
use wyrd_server_auth::Caller;
use wyrd_server_registry::cards::service::require_object;
use wyrd_server_registry::cards::{authorize_card_ref, get_card_objects_by_ref_for};
use wyrd_server_registry::storage::inventory::ObjectInventory;

/// An exact Artifact file a tool read beyond the pinned evidence.
struct Consumed {
    /// The file.
    source: InputDeclaration,
    /// The attempt that first read it, when its toolset names one.
    first: Option<Producer>,
}

/// Reads one execution's pinned evidence from its tenant's storage.
pub struct TenantEvidence<W: ClaimRecording = ScribeRecording> {
    /// A test may pause a disk write while the worker owns its descriptor.
    #[cfg(test)]
    before_write: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Server state: the storage every read uses and the registry Artifact
    /// reads resolve against.
    state: VerificationState,
    /// The authority every Artifact read is authorized and audited under;
    /// its tenant is the evidence namespace.
    caller: Caller,
    /// The execution's pinned evidence, the only citable sources: the
    /// caller's declarations and the engine's fixed attachment slots, as
    /// [`EvidenceReader::admit`] receives them. The engine owns that one
    /// backing; this reader keeps only a weak view, so the evidence returns
    /// to the engine uncopied once the run settles. Empty before admission.
    slots: Mutex<Weak<BTreeMap<SlotName, InputDeclaration>>>,
    /// The Verifier's declared slot names, supplied or not, which no
    /// consumed source may take.
    declared_slots: Mutex<BTreeSet<SlotName>>,
    /// Exact Artifact files this execution's tools read beyond its pinned
    /// evidence, each under the `consumed_<n>` slot its issued references
    /// name and with the attempt that first read it;
    /// [`EvidenceReader::consumed`] hands them to the outcome.
    consumed: Mutex<BTreeMap<SlotName, Consumed>>,
    /// Each File's recorded location by declared digest and size, resolved
    /// once for this execution.
    files: Mutex<HashMap<(Sha256Hex, u64), ValidatedPath>>,
    /// Verified source bodies shared by workspace mounts and validation.
    sources: Mutex<Sources>,
    /// Each exact Artifact's UID and files, resolved once for this execution.
    artifacts: Mutex<BTreeMap<ArtifactKey, Arc<ArtifactInventory>>>,
    /// File limits in force.
    limits: HostedLimits,
    /// The execution state whose accepted publications are readable; `None`
    /// for a reader bound to no execution.
    execution: Option<Arc<RunState<W>>>,
    /// The process memory ledger every read is charged to before it runs.
    memory: ByteLedger,
    /// The process Citation Index, which workspaces and citation validation
    /// share for every extractable document this reader verified.
    index: Arc<CitationIndex>,
}

/// Verified evidence bytes and the process memory charge covering them.
///
/// The charge is held for as long as the caller keeps the bytes; dropping
/// it returns the memory, so a caller that moves the bytes elsewhere moves
/// the charge with them.
#[derive(Debug)]
pub struct Loaded {
    /// The verified bytes.
    pub bytes: Vec<u8>,
    /// The process memory charge for `bytes`.
    pub charge: ByteCharge,
}

/// Concurrent readers wait for the same download. Failure or cancellation
/// leaves the cell empty so the next reader can retry.
type Source = Arc<tokio::sync::OnceCell<Arc<Loaded>>>;

/// One execution's bounded set of source downloads. Identity includes the
/// authorized object, since a digest alone cannot prove a second object.
#[derive(Default)]
struct Sources {
    /// Completed and in-flight downloads keyed by object, digest and length.
    entries: HashMap<(String, Sha256Hex, u64), Source>,
    /// Combined declared sizes, including downloads still in flight.
    bytes: u64,
}

/// A verified download writes either to an admitted buffer or to scratch.
enum Destination<'a> {
    /// The entire allocation is covered by the caller's charge.
    Memory(&'a mut Vec<u8>),
    /// Charge one chunk at a time while writing a large file.
    Scratch(StagingFile, &'a mut Option<Loaded>),
}

/// The file owned by a staging worker until the last write completes.
struct StagingFile {
    /// The staged input outside all mounts.
    file: std::fs::File,
    /// Declared after the descriptor so the file closes before scratch returns.
    _staging: Staging,
    /// A deterministic barrier for cancellation tests.
    #[cfg(test)]
    before_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Write for StagingFile {
    /// Forward bytes directly to the open file.
    ///
    /// # Errors
    /// Propagates the filesystem write error.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        if let Some(before_write) = &self.before_write {
            before_write();
        }
        self.file.write(bytes)
    }

    /// Flush the underlying file.
    ///
    /// # Errors
    /// Propagates the filesystem flush error.
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// An exact Artifact reference: its identity and optional pinned UID.
type ArtifactKey = (CardRefIdentity, Option<CardUid>);

impl TenantEvidence {
    /// A reader of `caller`'s tenant evidence under `limits`, whose citable
    /// sources are the evidence [`EvidenceReader::admit`] pins, charging
    /// `memory` and indexing documents through the process `index`. It is bound to no
    /// execution until [`Self::with_execution`].
    #[must_use]
    pub fn new(
        state: VerificationState,
        caller: Caller,
        limits: HostedLimits,
        memory: ByteLedger,
        index: Arc<CitationIndex>,
    ) -> Self {
        Self {
            state,
            caller,
            slots: Mutex::default(),
            #[cfg(test)]
            before_write: None,
            declared_slots: Mutex::default(),
            consumed: Mutex::default(),
            files: Mutex::default(),
            sources: Mutex::default(),
            artifacts: Mutex::default(),
            limits,
            execution: None,
            memory,
            index,
        }
    }

    /// This reader, bound to read the publications `execution` accepted,
    /// whichever way that execution records its claim; `None` keeps it
    /// bound to no execution.
    #[must_use]
    pub fn with_execution<W: ClaimRecording>(
        self,
        execution: Option<Arc<RunState<W>>>,
    ) -> TenantEvidence<W> {
        TenantEvidence {
            #[cfg(test)]
            before_write: self.before_write,
            state: self.state,
            caller: self.caller,
            slots: self.slots,
            declared_slots: self.declared_slots,
            consumed: self.consumed,
            files: self.files,
            sources: self.sources,
            artifacts: self.artifacts,
            limits: self.limits,
            execution,
            memory: self.memory,
            index: self.index,
        }
    }
}

impl<W: ClaimRecording> TenantEvidence<W> {
    /// The Citation Index bound to this reader's tenant and storage, driving
    /// its storage IO on the current runtime.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime.
    pub(super) fn index(&self) -> TenantIndex {
        TenantIndex {
            index: Arc::clone(&self.index),
            storage: Arc::clone(&self.state.storage),
            runtime: tokio::runtime::Handle::current(),
            tenant: self.caller.data_tenant_id,
            limits: self.limits.extract(),
        }
    }

    /// The process memory ledger this reader charges, which inspection of
    /// the bytes it returns charges its working buffers to as well.
    pub(super) fn memory(&self) -> &ByteLedger {
        &self.memory
    }

    /// Every publication `step` accepted in the bound execution's state,
    /// grouped by item, iteration, and attempt and in acceptance order within
    /// an attempt, each with its completed File descriptors; none without a
    /// bound execution. Read from the live state held in memory.
    pub fn publications(&self, step: &TaskId) -> Vec<AcceptedPublication> {
        match &self.execution {
            Some(state) => state.publications(step),
            None => Vec::new(),
        }
    }

    /// One file a publication retains as a stored file to
    /// [stage](Self::stage), located by the completed File descriptor
    /// `object` its acceptance kept, never by an inventory lookup.
    ///
    /// # Errors
    /// [`BlockError::Terminal`] for a descriptor that does not match the
    /// inventory file.
    pub(super) fn published(
        &self,
        file: &PublicationFile,
        object: &StoredObjectRef,
    ) -> Result<StoredFile, BlockError> {
        let object = published_object(self.caller.data_tenant_id, file, object)
            .map_err(|error| terminal(&error.to_string()))?;
        Ok(StoredFile {
            object,
            size: file.size_bytes,
            sha256: file.sha256,
            format: None,
            listed: None,
        })
    }

    /// The tenant whose evidence this reads, whose turn its sandbox
    /// operations wait in.
    #[must_use]
    pub const fn tenant(&self) -> wyrd_spec::DataTenantId {
        self.caller.data_tenant_id
    }

    /// The located units of pinned slot `declaration`, or `None` when it
    /// has none: inline JSON leaves, extracted file units, for a raster
    /// image each page `artifacts.open` serves (a GIF frame or TIFF image),
    /// at least its first, and for another native image its single page,
    /// which a region may cite, and for UTF-8 bytes their
    /// actual lines, the lines `fs.read` and `fs.search` serve, each line
    /// once. An
    /// Artifact file is located as the format `artifacts.open` lists it, by
    /// stored content type or else path extension, so a file with neither
    /// is still citable by line.
    ///
    /// An extractable document's units come from the process Citation
    /// Index, the same canonical output its workspace evidence view serves.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] when the evidence or its index
    /// cannot be read now and [`BlockError::Busy`] when process memory
    /// cannot hold the index; a terminal read or extraction failure yields
    /// `None`.
    async fn located(
        &self,
        declaration: &InputDeclaration,
        documents: &mut Documents<Arc<Units>>,
    ) -> Result<Option<Arc<Units>>, BlockError> {
        let busy = |_| BlockError::Busy {
            reason: "process memory cannot hold the citation locations now".to_owned(),
        };
        let mut found = Units::new(self.memory.empty_charge());
        if let InputDeclaration::Json { value } = declaration {
            found.json(value, "").map_err(busy)?;
            let size = crate::encoded_len(value, true);
            let _pretty = self.memory.try_charge(size).map_err(busy)?;
            let size = usize::try_from(size).map_err(|_| BlockError::Busy {
                reason: "the JSON evidence exceeds addressable memory".to_owned(),
            })?;
            let mut bytes = Vec::with_capacity(size);
            serde_json::to_writer_pretty(&mut bytes, value)
                .map_err(|_| terminal("invalid JSON evidence"))?;
            let text =
                std::str::from_utf8(&bytes).map_err(|_| terminal("invalid JSON evidence"))?;
            found.lines(text).map_err(busy)?;
            return Ok(Some(Arc::new(found)));
        }
        let (file, loaded) = match self.citation_source(declaration).await {
            Ok(source) => source,
            Err(BlockError::Terminal { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let format = file.listed;
        let index = self.index();
        // Move the operation to the blocking worker without a lock or a
        // copy. A cancelled worker keeps its charges until it finishes.
        let mut batch = std::mem::take(documents);
        let (found, batch) = tokio::task::spawn_blocking(move || {
            let bytes = loaded.bytes.as_slice();
            let locate = |indexed: Option<Arc<Indexed>>| {
                if let Some(format) = format.filter(|format| {
                    *format == MediaFormat::Tiff
                        || format.native_kind() == Some(skald_spec::MediaKind::Image)
                }) {
                    let pages = Image::pages(bytes, format).unwrap_or(1).max(1);
                    found.pages(pages).map_err(busy)?;
                } else {
                    if let Some(indexed) = indexed {
                        found.document(&indexed.output, bytes).map_err(busy)?;
                    }
                    if !matches!(found.items().first(), Some((Locator::Lines { .. }, _)))
                        && let Ok(text) = std::str::from_utf8(bytes)
                    {
                        found.lines(text).map_err(busy)?;
                    }
                }
                Ok(Arc::new(found))
            };
            let locations = match format.filter(|format| format.is_extractable()) {
                Some(format) => index.project(bytes, format, &mut batch, None, |output| {
                    locate(output.ok())
                })?,
                None => locate(None)?,
            };
            Ok::<_, BlockError>((locations, batch))
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("citation extraction stopped: {error}"),
        })??;
        *documents = batch;
        Ok(Some(found))
    }

    /// The verified bytes and format of file or Artifact `evidence`.
    ///
    /// A file is the tenant's pinned evidence object; an Artifact file is
    /// resolved through [`Self::file`] and takes its format from its
    /// stored content type. Either way the sniffed format must match.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for JSON or trace evidence, an
    /// Artifact file with no supported content type, a format mismatch,
    /// and [`Self::load`] and [`Self::file`] refusals;
    /// [`BlockError::Retryable`] for a transient storage or registry
    /// failure.
    pub async fn read(
        &self,
        evidence: &InputDeclaration,
    ) -> Result<(Loaded, MediaFormat), BlockError> {
        let file = self.file(evidence).await?;
        let format = file
            .format
            .ok_or_else(|| terminal("the Artifact file has no supported media content type"))?;
        let loaded = self.load(&file).await?;
        loaded.check_format(format)?;
        Ok((loaded, format))
    }

    /// The stored metadata of file or Artifact `evidence`, read without its
    /// bytes: a File's recorded location with its declared size, digest, and
    /// format, or an Artifact file through [`Self::artifact_file`].
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for JSON or trace evidence, and
    /// [`Self::file_object`] and [`Self::artifact_file`] refusals.
    pub(super) async fn file(&self, evidence: &InputDeclaration) -> Result<StoredFile, BlockError> {
        match evidence {
            InputDeclaration::File {
                sha256,
                size_bytes,
                format,
                ..
            } => Ok(StoredFile {
                object: self.file_object(sha256, *size_bytes).await?,
                size: *size_bytes,
                sha256: *sha256,
                format: Some(*format),
                listed: Some(*format),
            }),
            InputDeclaration::Artifact { artifact, path } => {
                self.artifact_file(artifact, path.as_deref()).await
            }
            InputDeclaration::Json { .. } | InputDeclaration::Trace { .. } => Err(terminal(
                "only file and Artifact evidence have readable bytes",
            )),
        }
    }

    /// Stage an authorized file at a new scratch path. Reuse the verified
    /// source for extractable documents when it fits. Other files stream
    /// directly to scratch. Check each mount's own format before installation.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a file over the limit, an absent
    /// object, or a length, digest, or format mismatch,
    /// [`BlockError::Busy`] when process memory cannot hold a chunk now, and
    /// [`BlockError::Retryable`] for another storage or local IO failure.
    #[tracing::instrument(
        level = "debug",
        name = "verification.workspace.stage",
        skip_all,
        fields(bytes = file.size, chunks = tracing::field::Empty)
    )]
    pub(super) async fn stage(
        &self,
        file: &StoredFile,
        sniff: Option<MediaFormat>,
        dest: &Path,
        staging: Staging,
    ) -> Result<(), BlockError> {
        let path = dest.to_owned();
        let custody = staging.clone();
        #[cfg(test)]
        let before_write = self.before_write.clone();
        let out = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::create_new(path).map_err(stage_failed)?;
            Ok::<_, BlockError>(StagingFile {
                file,
                _staging: custody,
                #[cfg(test)]
                before_write,
            })
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("the evidence file open stopped: {error}"),
        })??;
        self.stage_into(file, out, sniff.map(|format| (dest, staging, format)))
            .await
    }

    /// Stage an authorized Artifact download directly into an already-opened
    /// staging descriptor owned alongside `staging`, avoiding a second create.
    ///
    /// # Errors
    /// Returns [`Self::stage`]'s errors.
    #[tracing::instrument(
        level = "debug",
        name = "verification.workspace.stage",
        skip_all,
        fields(bytes = file.size, chunks = tracing::field::Empty)
    )]
    pub(super) async fn stage_download(
        &self,
        file: &StoredFile,
        out: std::fs::File,
        staging: Staging,
    ) -> Result<(), BlockError> {
        self.stage_into(
            file,
            StagingFile {
                file: out,
                _staging: staging,
                #[cfg(test)]
                before_write: self.before_write.clone(),
            },
            None,
        )
        .await
    }

    /// Write one verified file to a workspace input or private download.
    /// The source-cell initializer streams into the file and caches the
    /// verified body only if memory permits. A hit writes the cached bytes
    /// directly. Files outside the cache budget stream without retention.
    ///
    /// Each blocking write owns the descriptor and its staging guard.
    /// Cancelling the waiter leaves cleanup with that worker until close.
    /// A partial download stays private and charged until confirmed removal.
    /// An interrupted initializer leaves the cell empty for retry.
    ///
    /// # Errors
    /// Returns [`Self::stage`]'s size, verification, capacity and IO failures.
    async fn stage_into(
        &self,
        file: &StoredFile,
        out: StagingFile,
        sniff_target: Option<(&Path, Staging, MediaFormat)>,
    ) -> Result<(), BlockError> {
        if file.size > self.limits.file_max_bytes {
            return Err(terminal("the file exceeds the input file limit"));
        }
        if let Some(cell) = self.source_cell(file) {
            let mut output = Some(out);

            let source = cell
                .get_or_try_init(|| async {
                    let out = output.take().expect("initializer owns the file");
                    let mut retained = self.buffer(file).ok();
                    self.download(file, Destination::Scratch(out, &mut retained))
                        .await
                        .map_err(Some)?;

                    // A complete scratch file can outlive a refused cache
                    // allocation. Leave the cell empty so a later read can retry.
                    retained.map(Arc::new).ok_or(None)
                })
                .await;
            match (source, output) {
                (Ok(loaded), Some(mut out)) => {
                    // Tokio's file writer would copy into a second buffer.
                    // Keep the original and its charge on the blocking worker
                    // through the write, even if the caller is cancelled.
                    let loaded = Arc::clone(loaded);
                    let sniff = sniff_target.as_ref().map(|(_, _, format)| *format);

                    return tokio::task::spawn_blocking(move || {
                        if let Some(format) = sniff {
                            loaded.check_format(format)?;
                        }
                        out.write_all(&loaded.bytes).map_err(stage_failed)
                    })
                    .await
                    .map_err(|error| BlockError::Retryable {
                        reason: format!("the cached evidence write stopped: {error}"),
                    })?;
                }
                (Err(Some(error)), _) => return Err(error),
                (Ok(_) | Err(None), _) => {}
            }
        } else {
            self.download(file, Destination::Scratch(out, &mut None))
                .await?;
        }
        let Some((staged, staging, format)) = sniff_target else {
            return Ok(());
        };
        let staged = staged.to_owned();
        let sniffed = tokio::task::spawn_blocking(move || {
            let _staging = staging;
            let file = std::fs::File::open(staged)?;
            Ok::<_, std::io::Error>(sniffs_as(file, format))
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("the evidence format check stopped: {error}"),
        })?
        .map_err(stage_failed)?;
        if !sniffed {
            return Err(BlockError::Terminal {
                reason: format!("the file content is not {format}"),
            });
        }
        Ok(())
    }

    /// The recorded location of the completed File upload of `sha256` and
    /// `size`.
    ///
    /// The location comes only from the tenant's object inventory, read once
    /// per execution as the caller's SYSTEM executor, so the read adds no
    /// registry lookup; a File with no visible completed record is not
    /// ready, never a path guess.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a file over the input file
    /// limit, which can never be uploaded, and [`BlockError::Retryable`] when
    /// the inventory holds no such completed File upload yet or cannot be
    /// read now.
    async fn file_object(
        &self,
        sha256: &Sha256Hex,
        size: u64,
    ) -> Result<ValidatedPath, BlockError> {
        if size > self.limits.file_max_bytes {
            return Err(terminal("the file exceeds the input file limit"));
        }
        let key = (*sha256, size);
        if let Some(path) = lock(&self.files).get(&key) {
            return Ok(path.clone());
        }
        match ObjectInventory::new(self.state.registry())
            .executed_by(self.caller.executed_by)
            .file_object(self.caller.data_tenant_id, sha256, size)
            .await
        {
            Ok(Some(path)) => {
                lock(&self.files).insert(key, path.clone());
                Ok(path)
            }
            Ok(None) => Err(BlockError::Retryable {
                reason: "the evidence file has no completed upload record yet".to_owned(),
            }),
            Err(error) => {
                tracing::warn!(code = error.code(), "the evidence inventory cannot be read");
                Err(BlockError::Retryable {
                    reason: "the evidence inventory cannot be read now".to_owned(),
                })
            }
        }
    }

    /// The verified bytes of one file of exact Artifact `card`, and the
    /// media format its stored content type names.
    ///
    /// The file is located through [`Self::artifact_file`], then its bytes
    /// are read through [`Self::load`] against the inventory's size and
    /// digest. Code sources and evidence share this one loader.
    ///
    /// # Errors
    /// Returns [`Self::artifact_file`] and [`Self::load`] refusals.
    pub async fn artifact(
        &self,
        card: &CardRef,
        path: Option<&str>,
    ) -> Result<(Loaded, Option<MediaFormat>), BlockError> {
        let file = self.artifact_file(card, path).await?;
        let loaded = self.load(&file).await?;
        Ok((loaded, file.format))
    }

    /// The stored metadata of one file of exact Artifact `card`, read
    /// without its bytes.
    ///
    /// The Card is resolved through [`Self::inventory`], so the caller's
    /// `card:read` decision is checked and audited and a mismatched UID is
    /// refused. The file comes from the Card's server-authoritative
    /// inventory: `path` names it, or the Artifact must hold exactly one.
    /// Admission and [`Self::artifact`] share this lookup.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a non-Artifact reference, a
    /// refused or missing Card, a path the inventory does not hold, or a
    /// malformed inventory row, and [`BlockError::Retryable`] when the
    /// registry is unavailable.
    async fn artifact_file(
        &self,
        card: &CardRef,
        path: Option<&str>,
    ) -> Result<StoredFile, BlockError> {
        let inventory = self.inventory(card).await?;
        self.file_in(&inventory, path)
    }

    /// The stored metadata of the file `path` names in `inventory`, or its
    /// only file when `path` is `None`.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a path the inventory does not
    /// hold or a malformed inventory row.
    pub(super) fn file_in(
        &self,
        inventory: &ArtifactInventory,
        path: Option<&str>,
    ) -> Result<StoredFile, BlockError> {
        let entry = match path {
            Some(path) => inventory.files.get(path),
            None if inventory.files.len() == 1 => inventory.files.values().next(),
            None => None,
        }
        .ok_or_else(|| terminal("the Artifact holds no such file; name one of its paths"))?;
        let size = u64::try_from(entry.size_bytes)
            .map_err(|_| terminal("the Artifact file has a negative stored size"))?;
        let sha256 = stored_digest(entry)
            .ok_or_else(|| terminal("the Artifact file has a malformed stored digest"))?;
        let tenant = self.caller.data_tenant_id;
        let object = tenant_path::validate(
            &tenant_path::build(tenant, inventory.uid.as_str(), entry.relative_path.as_str()),
            tenant,
        )
        .map_err(|_| terminal("the Artifact file path is not a valid tenant path"))?;
        Ok(StoredFile {
            object,
            size,
            sha256,
            format: entry
                .content_type
                .as_deref()
                .and_then(|mime| mime.parse().ok()),
            listed: stored_format(entry),
        })
    }

    /// The UID and stored files of exact Artifact `card`, under the
    /// caller's own audited `card:read` decision made for this use.
    ///
    /// # Errors
    /// Returns [`Self::inventory`]'s errors.
    pub(super) async fn artifact_inventory(
        &self,
        card: &CardRef,
    ) -> Result<Arc<ArtifactInventory>, BlockError> {
        self.inventory(card).await
    }

    /// Resolve each slot under its own authority before reusing bytes.
    /// Artifact access still requires an audited permission decision, and
    /// File aliases must each match the format they declare.
    ///
    /// # Errors
    /// Returns resolution, download or format refusals to the validator.
    async fn citation_source(
        &self,
        declaration: &InputDeclaration,
    ) -> Result<(StoredFile, Arc<Loaded>), BlockError> {
        let file = self.file(declaration).await?;
        let loaded = self.source(&file).await?;
        if let InputDeclaration::File { format, .. } = declaration {
            loaded.check_format(*format)?;
        }
        Ok((file, loaded))
    }

    /// Share the verified original across hosted consumers. Callers must
    /// resolve the current authorization before requesting its bytes.
    ///
    /// # Errors
    /// A failed or cancelled download leaves no cached body.
    pub(super) async fn source(&self, file: &StoredFile) -> Result<Arc<Loaded>, BlockError> {
        match self.source_cell(file) {
            Some(cell) => cell
                .get_or_try_init(|| self.load(file).map_ok(Arc::new))
                .await
                .cloned(),
            None => self.load(file).await.map(Arc::new),
        }
    }

    /// Share at most one workspace's worth of documents, leaving most of
    /// process memory for active work. Larger inputs retain streaming access.
    fn source_cell(&self, file: &StoredFile) -> Option<Source> {
        if !file.listed.is_some_and(MediaFormat::is_extractable) {
            return None;
        }
        let key = (file.object.full.clone(), file.sha256, file.size);
        let mut sources = lock(&self.sources);
        if let Some(cell) = sources.entries.get(&key) {
            return Some(Arc::clone(cell));
        }
        let limit = self.limits.files_max_bytes.min(self.memory.limit() / 8);
        if file.size > limit - sources.bytes {
            return None;
        }
        sources.bytes += file.size;
        Some(Arc::clone(sources.entries.entry(key).or_default()))
    }

    /// Read an authorized file into an exactly sized, charged buffer.
    ///
    /// # Errors
    /// Returns busy before allocation or the download's integrity or storage error.
    async fn load(&self, file: &StoredFile) -> Result<Loaded, BlockError> {
        if file.size > self.limits.file_max_bytes {
            return Err(terminal("the file exceeds the input file limit"));
        }
        let mut loaded = self.buffer(file)?;
        self.download(file, Destination::Memory(&mut loaded.bytes))
            .await?;
        Ok(loaded)
    }

    /// Reserve the exact declared length before allocating the original.
    ///
    /// # Errors
    /// Returns busy if the process cannot admit the buffer now.
    fn buffer(&self, file: &StoredFile) -> Result<Loaded, BlockError> {
        let charge = self
            .memory
            .try_charge(file.size)
            .map_err(|_| BlockError::Busy {
                reason: "process memory cannot hold the evidence read now".to_owned(),
            })?;
        let size =
            usize::try_from(file.size).map_err(|_| terminal("file exceeds addressable memory"))?;
        Ok(Loaded {
            bytes: Vec::with_capacity(size),
            charge,
        })
    }

    /// The evidence slot citations of file `path` of exact Artifact `card`
    /// name: its pinned slot when the execution already holds that file,
    /// else a `consumed_<n>` slot admitted for it now, so a check its tools
    /// showed the file can cite it and the engine outcome's evidence holds
    /// the original it names.
    ///
    /// Callers pass an original they read under the caller's own audited
    /// `card:read`; the same file always returns the same slot. `producer` is
    /// the attempt whose tool read it: a file admitted now is attributed to
    /// it, and one another attempt already read stays that attempt's.
    pub(super) fn consume(
        &self,
        card: &CardRef,
        path: &str,
        producer: Option<&Producer>,
    ) -> SlotName {
        let same = |pinned: &InputDeclaration| {
            matches!(pinned, InputDeclaration::Artifact { artifact, path: Some(file) }
                if artifact.same_identity(card) && file == path)
        };
        let pinned = lock(&self.slots).upgrade();
        if let Some((slot, _)) = pinned
            .iter()
            .flat_map(|pinned| pinned.iter())
            .find(|(_, declaration)| same(declaration))
        {
            return slot.clone();
        }
        let mut consumed = lock(&self.consumed);
        if let Some((slot, _)) = consumed.iter().find(|(_, read)| same(&read.source)) {
            return slot.clone();
        }
        let declared = lock(&self.declared_slots);
        let taken = |slot: &SlotName| {
            consumed.contains_key(slot)
                || declared.contains(slot)
                || pinned
                    .as_ref()
                    .is_some_and(|pinned| pinned.contains_key(slot))
        };
        // Each taken name blocks at most one candidate, so one more
        // candidate than names taken always holds a free one.
        let held =
            consumed.len() + declared.len() + pinned.as_ref().map_or(0, |pinned| pinned.len());
        let slot = (1..=held + 1)
            .map(|next| {
                SlotName::new(format!("consumed_{next}"))
                    .expect("consumed_<n> is a valid slot name")
            })
            .find(|slot| !taken(slot))
            .expect("one more candidate than names taken holds a free slot");
        consumed.insert(
            slot.clone(),
            Consumed {
                source: InputDeclaration::Artifact {
                    artifact: card.clone(),
                    path: Some(path.to_owned()),
                },
                first: producer.cloned(),
            },
        );
        slot
    }

    /// The consumed sources whose first reader `by` accepts.
    fn consumed_where(
        &self,
        by: impl Fn(Option<&Producer>) -> bool,
    ) -> BTreeMap<SlotName, InputDeclaration> {
        lock(&self.consumed)
            .iter()
            .filter(|(_, read)| by(read.first.as_ref()))
            .map(|(slot, read)| (slot.clone(), read.source.clone()))
            .collect()
    }

    /// The declaration pinned under `slot` for the admitted execution, if
    /// any.
    pub(super) fn declared(&self, slot: &SlotName) -> Option<InputDeclaration> {
        lock(&self.slots)
            .upgrade()
            .and_then(|pinned| pinned.get(slot).cloned())
    }

    /// The UID and server-authoritative files of exact Artifact `card`.
    ///
    /// Every use makes the caller's own audited `card:read` decision. The
    /// first resolves the Card through the registry's authorized read, so a
    /// mismatched UID is refused, and keeps the inventory files its hydration
    /// verified; later uses in this execution reuse them.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a non-Artifact reference or a
    /// refused or missing Card, and [`BlockError::Retryable`] when the
    /// registry is unavailable.
    async fn inventory(&self, card: &CardRef) -> Result<Arc<ArtifactInventory>, BlockError> {
        if card.kind != CardKind::Artifact {
            return Err(terminal("the reference does not name an Artifact Card"));
        }
        let key = (card.identity_key(), card.uid.clone());
        let known = lock(&self.artifacts).get(&key).cloned();
        if let Some(inventory) = known {
            let objects = authorize_card_ref(self.state.registry(), &self.caller, card)
                .map_err(|error| refusal(&error))?;
            require_object(
                objects.as_deref(),
                &CardPermissionScope::version(
                    card.kind.clone(),
                    card.name.clone(),
                    inventory.uid.clone(),
                ),
            )
            .map_err(|error| refusal(&error))?;
            return Ok(inventory);
        }
        let (resolved, files) =
            get_card_objects_by_ref_for(self.state.registry(), &self.caller, card)
                .await
                .map_err(|error| refusal(&error))?;
        let uid = resolved
            .card
            .metadata
            .uid
            .ok_or_else(|| terminal("the Artifact Card has no UID"))?;
        let inventory = Arc::new(ArtifactInventory { uid, files });
        lock(&self.artifacts).insert(key, Arc::clone(&inventory));
        Ok(inventory)
    }

    /// Check the GET's declared length, bound every chunk, then verify the
    /// finished body's length and digest before the caller publishes it.
    ///
    /// # Errors
    /// Returns terminal for a missing or mismatched object, busy for a chunk
    /// over budget and retryable for transient storage or local IO errors.
    async fn download(
        &self,
        file: &StoredFile,
        mut dest: Destination<'_>,
    ) -> Result<(), BlockError> {
        let mismatched = || terminal("the stored file length does not match its declaration");
        let (mut body, stored) = self
            .state
            .storage
            .get_object_stream(&file.object)
            .await
            .map_err(|error| self.failed(&error))?;
        if stored != file.size {
            return Err(mismatched());
        }

        let mut hasher = sha2::Sha256::new();
        let (mut written, mut chunks) = (0_u64, 0_u64);
        while let Some(chunk) = body.try_next().await.map_err(|error| self.failed(&error))? {
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            written = written.saturating_add(len);
            chunks += 1;
            if written > file.size {
                return Err(mismatched());
            }
            hasher.update(&chunk);
            match dest {
                Destination::Memory(ref mut bytes) => bytes.extend_from_slice(&chunk),
                Destination::Scratch(out, retained) => {
                    let out = write_chunk(out, chunk, &self.memory, retained).await?;
                    dest = Destination::Scratch(out, retained);
                }
            }
        }

        tracing::Span::current().record("chunks", chunks);
        if written != file.size {
            return Err(mismatched());
        }
        if Sha256Hex::from(<[u8; 32]>::from(hasher.finalize())) != file.sha256 {
            return Err(terminal(
                "the stored file digest does not match its declaration",
            ));
        }
        Ok(())
    }

    /// Classify a storage failure without exposing its key or backend text.
    fn failed(&self, error: &StorageError) -> BlockError {
        if matches!(error, StorageError::ObjectNotFound { .. }) {
            return terminal("the evidence file was never uploaded");
        }
        tracing::warn!(backend = ?self.state.storage.backend(), "verification evidence read failed");
        BlockError::Retryable {
            reason: "the evidence storage read failed".to_owned(),
        }
    }
}

/// One exact Artifact's resolved identity and completed files.
pub(super) struct ArtifactInventory {
    /// The Card's UID, the namespace of its stored files.
    pub(super) uid: CardUid,
    /// Completed files by Card-relative path.
    pub(super) files: BTreeMap<String, StoredArtifactEntry>,
}

/// The SHA-256 a stored inventory row records in base64, or `None` when
/// malformed.
pub(crate) fn stored_digest(entry: &StoredArtifactEntry) -> Option<Sha256Hex> {
    base64::engine::general_purpose::STANDARD
        .decode(&entry.sha256)
        .ok()
        .and_then(|digest| Sha256Hex::new(&hex::encode(digest)).ok())
}

/// The format a stored inventory row's content type names, or else the one
/// its path's extension names, as `artifacts.list_files` and
/// `artifacts.open` read it; staging keeps only the stored content type.
pub(crate) fn stored_format(entry: &StoredArtifactEntry) -> Option<MediaFormat> {
    entry
        .content_type
        .as_deref()
        .and_then(|mime| mime.parse().ok())
        .or_else(|| extension_format(entry.relative_path.as_str()))
}

/// The format `path`'s extension names, if supported.
pub(crate) fn extension_format(path: &str) -> Option<MediaFormat> {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str()?.parse().ok())
}

/// One evidence file's stored metadata: a completed File upload's recorded
/// location and declaration, or a registered Artifact file's inventory row.
pub(super) struct StoredFile {
    /// The file's tenant storage object.
    object: ValidatedPath,
    /// Expected length in bytes.
    pub(super) size: u64,
    /// Expected SHA-256.
    pub(super) sha256: Sha256Hex,
    /// The declared format, or the media format an Artifact file's stored
    /// content type names, if supported.
    pub(super) format: Option<MediaFormat>,
    /// The format the file is listed, admitted, and opened as: [`Self::format`],
    /// or else the one an Artifact file's path extension names.
    pub(super) listed: Option<MediaFormat>,
}

#[async_trait]
impl<W: ClaimRecording> EvidenceMedia for TenantEvidence<W> {
    /// Read `evidence` as inline provider-native media, returned with the
    /// process memory charge for its encoding, which the Agent call holds
    /// while its provider request carries the media. The encoding is charged
    /// before the bytes are encoded, beside the read bytes, whose charge
    /// returns once they are dropped. The encoding is CPU work, so it runs
    /// on a blocking worker holding a CPU lane as the enclosing operation's
    /// work, admitted like any new verification work.
    ///
    /// # Errors
    /// Returns [`Self::read`]'s errors, [`BlockError::Terminal`] for a
    /// format with no native media kind, and [`BlockError::Busy`] when
    /// process memory cannot hold the read bytes and their encoding now,
    /// and [`BlockError::Retryable`] when the encoding's worker stops.
    async fn media(
        &self,
        evidence: &InputDeclaration,
    ) -> Result<(MediaRef, Box<dyn std::any::Any + Send + Sync>), BlockError> {
        let (Loaded { bytes, mut charge }, format) = self.read(evidence).await?;
        let kind = format.native_kind().ok_or_else(|| BlockError::Terminal {
            reason: format!(
                "{format} is not provider-native media; read it through a step workspace"
            ),
        })?;
        let encoded = u64::try_from(base64::encoded_len(bytes.len(), true).unwrap_or(usize::MAX))
            .unwrap_or(u64::MAX);
        charge.try_grow(encoded).map_err(|_| BlockError::Busy {
            reason: "process memory cannot hold the encoded evidence media now".to_owned(),
        })?;
        let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let workloads = self.state.resources.workloads();
        let context = workloads
            .admit(Workload::Verification, Some(self.tenant()), None)
            .await
            .context();
        let lanes = workloads.lanes().clone();
        // The worker owns the bytes and their charge together, so a
        // cancelled call leaves both charged until the worker finishes; the
        // raw bytes drop there as soon as they encode.
        let (data, charge) = tokio::task::spawn_blocking(move || {
            let data = lanes.run_blocking(context, || {
                base64::engine::general_purpose::STANDARD.encode(bytes)
            });
            charge.shrink(read);
            (data, charge)
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("the evidence media encoding stopped: {error}"),
        })?;
        let media = MediaRef {
            kind,
            source: MediaSource::Base64 {
                mime_type: format.mime().to_owned(),
                data,
            },
        };
        Ok((media, Box::new(charge)))
    }
}

#[async_trait]
impl<W: ClaimRecording> EvidenceReader for TenantEvidence<W> {
    /// The inventory paths of exact Artifact `card` that `path` selects, in
    /// path order, under the caller's audited `card:read`.
    ///
    /// # Errors
    /// Returns [`Self::inventory`]'s errors and [`BlockError::Terminal`] for
    /// a selection matching no file.
    async fn select(&self, card: &CardRef, path: Option<&str>) -> Result<Vec<String>, BlockError> {
        let inventory = self.inventory(card).await?;
        let selected: Vec<String> = inventory
            .files
            .keys()
            .filter(|file| {
                path.is_none_or(|path| {
                    let dir = path.trim_end_matches('/');
                    *file == path
                        || file
                            .strip_prefix(dir)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            return Err(terminal(
                "the Artifact holds no file at the selected path; name one of its files or directories",
            ));
        }
        Ok(selected)
    }

    /// Admit the execution's original input files before any block runs.
    ///
    /// Each selected Artifact file's metadata is resolved through
    /// [`Self::artifact_file`], under the caller's audited `card:read`, and
    /// must be a format its media slot accepts and within the slot's
    /// `max_bytes`; uploaded files were checked by the engine from their
    /// declarations. Every file and selected Artifact file, used or not,
    /// must then fit the Deployment's individual input-file limit, and
    /// their declared lengths must fit its combined input-file limit
    /// together. Each original input counts once, whatever later
    /// reads, workspaces, or retries do with it. Each uploaded file's
    /// recorded location is then resolved through [`Self::file_object`];
    /// no bytes are read here. Every admitted declaration, the engine's fixed
    /// attachments included, becomes a citable slot through a weak view of
    /// the engine's evidence.
    ///
    /// # Errors
    /// Returns [`EngineError::InputTooLarge`] past a slot, individual, or
    /// combined limit,
    /// [`EngineError::InputInvalid`] for an Artifact file that cannot be
    /// resolved or that its slot does not accept, and
    /// [`EngineError::EvidenceUnavailable`] when the registry or inventory
    /// is unavailable or an uploaded file has no visible completed record
    /// yet.
    async fn admit(
        &self,
        slots: &BTreeMap<SlotName, InputSlot>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Result<(), EngineError> {
        let mut total = 0_u64;
        for (name, declaration) in evidence.iter() {
            let size = match declaration {
                InputDeclaration::File { size_bytes, .. } => *size_bytes,
                InputDeclaration::Artifact { artifact, path } => {
                    let file = self
                        .artifact_file(artifact, path.as_deref())
                        .await
                        .map_err(|error| admission(name, error))?;
                    if let Some(InputSlot::Media {
                        formats, max_bytes, ..
                    }) = slots.get(name)
                    {
                        if !file.listed.is_some_and(|format| formats.contains(&format)) {
                            return Err(EngineError::InputInvalid(format!(
                                "input {name}: the slot does not accept the Artifact file's format"
                            )));
                        }
                        if let Some(max) = max_bytes.filter(|max| file.size > *max) {
                            return Err(EngineError::InputTooLarge(format!(
                                "input {name}: the Artifact file exceeds the slot's {max}-byte limit"
                            )));
                        }
                    }
                    file.size
                }
                InputDeclaration::Json { .. } | InputDeclaration::Trace { .. } => continue,
            };
            if size > self.limits.file_max_bytes {
                return Err(EngineError::InputTooLarge(format!(
                    "input {name}: the file exceeds the {}-byte input file limit",
                    self.limits.file_max_bytes
                )));
            }
            total = total
                .checked_add(size)
                .filter(|total| *total <= self.limits.files_max_bytes)
                .ok_or_else(|| {
                    EngineError::InputTooLarge(format!(
                        "the execution's input files exceed the combined {}-byte limit",
                        self.limits.files_max_bytes
                    ))
                })?;
        }
        for (name, declaration) in evidence.iter() {
            if let InputDeclaration::File {
                sha256, size_bytes, ..
            } = declaration
            {
                self.file_object(sha256, *size_bytes)
                    .await
                    .map_err(|error| admission(name, error))?;
            }
        }
        *lock(&self.slots) = Arc::downgrade(evidence);
        *lock(&self.declared_slots) = slots.keys().cloned().collect();
        Ok(())
    }

    /// The exact Artifact files tools read beyond the pinned evidence, by
    /// the slots [`TenantEvidence::consume`] gave them.
    fn consumed(&self) -> BTreeMap<SlotName, InputDeclaration> {
        self.consumed_where(|_| true)
    }

    /// The files the attempt `producer` was the first to read, with any whose
    /// reader was not named.
    fn consumed_by(&self, producer: &Producer) -> BTreeMap<SlotName, InputDeclaration> {
        self.consumed_where(|first| first.is_none_or(|first| first == producer))
    }

    /// Classify each citation against its slot's pinned evidence: rejected
    /// when the slot is not pinned, when its locator names no location in
    /// the slot's extraction, or when its quote does not occur exactly once
    /// in the text cited ([`quoted`]). A whole-source citation of a pinned
    /// slot with no quote is accepted without reading it; each precisely
    /// cited or quoted slot is read and extracted once per call.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] or [`BlockError::Busy`] when cited
    /// evidence cannot be read now.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        let pinned = lock(&self.slots).upgrade();
        let mut located = BTreeMap::new();
        let mut documents = Documents::default();
        let mut reasons = Vec::with_capacity(citations.len());
        let consumed = self.consumed();
        for citation in citations {
            let Some(declaration) = pinned
                .as_ref()
                .and_then(|pinned| pinned.get(&citation.slot))
                .or_else(|| consumed.get(&citation.slot))
            else {
                reasons.push(Some(format!(
                    "slot {} is not pinned evidence of this execution",
                    citation.slot
                )));
                continue;
            };
            if citation.locator.is_none() && citation.quote.is_none() {
                reasons.push(None);
                continue;
            }
            if !located.contains_key(&citation.slot) {
                let units = self.located(declaration, &mut documents).await?;
                located.insert(&citation.slot, units);
            }
            let units = located
                .get(&citation.slot)
                .and_then(Option::as_deref)
                .map(Units::items)
                .unwrap_or_default();
            let locator = citation.locator.as_ref();
            let absent = locator.filter(|locator| !locates(units, locator));
            reasons.push(if let Some(absent) = absent {
                Some(format!(
                    "slot {} has no location {}",
                    citation.slot,
                    serde_json::to_string(absent).unwrap_or_default()
                ))
            } else {
                let found = citation
                    .quote
                    .as_deref()
                    .map_or(0, |quote| quoted(units, locator, quote));
                citation.quote_rejection(found)
            });
        }
        Ok(reasons)
    }
}

impl<W: ClaimRecording> TenantEvidence<W> {
    /// Read `evidence` and extract it on the blocking pool into the locked
    /// `extract` output shape.
    ///
    /// # Errors
    /// Returns [`Self::read`]'s errors, extraction refusals,
    /// [`BlockError::Busy`] when the extracted output cannot grow, and
    /// [`BlockError::Retryable`] when the blocking task fails.
    pub async fn extract(&self, evidence: &InputDeclaration) -> Result<ActionOutput, BlockError> {
        let (loaded, format) = self.read(evidence).await?;
        let limits = self.limits.extract();
        tokio::task::spawn_blocking(move || loaded.action(format, &limits))
            .await
            .map_err(|error| BlockError::Retryable {
                reason: format!("extraction stopped: {error}"),
            })?
    }
}

impl Loaded {
    /// Verify the current declaration even when another slot supplied the bytes.
    ///
    /// # Errors
    /// Returns a terminal refusal for a mismatched format.
    fn check_format(&self, format: MediaFormat) -> Result<(), BlockError> {
        if !sniffs_as(std::io::Cursor::new(&self.bytes), format) {
            return Err(BlockError::Terminal {
                reason: format!("the file content is not {format}"),
            });
        }
        Ok(())
    }

    /// Keep source and output admission independent. A cancelled caller
    /// leaves both with the blocking worker until their buffers drop.
    ///
    /// # Errors
    /// Returns busy on either allocation refusal and terminal on invalid input.
    fn action(
        self,
        format: MediaFormat,
        limits: &wyrd_extract::ExtractLimits,
    ) -> Result<ActionOutput, BlockError> {
        let busy = |_| BlockError::Busy {
            reason: "process memory cannot hold the extraction now".to_owned(),
        };
        let mut memory = self.charge.sibling();
        let extracted = Extraction::charged(limits, &mut memory)
            .run_charged(&self.bytes, format)
            .map_err(busy)?
            .map_err(extract_refused)?;
        drop(self);
        let (value, memory) = wyrd_extract::action_value(extracted, memory).map_err(busy)?;
        let output = Retained {
            value,
            memory: Some(memory),
        };
        Ok(ActionOutput {
            output,
            provenance: Some(CallProvenance::Extract {
                version: EXTRACT_VERSION.to_owned(),
            }),
        })
    }
}

/// Whether the content of `source`, in memory or a staged file, carries the
/// signature of `format`.
///
/// Binary formats match their magic bytes; OOXML formats must also contain
/// their main part; text formats must be UTF-8 throughout, validated in
/// bounded pieces. A read failure is a mismatch.
#[must_use]
pub fn sniffs_as(mut source: impl Read + Seek, format: MediaFormat) -> bool {
    let mut head = Vec::with_capacity(12);
    if source.by_ref().take(12).read_to_end(&mut head).is_err() {
        return false;
    }
    let bytes = head.as_slice();
    let ooxml = |source, part: &str| {
        zip::ZipArchive::new(source).is_ok_and(|archive| archive.index_for_name(part).is_some())
    };
    match format {
        MediaFormat::Pdf => bytes.starts_with(b"%PDF-"),
        MediaFormat::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        MediaFormat::Jpeg => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        MediaFormat::Gif => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        MediaFormat::Webp => {
            bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP"
        }
        MediaFormat::Tiff => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
        MediaFormat::Zip => bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06"),
        MediaFormat::Docx => ooxml(source, "word/document.xml"),
        MediaFormat::Xlsx => ooxml(source, "xl/workbook.xml"),
        MediaFormat::Pptx => ooxml(source, "ppt/presentation.xml"),
        MediaFormat::Doc | MediaFormat::Xls | MediaFormat::Ppt => {
            bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
        }
        MediaFormat::TarGz => bytes.starts_with(&[0x1F, 0x8B]),
        MediaFormat::Text
        | MediaFormat::Markdown
        | MediaFormat::Html
        | MediaFormat::Csv
        | MediaFormat::Json => source.rewind().is_ok() && utf8(source),
    }
}

/// Whether all of `source` is UTF-8, read 64 KiB at a time; a character
/// split across two reads is carried into the next.
fn utf8(mut source: impl Read) -> bool {
    let mut buffer = vec![0_u8; 64 << 10];
    let mut carried = 0;
    loop {
        let read = match source.read(&mut buffer[carried..]) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        };
        if read == 0 {
            return carried == 0;
        }
        let filled = carried + read;
        match std::str::from_utf8(&buffer[..filled]) {
            Ok(_) => carried = 0,
            Err(error) if error.error_len().is_none() => {
                buffer.copy_within(error.valid_up_to()..filled, 0);
                carried = filled - error.valid_up_to();
            }
            Err(_) => return false,
        }
    }
}

/// The admission refusal of input `name` whose metadata resolution failed
/// with `error`: retryable readiness stays retryable, anything else is
/// invalid input.
fn admission(name: &SlotName, error: BlockError) -> EngineError {
    match error {
        BlockError::Retryable { reason } => {
            EngineError::EvidenceUnavailable(format!("input {name}: {reason}"))
        }
        error => EngineError::InputInvalid(format!("input {name}: {error}")),
    }
}

/// Lock `memo`, recovering a poisoned lock: every value in it is complete.
fn lock<T>(memo: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    memo.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write one storage chunk directly from its admitted buffer. The blocking
/// worker owns the charge through completion even if the waiter goes away.
/// Return the writer for the next chunk only after the write succeeds.
///
/// # Errors
/// Returns busy if the chunk cannot fit even without optional retention,
/// or retryable if the worker or disk write fails.
async fn write_chunk<W: Write + Send + 'static>(
    mut out: W,
    chunk: bytes::Bytes,
    memory: &ByteLedger,
    retained: &mut Option<Loaded>,
) -> Result<W, BlockError> {
    let len = chunk.len() as u64;
    let charge = memory
        .try_charge(len)
        .or_else(|error| {
            if retained.take().is_some() {
                memory.try_charge(len)
            } else {
                Err(error)
            }
        })
        .map_err(|_| BlockError::Busy {
            reason: "process memory cannot hold the evidence read now".to_owned(),
        })?;
    if let Some(loaded) = retained {
        loaded.bytes.extend_from_slice(&chunk);
    }
    tokio::task::spawn_blocking(move || {
        let _charge = charge;
        let bytes = chunk;
        out.write_all(&bytes).map_err(stage_failed)?;
        Ok(out)
    })
    .await
    .map_err(|error| BlockError::Retryable {
        reason: format!("the evidence write stopped: {error}"),
    })?
}

/// Classify scratch IO errors consistently for streamed and cached files.
pub(super) fn stage_failed(error: std::io::Error) -> BlockError {
    BlockError::Retryable {
        reason: format!("the evidence file cannot be staged: {error}"),
    }
}

/// A terminal error with fixed `reason`.
fn terminal(reason: &str) -> BlockError {
    BlockError::Terminal {
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use crate::domain_state::test_support::{test_caller, test_state};
    use crate::hosted::workspace::Workspaces;
    use vala_verify_eval::{CallInput, CallValue};
    use wyrd_runtime::resources::ProcessResources;
    use wyrd_spec::storage::{ObjectDetail, UploadId};

    /// The Artifact paths of `sources`.
    fn paths(sources: &BTreeMap<SlotName, InputDeclaration>) -> Vec<String> {
        sources
            .values()
            .filter_map(|source| match source {
                InputDeclaration::Artifact { path, .. } => path.clone(),
                _ => None,
            })
            .collect()
    }

    /// Attempts reading at once share the slot of a file each of them reads,
    /// and only the first to read it is charged for it; what each reads alone
    /// is its own. A reader nobody names is charged to every attempt.
    ///
    /// # Panics
    /// Panics when a file has two slots, is attributed twice or to nobody, or
    /// one attempt is charged for a file only another read.
    #[test]
    fn concurrent_attempts_are_charged_for_what_they_read_first() {
        let evidence = wyrd_runtime::runtime().block_on(async {
            TenantEvidence::new(
                test_state().await,
                test_caller([]),
                HostedLimits::default(),
                ByteLedger::new(u64::MAX),
                CitationIndex::unbounded(),
            )
        });
        let card: CardRef = serde_json::from_value(serde_json::json!({
            "kind": "Artifact", "name": "files", "version": "1.0.0"
        }))
        .expect("an Artifact reference");
        let attempts: Vec<Producer> = (0..8)
            .map(|item| Producer {
                item_index: Some(item),
                ..Producer::plain(&TaskId::new("read").expect("task id"), 1)
            })
            .collect();
        let start = std::sync::Barrier::new(attempts.len());
        let shared: Vec<SlotName> = std::thread::scope(|scope| {
            let running: Vec<_> = attempts
                .iter()
                .map(|attempt| {
                    let (evidence, card, start) = (&evidence, &card, &start);
                    scope.spawn(move || {
                        start.wait();
                        let slot = evidence.consume(card, "shared", Some(attempt));
                        let own = format!("{:?}", attempt.item_index);
                        evidence.consume(card, &own, Some(attempt));
                        slot
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|read| read.join().expect("the attempt reads"))
                .collect()
        });
        assert!(shared.iter().all(|slot| *slot == shared[0]), "{shared:?}");
        assert_eq!(evidence.consumed().len(), attempts.len() + 1);

        let mut charged = BTreeMap::new();
        let mut first = 0;
        for attempt in &attempts {
            let read = evidence.consumed_by(attempt);
            let own = format!("{:?}", attempt.item_index);
            let paths = paths(&read);
            first += usize::from(paths.iter().any(|path| path == "shared"));
            assert!(paths.contains(&own), "{own} is not in {paths:?}");
            assert!(paths.iter().all(|path| *path == own || path == "shared"));
            charged.extend(read);
        }
        assert_eq!(first, 1, "the shared file is charged once");
        assert_eq!(charged, evidence.consumed(), "a file is charged to nobody");

        evidence.consume(&card, "unattributed", None);
        for attempt in &attempts {
            let read = evidence.consumed_by(attempt);
            assert!(paths(&read).contains(&"unattributed".to_owned()));
        }
    }

    /// A cancelled open cannot offer its scratch to a retry while an
    /// outstanding write still has the earlier chunks open on disk.
    ///
    /// # Panics
    /// Panics on premature admission, incomplete cleanup or changed retry bytes.
    #[test]
    fn cancelled_open_reserves_scratch_until_the_last_write_closes() {
        wyrd_runtime::runtime().block_on(async {
            let bytes = b"streamed evidence line\n".repeat(12_000);
            let size = bytes.len() as u64;
            let digest = Sha256Hex::digest(&bytes);
            let process = ProcessResources::new(std::num::NonZeroUsize::MIN, size / 4, size);
            let limits = HostedLimits::default();
            let root = tempfile::tempdir().expect("scratch root");
            let pool = Workspaces::new(limits, &process, root.path().to_owned());
            let mut evidence = TenantEvidence::new(
                test_state().await, test_caller([]), limits, process.memory().clone(),
                CitationIndex::unbounded(),
            );
            let object = tenant_path::evidence(evidence.tenant(), &digest, &UploadId::new());
            evidence.state.storage.put_object(&object, bytes.clone(), ObjectDetail::default())
                .await.expect("store original");
            lock(&evidence.files).insert((digest, size), object);
            let files = BTreeMap::from([("/inputs/doc.txt".to_owned(), CallInput {
                value: CallValue::Evidence(InputDeclaration::File {
                    sha256: digest, size_bytes: size, format: MediaFormat::Text, filename: None,
                }),
                sources: BTreeSet::from([SlotName::new("doc").expect("slot")]),
            })]);

            let started = Arc::new(tokio::sync::Notify::new());
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let pause = Arc::clone(&started);
            let mut writes = 0;
            let barrier = Mutex::new(move || {
                writes += 1;
                if writes == 2 {
                    pause.notify_one();
                    wait.recv().expect("release the second write");
                }
            });
            evidence.before_write = Some(Arc::new(move || lock(&barrier)()));
            tokio::select! {
                () = started.notified() => {}
                result = pool.open(&files, &evidence) => panic!("unexpected open: {:?}", result.map(drop)),
            }
            assert_eq!(root.path().read_dir().expect("scratch root").count(), 0);
            assert!(process.scratch().try_charge(1).is_err(), "open file still occupies disk");
            let returned = process.scratch().changed();
            tokio::pin!(returned);
            returned.as_mut().enable();
            release.send(()).expect("worker is waiting");
            tokio::time::timeout(std::time::Duration::from_secs(10), returned)
                .await.expect("last file close returns scratch");
            assert_eq!(process.scratch().used(), 0);
            let retry = pool.open(&files, &evidence).await.expect("retry");
            assert_eq!(std::fs::read(retry.inputs_dir().join("doc.txt")).expect("retry bytes"), bytes);
        });
    }

    /// Rejecting a downloaded file's digest keeps the workspace writer turn
    /// and scratch charge held until the staged temporary file is unlinked,
    /// then allows a retry to succeed with exact bytes.
    ///
    /// # Panics
    /// Panics on premature unlock, early charge reduction, partial destination,
    /// or failed retry.
    #[test]
    fn download_digest_rejection_keeps_writer_locked_until_cleanup_completes() {
        use futures_util::FutureExt as _;

        wyrd_runtime::runtime().block_on(async {
            let bytes = b"downloaded artifact payload".to_vec();
            let size = bytes.len() as u64;
            let good_digest = Sha256Hex::digest(&bytes);
            let bad_digest = Sha256Hex::digest(b"different bytes");
            let process = ProcessResources::new(std::num::NonZeroUsize::MIN, size * 4, size * 2);
            let limits = HostedLimits::default();
            let root = tempfile::tempdir().expect("scratch root");
            let pool = Workspaces::new(limits, &process, root.path().to_owned());
            let evidence = TenantEvidence::new(
                test_state().await,
                test_caller([]),
                limits,
                process.memory().clone(),
                CitationIndex::unbounded(),
            );
            let object = tenant_path::evidence(evidence.tenant(), &good_digest, &UploadId::new());
            evidence
                .state
                .storage
                .put_object(&object, bytes.clone(), ObjectDetail::default())
                .await
                .expect("store object");

            let workspace = Arc::new(
                pool.open(&BTreeMap::new(), &evidence)
                    .await
                    .expect("empty workspace"),
            );
            let bad_file = StoredFile {
                object: object.clone(),
                size,
                sha256: bad_digest,
                format: None,
                listed: None,
            };
            let prepared = workspace
                .writer()
                .await
                .begin_download("/work/item.bin", size)
                .expect("admitted");
            assert_eq!(process.scratch().used(), size);

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            workspace.set_before_stage_cleanup(Box::new(move |_| {
                entered_tx.send(()).expect("test awaits cleanup");
                release_rx.recv().expect("test releases cleanup");
            }));
            let result = prepared.transfer(&evidence, &bad_file).await;
            assert!(matches!(result, Err(BlockError::Terminal { ref reason }) if reason.contains("digest")), "expected digest rejection");
            entered_rx.await.expect("cleanup paused before unlink");

            let mut waiting = Box::pin(workspace.writer());
            assert!(
                waiting.as_mut().now_or_never().is_none(),
                "queued writer cannot enter before staged download is unlinked"
            );
            assert_eq!(
                process.scratch().used(),
                size,
                "scratch charge stays held while staged bytes remain on disk"
            );
            assert!(
                !workspace.work_dir().join("item.bin").exists(),
                "rejected download never publishes destination"
            );

            release_tx.send(()).expect("release cleanup");



            let retry_writer = waiting.await;
            assert_eq!(process.scratch().used(), 0, "confirmed unlink returns scratch");
            let good_file = StoredFile {
                object,
                size,
                sha256: good_digest,
                format: None,
                listed: None,
            };
            let prepared = retry_writer
                .begin_download("/work/item.bin", size)
                .expect("retry admitted");
            let staged = prepared.transfer(&evidence, &good_file).await.expect("verified download");
            let original: wyrd_spec::registry::ArtifactFileRef = serde_json::from_value(
                serde_json::json!({
                    "card": {"kind": "Artifact", "name": "outputs", "version": "1.0.0"},
                    "path": "item.bin",
                }),
            )
            .expect("original");
            staged.place_download(good_digest, original)
                .expect("retry places");
            assert_eq!(
                std::fs::read(workspace.work_dir().join("item.bin")).expect("placed bytes"),
                bytes
            );
            assert_eq!(process.scratch().used(), size);
        });
    }

    /// Cancelling `PreparedDownload::transfer` mid-write on either a cold
    /// stream or a verified cache hit keeps the workspace writer turn and
    /// scratch charge held until the blocking write closes its descriptor and
    /// unlinks the staged file, after which a retry succeeds with exact bytes.
    ///
    /// # Panics
    /// Panics on unexpected cache state, premature writer entry, early scratch
    /// release, leaked staging files, premature destination publication, or
    /// mismatched retry bytes.
    #[test]
    fn cancelled_download_keeps_custody_through_write_and_cleanup() {
        use futures_util::FutureExt as _;

        wyrd_runtime::runtime().block_on(async {
            let state = test_state().await;
            let bytes = b"cancelled download evidence payload\n".repeat(16);
            let size = bytes.len() as u64;
            let digest = Sha256Hex::digest(&bytes);
            let limits = HostedLimits::default();

            for cached in [false, true] {
                let process =
                    ProcessResources::new(std::num::NonZeroUsize::MIN, size * 16, size * 2);
                let root = tempfile::tempdir().expect("scratch root");
                let pool = Workspaces::new(limits, &process, root.path().to_owned());
                let mut evidence = TenantEvidence::new(
                    state.clone(),
                    test_caller([]),
                    limits,
                    process.memory().clone(),
                    CitationIndex::unbounded(),
                );
                let object = tenant_path::evidence(evidence.tenant(), &digest, &UploadId::new());
                evidence
                    .state
                    .storage
                    .put_object(&object, bytes.clone(), ObjectDetail::default())
                    .await
                    .expect("store object");
                let file = StoredFile {
                    object: object.clone(),
                    size,
                    sha256: digest,
                    format: Some(MediaFormat::Text),
                    listed: Some(MediaFormat::Text),
                };

                let cell = evidence
                    .source_cell(&file)
                    .expect("extractable source fits retention");
                if cached {
                    let primed = evidence.source(&file).await.expect("prime cached source");
                    assert_eq!(primed.bytes, bytes);
                    assert_eq!(cell.get().expect("primed source is resident").bytes, bytes);
                    evidence
                        .state
                        .storage
                        .delete_object(&object)
                        .await
                        .expect("remove fixture object after priming");
                } else {
                    assert!(
                        cell.get().is_none(),
                        "cold source must not be resident before transfer"
                    );
                }

                let workspace = Arc::new(
                    pool.open(&BTreeMap::new(), &evidence)
                        .await
                        .expect("empty workspace"),
                );
                let target = workspace.work_dir().join("item.txt");
                let staging_dir = workspace
                    .work_dir()
                    .parent()
                    .expect("workspace root")
                    .join("staging");

                let (write_entered_tx, write_entered_rx) = tokio::sync::oneshot::channel::<()>();
                let (write_release_tx, write_release_rx) = std::sync::mpsc::channel::<()>();
                let write_gate = Mutex::new(Some((write_entered_tx, write_release_rx)));
                evidence.before_write = Some(Arc::new(move || {
                    let gate = lock(&write_gate).take();
                    if let Some((entered, release)) = gate {
                        entered.send(()).expect("test awaits first write");
                        release.recv().expect("test releases first write");
                    }
                }));

                let prepared = workspace
                    .writer()
                    .await
                    .begin_download("/work/item.txt", size)
                    .expect("admitted");
                assert_eq!(process.scratch().used(), size);

                let mut transfer = Box::pin(prepared.transfer(&evidence, &file));
                tokio::select! {
                    result = &mut transfer => {
                        panic!(
                            "transfer finished before write release (cached={cached}): {:?}",
                            result.map(drop)
                        );
                    }
                    entered = write_entered_rx => {
                        entered.expect("first write reached before_write");
                    }
                }
                drop(transfer);

                let mut waiting = Box::pin(workspace.writer());
                assert!(
                    waiting.as_mut().now_or_never().is_none(),
                    "queued writer cannot enter while worker holds descriptor (cached={cached})"
                );
                assert_eq!(process.scratch().used(), size);
                assert!(!target.exists());

                let (cleanup_entered_tx, cleanup_entered_rx) =
                    tokio::sync::oneshot::channel::<()>();
                let (cleanup_release_tx, cleanup_release_rx) = std::sync::mpsc::channel::<()>();
                workspace.set_before_stage_cleanup(Box::new(move |_| {
                    cleanup_entered_tx.send(()).expect("test awaits cleanup");
                    cleanup_release_rx.recv().expect("test releases cleanup");
                }));
                write_release_tx.send(()).expect("release parked write");
                cleanup_entered_rx
                    .await
                    .expect("cleanup paused before unlink");

                assert!(
                    waiting.as_mut().now_or_never().is_none(),
                    "queued writer cannot enter while cleanup is parked (cached={cached})"
                );
                assert_eq!(process.scratch().used(), size);
                assert!(!target.exists());

                cleanup_release_tx.send(()).expect("release cleanup");
                let smaller = waiting.await;
                assert_eq!(
                    std::fs::read_dir(&staging_dir)
                        .expect("staging dir")
                        .count(),
                    0,
                    "staging directory is empty after cleanup (cached={cached})"
                );
                assert_eq!(process.scratch().used(), 0);
                if !cached {
                    assert!(
                        cell.get().is_none(),
                        "cancelled cold download leaves source cell empty"
                    );
                }

                smaller
                    .write("/work/other.txt", "x")
                    .expect("smaller writer proceeds");
                assert_eq!(process.scratch().used(), 1);
                let prepared = workspace
                    .writer()
                    .await
                    .begin_download("/work/item.txt", size)
                    .expect("retry admitted");
                let staged = prepared
                    .transfer(&evidence, &file)
                    .await
                    .expect("retry download succeeds");
                let original: wyrd_spec::registry::ArtifactFileRef =
                    serde_json::from_value(serde_json::json!({
                        "card": {"kind": "Artifact", "name": "outputs", "version": "1.0.0"},
                        "path": "item.txt",
                    }))
                    .expect("original");
                staged
                    .place_download(digest, original)
                    .expect("retry places");
                assert_eq!(std::fs::read(&target).expect("placed bytes"), bytes);
                assert_eq!(process.scratch().used(), size + 1);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Pause a cold write after the worker takes custody of the chunk.
    struct PendingWrite {
        /// Signals that the blocking write has started.
        started: Arc<tokio::sync::Notify>,
        /// The test releases the worker after cancelling the waiter.
        release: std::sync::mpsc::Receiver<()>,
        /// Closing the channel signals the detached worker returned its writer.
        _closed: tokio::sync::oneshot::Sender<()>,
    }

    impl Write for PendingWrite {
        /// Accept the chunk only after the test releases it.
        ///
        /// # Errors
        /// Returns a broken channel if the test abandons the write.
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.started.notify_one();
            self.release.recv().map_err(std::io::Error::other)?;
            Ok(bytes.len())
        }

        /// There is no additional buffering.
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An abandoned cold write must still own its working memory. Only a
    /// completed worker can release that capacity for a fresh attempt.
    ///
    /// # Panics
    /// Panics on early release, leaked capacity, or incorrect retry bytes.
    #[tokio::test]
    async fn cancelled_staging_keeps_the_chunk_charged_until_write_completion() {
        let bytes = bytes::Bytes::from_static(b"original");
        let memory = ByteLedger::new(bytes.len() as u64);
        let started = Arc::new(tokio::sync::Notify::new());
        let (release, wait) = std::sync::mpsc::channel();
        let (closed, finished) = tokio::sync::oneshot::channel();
        let pending = PendingWrite {
            started: Arc::clone(&started),
            release: wait,
            _closed: closed,
        };
        let mut retained = None;
        tokio::select! {
            () = started.notified() => {}
            _ = write_chunk(pending, bytes.clone(), &memory, &mut retained) => {
                panic!("write finished before release")
            }
        }
        assert!(memory.try_charge(1).is_err(), "worker still owns the chunk");
        release.send(()).expect("worker is waiting");
        finished.await.expect_err("detached writer dropped");
        assert_eq!(memory.used(), 0);

        let target = tempfile::NamedTempFile::new().expect("scratch file");
        let written = write_chunk(target, bytes.clone(), &memory, &mut retained)
            .await
            .expect("retry writes the file");
        assert_eq!(std::fs::read(written.path()).expect("read retry"), bytes);
        assert_eq!(memory.used(), 0);
    }

    /// A source and its text fit before the JSON envelope needs more memory.
    /// Refusal unwinds both, while success keeps only the output admitted.
    ///
    /// # Panics
    /// Panics if conversion overcommits, leaks, or releases a live result.
    #[test]
    fn extraction_charge_follows_the_action_output() {
        let limits = wyrd_extract::ExtractLimits::default();
        let ledger = ByteLedger::new(4096);
        let loaded = || Loaded {
            charge: ledger.try_charge(1).expect("one source byte"),
            bytes: vec![b'x'],
        };
        let typed = size_of::<wyrd_spec::card::verifier::extract::ExtractOutput>() as u64 + 1;
        let pressure = ledger
            .try_charge(ledger.limit() - typed - 1)
            .expect("leave room for extraction");
        let mut proof = ledger.try_charge(1).expect("source");
        Extraction::charged(&limits, &mut proof)
            .run_charged(b"x", MediaFormat::Text)
            .expect("typed output fits")
            .expect("text");
        drop(proof);
        assert!(matches!(
            loaded().action(MediaFormat::Text, &limits),
            Err(BlockError::Busy { .. })
        ));
        assert_eq!(ledger.used(), pressure.bytes());
        drop(pressure);
        let action = loaded().action(MediaFormat::Text, &limits).expect("retry");
        assert_eq!(action.output["text"], "x");
        assert!(ledger.used() > typed);
        assert_eq!(
            ledger.used(),
            action
                .output
                .memory
                .as_ref()
                .expect("output charge")
                .bytes()
        );
        drop(action);
        assert_eq!(ledger.used(), 0);
    }

    /// Text sniffing validates UTF-8 in bounded pieces: a character split
    /// across a piece boundary still sniffs as text, and an invalid byte
    /// after the first piece, or a character cut off at the end, does not.
    ///
    /// # Panics
    /// Panics when a split character is refused or invalid text is
    /// accepted.
    #[test]
    fn text_sniffing_reads_utf8_in_pieces() {
        let mut text = vec![b'a'; (64 << 10) - 1];
        text.extend("é and more".as_bytes());
        assert!(sniffs_as(Cursor::new(&text), MediaFormat::Text));
        assert!(!sniffs_as(
            Cursor::new(&text[..64 << 10]),
            MediaFormat::Text
        ));
        text.push(0xFF);
        assert!(!sniffs_as(Cursor::new(&text), MediaFormat::Text));
        assert!(sniffs_as(Cursor::new(b"%PDF-1.7"), MediaFormat::Pdf));
    }
}
