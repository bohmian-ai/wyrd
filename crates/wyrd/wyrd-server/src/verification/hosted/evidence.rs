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
//! citations, Artifact code, and native media read through it. A workspace
//! instead [stages](TenantEvidence::stage) each file: the object streams from
//! storage straight into a file, hashed and counted as it passes, so only
//! the chunk in flight is in process memory. The reader is also the Agent
//! executor's [`EvidenceReader`] and the `extract` action's
//! [`ActionExecutor`]. Bound to an execution's state, it also reads the
//! publications that execution's steps accepted, which workspaces stage the
//! same way through `steps.<id>.publications` references.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::TryStreamExt as _;
use sha2::Digest as _;
use skald_spec::{MediaFormat, MediaRef, MediaSource};
use tokio::io::AsyncWriteExt as _;
use vala_verify::blocks::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CallValue, EngineError, EvidenceReader,
};
use wyrd_extract::{EXTRACT_VERSION, Extraction, Image, lines, locates, quoted, units};
use wyrd_runtime::resources::{ByteCharge, ByteLedger, Workload};
use wyrd_spec::auth::{CardPermissionScope, Sha256Hex};
use wyrd_spec::card::verifier::{Action, InputSlot};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardUid, SlotName};
use wyrd_spec::reference::{CardRef, CardRefIdentity};
use wyrd_spec::registry::StoredArtifactEntry;
use wyrd_spec::storage::StoredObjectRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    CallProvenance, Citation, InputDeclaration, Locator, PublicationFile,
};
use wyrd_spec::verification::state::AcceptedPublication;
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path::{self, ValidatedPath};

use super::index::{CitationIndex, TenantIndex};
use super::publications::published_object;
use super::registry::refusal;
use super::{HostedLimits, extract_refused};
use crate::components::auth::Caller;
use crate::components::cards::routes::{authorize_card_ref, get_card_objects_by_ref_for};
use crate::components::cards::service::require_object;
use crate::components::storage::inventory::ObjectInventory;
use crate::state::AppState;
use crate::verification::state::RunState;

/// Reads one execution's pinned evidence from its tenant's storage.
pub struct TenantEvidence {
    /// Server state: the storage every read uses and the registry Artifact
    /// reads resolve against.
    state: AppState,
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
    /// name; [`EvidenceReader::consumed`] hands them to the outcome.
    consumed: Mutex<BTreeMap<SlotName, InputDeclaration>>,
    /// Each File's recorded location by declared digest and size, resolved
    /// once for this execution.
    files: Mutex<HashMap<(Sha256Hex, u64), ValidatedPath>>,
    /// Each exact Artifact's UID and files, resolved once for this execution.
    artifacts: Mutex<BTreeMap<ArtifactKey, Arc<ArtifactInventory>>>,
    /// File limits in force.
    limits: HostedLimits,
    /// The execution state whose accepted publications are readable; `None`
    /// for a reader bound to no execution.
    execution: Option<Arc<RunState>>,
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

/// An exact Artifact reference: its identity and optional pinned UID.
type ArtifactKey = (CardRefIdentity, Option<CardUid>);

impl TenantEvidence {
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
        }
    }

    /// The process memory ledger this reader charges, which inspection of
    /// the bytes it returns charges its working buffers to as well.
    pub(super) fn memory(&self) -> &ByteLedger {
        &self.memory
    }

    /// A reader of `caller`'s tenant evidence under `limits`, whose citable
    /// sources are the evidence [`EvidenceReader::admit`] pins, charging
    /// `memory` and indexing documents through the process `index`.
    #[must_use]
    pub fn new(
        state: AppState,
        caller: Caller,
        limits: HostedLimits,
        memory: ByteLedger,
        index: Arc<CitationIndex>,
    ) -> Self {
        Self {
            state,
            caller,
            slots: Mutex::default(),
            declared_slots: Mutex::default(),
            consumed: Mutex::default(),
            files: Mutex::default(),
            artifacts: Mutex::default(),
            limits,
            execution: None,
            memory,
            index,
        }
    }

    /// This reader, bound to read the publications `execution` accepted.
    #[must_use]
    pub fn with_execution(mut self, execution: Arc<RunState>) -> Self {
        self.execution = Some(execution);
        self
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
    ) -> Result<Option<Vec<(Locator, String)>>, BlockError> {
        if let InputDeclaration::Json { value } = declaration {
            let mut found = units(
                &wyrd_spec::card::verifier::extract::ExtractOutput::Json {
                    value: value.clone(),
                },
                b"",
            );
            found.extend(lines(
                &serde_json::to_string_pretty(value).unwrap_or_default(),
            ));
            return Ok(Some(found));
        }
        let read = match declaration {
            InputDeclaration::Artifact { artifact, path } => {
                match self.artifact_file(artifact, path.as_deref()).await {
                    Ok(file) => self
                        .stored(&file.object, file.size, &file.sha256)
                        .await
                        .map(|loaded| (loaded, file.listed)),
                    Err(error) => Err(error),
                }
            }
            declaration => self
                .read(declaration)
                .await
                .map(|(loaded, format)| (loaded, Some(format))),
        };
        let (Loaded { bytes, charge }, format) = match read {
            Ok(read) => read,
            Err(BlockError::Terminal { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let raster = matches!(
            format,
            Some(MediaFormat::Png | MediaFormat::Jpeg | MediaFormat::Gif | MediaFormat::Tiff)
        );
        if !raster
            && format.and_then(MediaFormat::native_kind) == Some(skald_spec::MediaKind::Image)
        {
            return Ok(Some(vec![(Locator::Page(1), String::new())]));
        }
        let limits = self.limits.extract();
        let index = self.index();
        let found = tokio::task::spawn_blocking(move || {
            let _charge = charge;
            if let Some(format) = format.filter(|_| raster) {
                // Every image has its first page, even when its frames cannot be counted.
                let pages = Image::pages(&bytes, format).unwrap_or(1).max(1);
                return Ok((1..=pages)
                    .map(|page| (Locator::Page(page), String::new()))
                    .collect());
            }
            let mut found = match format.filter(|format| format.is_extractable()) {
                Some(format) => match index.output(&bytes, format, &limits)? {
                    Ok(indexed) => units(&indexed.output, &bytes),
                    Err(_) => Vec::new(),
                },
                None => Vec::new(),
            };
            // A text format already extracts to its lines.
            if !matches!(found.first(), Some((Locator::Lines { .. }, _)))
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                found.extend(lines(text));
            }
            Ok::<_, BlockError>(found)
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("citation extraction stopped: {error}"),
        })??;
        Ok((!found.is_empty()).then_some(found))
    }

    /// The verified bytes and format of file or Artifact `evidence`.
    ///
    /// A file is the tenant's pinned evidence object; an Artifact file is
    /// loaded through [`Self::artifact`] and takes its format from its
    /// stored content type. Either way the sniffed format must match.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for JSON or trace evidence, an
    /// Artifact file with no supported content type, a format mismatch,
    /// and [`Self::stored`] and [`Self::artifact`] refusals;
    /// [`BlockError::Retryable`] for a transient storage or registry
    /// failure.
    pub async fn read(
        &self,
        evidence: &InputDeclaration,
    ) -> Result<(Loaded, MediaFormat), BlockError> {
        let (loaded, format) = match evidence {
            InputDeclaration::File { format, .. } => {
                let file = self.file(evidence).await?;
                (
                    self.stored(&file.object, file.size, &file.sha256).await?,
                    *format,
                )
            }
            InputDeclaration::Artifact { artifact, path } => {
                let (loaded, format) = self.artifact(artifact, path.as_deref()).await?;
                let format = format.ok_or_else(|| {
                    terminal("the Artifact file has no supported media content type")
                })?;
                (loaded, format)
            }
            InputDeclaration::Json { .. } | InputDeclaration::Trace { .. } => {
                return Err(terminal(
                    "only file and Artifact evidence have readable bytes",
                ));
            }
        };
        if !sniffs_as(std::io::Cursor::new(&loaded.bytes), format) {
            return Err(BlockError::Terminal {
                reason: format!("the file content is not {format}"),
            });
        }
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

    /// Stream stored `file` from storage into a new file at `dest`, which
    /// must not exist yet, and verify it there.
    ///
    /// One GET serves the body. Each chunk is charged to process memory
    /// while it is hashed and written, so a file of any size holds only the
    /// chunk in flight; the body may not run past `file.size`, and at its end
    /// its length and SHA-256 must match. With `sniff`, the written file must
    /// then also carry that format's signature. The caller owns `dest` and
    /// its scratch charge, and removes it on any error.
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
    ) -> Result<(), BlockError> {
        if file.size > self.limits.file_max_bytes {
            return Err(terminal("the file exceeds the input file limit"));
        }
        let mismatched = || terminal("the stored file length does not match its declaration");
        let local = |error: std::io::Error| BlockError::Retryable {
            reason: format!("the evidence file cannot be staged: {error}"),
        };
        let (mut body, stored) = self
            .state
            .storage
            .get_object_stream(&file.object)
            .await
            .map_err(|error| self.failed(&error))?;
        if stored != file.size {
            return Err(mismatched());
        }
        let mut out = tokio::fs::File::create_new(dest).await.map_err(local)?;
        let mut hasher = sha2::Sha256::new();
        let (mut written, mut chunks) = (0_u64, 0_u64);
        while let Some(chunk) = body.try_next().await.map_err(|error| self.failed(&error))? {
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            written = written.saturating_add(len);
            chunks += 1;
            if written > file.size {
                return Err(mismatched());
            }
            // ponytail: the backend sizes each chunk, so it is allocated
            // before it is charged; bound the backend's read size if chunks
            // measurably overrun the ledger.
            let _chunk = self.memory.try_charge(len).map_err(|_| BlockError::Busy {
                reason: "process memory cannot hold the evidence read now".to_owned(),
            })?;
            hasher.update(&chunk);
            out.write_all(&chunk).await.map_err(local)?;
        }
        out.flush().await.map_err(local)?;
        tracing::Span::current().record("chunks", chunks);
        if written != file.size {
            return Err(mismatched());
        }
        if Sha256Hex::from(<[u8; 32]>::from(hasher.finalize())) != file.sha256 {
            return Err(terminal(
                "the stored file digest does not match its declaration",
            ));
        }
        let Some(format) = sniff else {
            return Ok(());
        };
        let staged = dest.to_owned();
        let sniffed = tokio::task::spawn_blocking(move || {
            std::fs::File::open(staged).map(|staged| sniffs_as(staged, format))
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("the evidence format check stopped: {error}"),
        })?
        .map_err(local)?;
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
        match ObjectInventory::new(&self.state)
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
    /// are read through [`Self::stored`] against the inventory's size and
    /// digest. Code sources and evidence share this one loader.
    ///
    /// # Errors
    /// Returns [`Self::artifact_file`] and [`Self::stored`] refusals.
    pub async fn artifact(
        &self,
        card: &CardRef,
        path: Option<&str>,
    ) -> Result<(Loaded, Option<MediaFormat>), BlockError> {
        let file = self.artifact_file(card, path).await?;
        let loaded = self.stored(&file.object, file.size, &file.sha256).await?;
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

    /// The verified bytes of `file`.
    ///
    /// # Errors
    /// Returns [`Self::stored`]'s errors.
    pub(super) async fn load(&self, file: &StoredFile) -> Result<Loaded, BlockError> {
        self.stored(&file.object, file.size, &file.sha256).await
    }

    /// The evidence slot citations of file `path` of exact Artifact `card`
    /// name: its pinned slot when the execution already holds that file,
    /// else a `consumed_<n>` slot admitted for it now, so a check its tools
    /// showed the file can cite it and the engine outcome's evidence holds
    /// the original it names.
    ///
    /// Callers pass an original they read under the caller's own audited
    /// `card:read`; the same file always returns the same slot.
    pub(super) fn consume(&self, card: &CardRef, path: &str) -> SlotName {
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
        if let Some((slot, _)) = consumed.iter().find(|(_, declaration)| same(declaration)) {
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
            InputDeclaration::Artifact {
                artifact: card.clone(),
                path: Some(path.to_owned()),
            },
        );
        slot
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
            let objects = authorize_card_ref(&self.state, &self.caller, card)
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
        let (resolved, files) = get_card_objects_by_ref_for(&self.state, &self.caller, card)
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

    /// The bytes of stored object `path`, which must be `size` bytes long
    /// and hash to `sha256`.
    ///
    /// The size is checked against the file limit and the stored object's
    /// length, and charged to process memory, before the read, which is
    /// bounded by `size`; the body's length and digest are checked after it.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a file over the limit, an
    /// absent object, or a length or digest mismatch,
    /// [`BlockError::Busy`] when process memory cannot hold `size` bytes
    /// now, and [`BlockError::Retryable`] for another storage failure.
    async fn stored(
        &self,
        path: &ValidatedPath,
        size: u64,
        sha256: &Sha256Hex,
    ) -> Result<Loaded, BlockError> {
        if size > self.limits.file_max_bytes {
            return Err(terminal("the file exceeds the input file limit"));
        }
        let charge = self.memory.try_charge(size).map_err(|_| BlockError::Busy {
            reason: "process memory cannot hold the evidence read now".to_owned(),
        })?;
        let storage = &self.state.storage;
        let stored = storage
            .object_len(path)
            .await
            .map_err(|error| self.failed(&error))?;
        if stored != size {
            return Err(terminal(
                "the stored file length does not match its declaration",
            ));
        }
        let bytes = storage
            .get_object_bounded(path, size)
            .await
            .map_err(|error| self.failed(&error))?;
        if u64::try_from(bytes.len()).ok() != Some(size) {
            return Err(terminal(
                "the stored file length does not match its declaration",
            ));
        }
        if Sha256Hex::digest(&bytes) != *sha256 {
            return Err(terminal(
                "the stored file digest does not match its declaration",
            ));
        }
        Ok(Loaded { bytes, charge })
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
impl EvidenceReader for TenantEvidence {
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
        lock(&self.consumed).clone()
    }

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
        let mut located: BTreeMap<&SlotName, Option<Vec<(Locator, String)>>> = BTreeMap::new();
        let mut reasons = Vec::with_capacity(citations.len());
        let consumed = lock(&self.consumed).clone();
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
                let units = self.located(declaration).await?;
                located.insert(&citation.slot, units);
            }
            let units = located
                .get(&citation.slot)
                .and_then(Option::as_deref)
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

#[async_trait]
impl ActionExecutor for TenantEvidence {
    /// Run an `extract` action: read its `from` evidence and extract it on
    /// the blocking pool into the locked output shape.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a non-extract action or a `from`
    /// that is not evidence, [`Self::read`]'s errors, extraction refusals,
    /// and [`BlockError::Retryable`] when the blocking task fails.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        let Action::Extract { .. } = call.block else {
            return Err(terminal("the extract executor runs only extract actions"));
        };
        let Some(CallValue::Evidence(declaration)) =
            call.inputs.get("from").map(|input| &input.value)
        else {
            return Err(terminal("extract reads only media evidence"));
        };
        let (loaded, format) = self.read(declaration).await?;
        let limits = self.limits.extract();
        let output = tokio::task::spawn_blocking(move || {
            Extraction::new(&limits).run(&loaded.bytes, format)
        })
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("extraction stopped: {error}"),
        })?
        .map_err(extract_refused)?;
        Ok(ActionOutput {
            output: serde_json::to_value(output).map_err(|error| BlockError::Terminal {
                reason: format!("extraction output does not serialize: {error}"),
            })?,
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

/// A terminal error with fixed `reason`.
fn terminal(reason: &str) -> BlockError {
    BlockError::Terminal {
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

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
