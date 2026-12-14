//! Bounded per-call scratch workspaces for Agent calls and code.
//!
//! [`Workspaces`] has no workspace count. Each workspace charges the
//! process scratch ledger for the bytes it holds on disk plus the one
//! `/work` write being admitted, and process memory only for the bytes in
//! flight while it stages; a charge that does not fit refuses the open busy
//! rather than queueing it, and a write charge that does not fit refuses
//! that write. [`Workspaces::open`] creates a fresh directory below the
//! server's verification scratch root and stages each declared file into it
//! through [`TenantEvidence::stage`]. A download streams to disk with each
//! chunk charged. The execution may separately retain the verified source
//! for later mounts and citation checks. A verified file moves into `inputs/`;
//! uploaded evidence declared as an archive is unpacked from its staged file
//! after [`zip_guard`] or the equivalent tar.gz checks, each entry streamed
//! to its own file, and the staged archive removed. A JSON input is encoded
//! in process memory, charged there until the placement pass writes it
//! straight to its `inputs/` place, and `work/` starts empty. Artifact files are staged
//! unchanged. No file is parsed when mounted: `fs.read` and `fs.search`
//! serve the actual UTF-8 lines of a file by default; their evidence view
//! reads a supported `/inputs` document's units from the shared
//! [`CitationIndex`](super::index::CitationIndex) on first use; and
//! `fs.extract` writes an extraction, on request, into a new `/work` file.
//! Every `/inputs` file keeps
//! the original slots it came from, so tool output stays citable against
//! original evidence. A `steps.<id>.publications` reference mounts what the
//! execution's step published, staged from its completed Files exactly as
//! evidence is: a named member at its destination, or the whole collection
//! as `manifest.json` plus `content/` beneath it; derived files keep only
//! their producer's original slots, so a generated opinion can never be
//! cited as original evidence. Dropping the [`Workspace`] empties or removes the
//! directory and then returns its scratch charge, on success, failure, or
//! cancellation alike; an opened workspace is emptied off the async worker
//! and its directory reused by a later open, so steady-state opens create
//! and remove no directory tree.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use monty_pool::{MountSpec, MountSpecMode};
use serde_json::{Value, json};
use sha2::Digest as _;
use skald_spec::MediaFormat;
use skald_tool::ToolError;
use vala_verify::blocks::{BlockError, CallInput, CallValue, EvidenceReferences, tool_error};
use wyrd_extract::{EXTRACT_VERSION, ExtractError, Extraction, Units, lines, zip_guard};
use wyrd_runtime::resources::{ByteCharge, ByteLedger, ProcessResources};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::SlotName;
use wyrd_spec::registry::ArtifactFileRef;
use wyrd_spec::verification::execution::{
    Citation, CollectionEntry, InputDeclaration, Locator, Producer, PublicationContent,
};

use super::evidence::{TenantEvidence, stage_failed};
use super::index::{Documents, Indexed, Mounts, TenantIndex};
use super::tools::{host_stop, invocation};
use super::{HostedLimits, extract_refused};
use wyrd_spec::card::verifier::extract::ExtractOutput;
use wyrd_spec::verification::state::AcceptedPublication;

/// Process-wide workspace admission over the process memory and scratch
/// ledgers.
pub struct Workspaces {
    /// Process memory, charged for staged bytes in flight.
    memory: ByteLedger,
    /// Where workspaces are written, charged to `scratch`.
    scratch: ScratchRoot,
    /// Limits every workspace enforces.
    limits: HostedLimits,
    /// Emptied workspace directories waiting for their next invocation.
    free: FreeRoots,
}

/// Emptied workspace roots, each holding empty `inputs/`, `work/` and
/// `staging/`, that the next [`Workspaces::open`] takes instead of making
/// a directory tree. A root enters only after a blocking-pool thread
/// emptied it, so no file from one invocation is ever seen by another.
///
/// ponytail: unbounded, but it never holds more roots than workspaces were
/// open at once, each an empty directory; trim it if that peak matters.
type FreeRoots = Arc<std::sync::Mutex<Vec<PathBuf>>>;

/// A directory for workspaces and the ledger of the filesystem it is on.
#[derive(Debug, Clone)]
pub struct ScratchRoot {
    /// Parent of every workspace directory.
    pub dir: PathBuf,
    /// The process scratch ledger of `dir`'s filesystem.
    pub ledger: ByteLedger,
}

impl Workspaces {
    /// Workspaces under `root`, charged to `process` memory and scratch.
    #[must_use]
    pub fn new(limits: HostedLimits, process: &ProcessResources, root: PathBuf) -> Self {
        Self {
            memory: process.memory().clone(),
            scratch: ScratchRoot {
                dir: root,
                ledger: process.scratch().clone(),
            },
            limits,
            free: FreeRoots::default(),
        }
    }

    /// Open an empty pooled workspace without external evidence storage, so
    /// non-Postgres integration tests can exercise root recycling and scratch
    /// custody directly.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] when a fresh root cannot be created.
    #[cfg(feature = "test-support")]
    pub fn open_empty_for_test(&self) -> Result<Workspace, BlockError> {
        let mut workspace = self.take_root()?;
        workspace.free = Some(Arc::clone(&self.free));
        Ok(workspace)
    }

    /// Reuse a cleaned root or allocate one with the same process resources.
    ///
    /// # Errors
    /// Returns a retryable error if the root cannot be created.
    fn take_root(&self) -> Result<Workspace, BlockError> {
        let reused = self
            .free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        let mut workspace = match reused {
            Some(root) => Workspace::empty(root, self.limits, Some(self.scratch.clone())),
            None => Workspace::create(self.limits, Some(self.scratch.clone()))?,
        };
        workspace.memory = Some(self.memory.clone());
        Ok(workspace)
    }

    /// Materialize `files`, keyed by `/inputs/...` path, for one invocation.
    ///
    /// Admission never waits: bytes that process memory or scratch cannot
    /// hold refuse the open at once, so no waiter queue can grow toward
    /// execution deadlines and the execution is deferred instead. Each file
    /// is charged to scratch for its declared size before it is fetched,
    /// then staged from a verified source or streamed and checked on disk.
    /// A JSON input is encoded and charged to process memory
    /// instead. Only once every file is staged or encoded are they placed
    /// under `/inputs` on the blocking pool. An Artifact file keeps its stored
    /// content type only as a hint for `fs.extract`; it is never unpacked.
    ///
    /// # Errors
    /// Returns [`BlockError::Busy`] when process memory or scratch cannot
    /// hold the inputs, the evidence reader's errors, [`BlockError::Terminal`]
    /// for an invalid path, combined input bytes over the limit, or any
    /// materialization refusal, and [`BlockError::Retryable`] for a local IO
    /// failure or a failed blocking task.
    ///
    /// Profiled as `debug` spans inside the engine phase:
    /// `verification.workspace.open` for the whole open, a
    /// `verification.workspace.stage` per staged file, and
    /// `verification.workspace.install` for the blocking placement pass.
    #[tracing::instrument(
        level = "debug",
        name = "verification.workspace.open",
        skip_all,
        fields(inputs = files.len())
    )]
    pub async fn open(
        &self,
        files: &BTreeMap<String, CallInput>,
        evidence: &TenantEvidence,
    ) -> Result<Workspace, BlockError> {
        let limits = self.limits;
        // Created inline, a few directory creations, so a refusal below
        // answers before the open first awaits.
        let mut workspace = self.take_root()?;
        workspace.index = Some(evidence.index());
        let mut pending = Vec::with_capacity(files.len());
        let mut directories = Vec::new();
        let mut total = 0_u64;
        let mut count = |size: u64| {
            total = total.saturating_add(size);
            if total > limits.files_max_bytes {
                return Err(terminal(format!(
                    "workspace inputs exceed the {}-byte combined file limit",
                    limits.files_max_bytes
                )));
            }
            Ok(())
        };
        for (path, input) in files {
            let sources = &input.sources;
            match &input.value {
                CallValue::Json(value) => {
                    // A selection of one slot keeps its coordinate there.
                    let origin = match value.origin() {
                        Some((slot, pointer)) if sources.len() == 1 && sources.contains(slot) => {
                            Origin::Selected(pointer)
                        }
                        _ => Origin::Derived,
                    };
                    pending.push(self.stage_json(
                        &mut workspace,
                        &mut count,
                        path,
                        value,
                        sources,
                        origin,
                    )?);
                }
                CallValue::Evidence(declaration) => {
                    let file = evidence.file(declaration).await?;
                    // Uploaded evidence must sniff as its declared format;
                    // an Artifact file is staged unchanged, never unpacked.
                    let (sniff, format) = match declaration {
                        InputDeclaration::Artifact { .. } => {
                            (None, file.format.filter(|format| !format.is_archive()))
                        }
                        _ => (file.format, file.format),
                    };
                    count(file.size)?;
                    workspace.reserve(file.size)?;
                    let staged = workspace.staged(pending.len());
                    evidence
                        .stage(&file, sniff, &staged, workspace.staging())
                        .await?;
                    if let Some(format) = format.filter(|format| format.is_extractable()) {
                        workspace.mounts.record(file.sha256, format);
                    }
                    pending.push(Pending {
                        path: path.clone(),
                        body: Body::Staged(staged),
                        size: file.size,
                        format,
                        sources: sources.clone(),
                        origin: Origin::Original,
                    });
                }
                CallValue::Publication { producer, name } => {
                    let read = evidence.publications(&producer.step_id);
                    let publication = read
                        .iter()
                        .find(|stored| {
                            &stored.publication.producer == producer
                                && &stored.publication.name == name
                        })
                        .ok_or_else(|| {
                            terminal(format!(
                                "{path}: the successful attempt of step `{}` published no `{}`",
                                producer.step_id.as_str(),
                                name.as_str()
                            ))
                        })?;
                    self.stage_publication(
                        &mut workspace,
                        &mut count,
                        evidence,
                        (path, publication, sources),
                        (&mut pending, &mut directories),
                    )
                    .await?;
                }
                CallValue::Publications { step, collection } => {
                    let mut manifest = collection.clone();
                    // A withheld speculative contribution mounts no content:
                    // only its status, disposition, and attempts.
                    let admitted = if collection.speculation.admits() {
                        evidence.publications(step)
                    } else {
                        Vec::new()
                    };
                    for publication in admitted {
                        let relative = format!(
                            "content/{}/{}",
                            segment(&publication.publication.producer),
                            publication.publication.name.as_str()
                        );
                        self.stage_publication(
                            &mut workspace,
                            &mut count,
                            evidence,
                            (&format!("{path}/{relative}"), &publication, sources),
                            (&mut pending, &mut directories),
                        )
                        .await?;
                        let publication = publication.publication;
                        manifest.entries.push(CollectionEntry {
                            kind: publication.content.kind(),
                            name: publication.name,
                            path: relative,
                            item_index: publication.producer.item_index,
                            iteration_index: publication.producer.iteration_index,
                            attempt: publication.producer.attempt,
                        });
                    }
                    let manifest = serde_json::to_value(&manifest).unwrap_or(Value::Null);
                    pending.push(self.stage_json(
                        &mut workspace,
                        &mut count,
                        &format!("{path}/manifest.json"),
                        &manifest,
                        &BTreeSet::new(),
                        Origin::Derived,
                    )?);
                    directories.push(path.clone());
                }
            }
        }
        let install = tracing::debug_span!(
            "verification.workspace.install",
            inputs = pending.len(),
            bytes = workspace.inputs_bytes
        );
        let mut workspace = blocking(move || {
            let _install = install.entered();
            for file in pending {
                workspace.install(file)?;
            }
            for directory in &directories {
                let host = workspace.host(directory).ok_or_else(|| {
                    terminal(format!("{directory} is not under /inputs or /work"))
                })?;
                std::fs::create_dir_all(host).map_err(io)?;
            }
            Ok(workspace)
        })
        .await?;
        // Only an opened workspace is recycled; a refused or cancelled open
        // removes its partial directory. Open files keep their charge.
        workspace.free = Some(Arc::clone(&self.free));
        Ok(workspace)
    }

    /// Encode `value` as a UTF-8 JSON file for `/inputs` path `path`,
    /// charging the encoded bytes to process memory until the placement pass
    /// writes them and to the workspace's scratch for as long as they stay.
    ///
    /// # Errors
    /// Returns [`BlockError::Busy`] when memory or scratch cannot hold the
    /// file, and `count`'s combined-limit refusal.
    fn stage_json(
        &self,
        workspace: &mut Workspace,
        count: &mut impl FnMut(u64) -> Result<(), BlockError>,
        path: &str,
        value: &Value,
        sources: &BTreeSet<SlotName>,
        origin: Origin,
    ) -> Result<Pending, BlockError> {
        // The encoding is counted and admitted before it is built, so a
        // refusal never allocates it.
        let size = crate::verification::encoded_len(value, true);
        let memory = self.memory.try_charge(size).map_err(|_| BlockError::Busy {
            reason: "process memory cannot hold the workspace inputs now".to_owned(),
        })?;
        count(size)?;
        workspace.reserve(size)?;
        let bytes = serde_json::to_vec_pretty(value).unwrap_or_default();
        if origin == Origin::Derived && sources.len() == 1 {
            workspace
                .mounts
                .record(Sha256Hex::digest(&bytes), MediaFormat::Json);
        }
        Ok(Pending {
            path: path.to_owned(),
            body: Body::Encoded {
                bytes,
                _memory: memory,
            },
            size,
            format: Some(MediaFormat::Json),
            sources: sources.clone(),
            origin,
        })
    }

    /// Stage accepted publication `stored` at `/inputs` path `path`: a file
    /// there, a JSON file there, or a directory there with its files and
    /// empty directories beneath it. Each file streams from its completed
    /// File descriptor into staging exactly as evidence does, charged to
    /// scratch for its manifest size before it is fetched, so a publication
    /// never passes through process memory whole.
    ///
    /// # Errors
    /// Returns [`Self::stage_json`]'s and [`TenantEvidence::stage`]'s
    /// errors, and [`TenantEvidence::published`]'s descriptor refusal.
    async fn stage_publication(
        &self,
        workspace: &mut Workspace,
        count: &mut impl FnMut(u64) -> Result<(), BlockError>,
        evidence: &TenantEvidence,
        (path, stored, sources): (&str, &AcceptedPublication, &BTreeSet<SlotName>),
        (pending, directories): (&mut Vec<Pending>, &mut Vec<String>),
    ) -> Result<(), BlockError> {
        let manifest = match &stored.publication.content {
            PublicationContent::Json { value } => {
                pending.push(self.stage_json(
                    workspace,
                    count,
                    path,
                    value,
                    sources,
                    Origin::Derived,
                )?);
                return Ok(());
            }
            PublicationContent::File { manifest } => manifest,
            PublicationContent::Directory { manifest } => {
                directories.push(path.to_owned());
                directories.extend(
                    manifest
                        .directories
                        .iter()
                        .map(|directory| format!("{path}/{directory}")),
                );
                manifest
            }
        };
        let directory = matches!(
            stored.publication.content,
            PublicationContent::Directory { .. }
        );
        for (file, object) in manifest.files.iter().zip(&stored.objects) {
            let stored = evidence.published(file, object)?;
            count(stored.size)?;
            workspace.reserve(stored.size)?;
            let staged = workspace.staged(pending.len());
            evidence
                .stage(&stored, None, &staged, workspace.staging())
                .await?;
            pending.push(Pending {
                path: if directory {
                    format!("{path}/{}", file.path)
                } else {
                    path.to_owned()
                },
                body: Body::Staged(staged),
                size: stored.size,
                format: None,
                sources: sources.clone(),
                origin: Origin::Original,
            });
        }
        Ok(())
    }
}

/// The opaque collection segment of `producer`'s invocation attempt.
fn segment(producer: &Producer) -> String {
    let item = producer
        .item_index
        .map(|item| format!("item-{item}."))
        .unwrap_or_default();
    let iteration = producer
        .iteration_index
        .map(|iteration| format!("iteration-{iteration}."))
        .unwrap_or_default();
    format!("{item}{iteration}attempt-{}", producer.attempt)
}

/// Run materialization `work` on the blocking pool. The closure owns
/// whatever workspace it touches, so cancelling the wait still removes it
/// once the work ends.
///
/// # Errors
/// Returns `work`'s error, or [`BlockError::Retryable`] when the blocking
/// task fails.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, BlockError> + Send + 'static,
) -> Result<T, BlockError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| BlockError::Retryable {
            reason: format!("workspace materialization stopped: {error}"),
        })?
}

/// The busy host stop for an `fs.extract` that process memory cannot hold.
fn memory_busy() -> ToolError {
    host_stop(BlockError::Busy {
        reason: "process memory cannot hold the extraction now".to_owned(),
    })
}

/// A workspace file read whole for `artifacts.open`.
pub struct OpenedFile {
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// The process memory charge for `bytes`, held while they live; `None`
    /// for an uncharged workspace.
    pub charge: Option<ByteCharge>,
    /// Its declared or stored format, else the one its extension names.
    pub format: Option<MediaFormat>,
    /// The input slot whose own bytes an `/inputs` file holds, if exactly one.
    pub slot: Option<SlotName>,
}

/// Why a `/work` write was refused before it ran.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteRefusal {
    /// The write would pass the workspace's `/work` or scratch limit.
    #[error("the /work write limit is reached")]
    Limit,
    /// Process scratch, shared with every workspace and spill, is full.
    #[error("process scratch has no room for the /work write now")]
    Scratch,
    /// Measuring `/work` on disk failed, so remaining space is unknown.
    #[error("measuring /work failed: {0}")]
    Measure(String),
}

/// One file to place under `/inputs`.
pub struct Staged {
    /// Authored `/inputs/...` path.
    pub path: String,
    /// Verified bytes.
    pub bytes: Vec<u8>,
    /// Format, or `None` when unknown.
    pub format: Option<MediaFormat>,
    /// Original slots behind the file.
    pub sources: BTreeSet<SlotName>,
}

/// One verified file, staged or encoded, waiting for its `/inputs` place.
struct Pending {
    /// Authored `/inputs/...` path.
    path: String,
    /// Where its bytes wait.
    body: Body,
    /// Its length, already charged to scratch.
    size: u64,
    /// Format, or `None` when unknown.
    format: Option<MediaFormat>,
    /// Original slots behind the file.
    sources: BTreeSet<SlotName>,
    /// Where its content sits in its original source.
    origin: Origin,
}

/// Where a [`Pending`] file's bytes wait for placement.
enum Body {
    /// Streamed and verified at this host path in the staging directory.
    Staged(PathBuf),
    /// Encoded JSON, written straight to its `/inputs` place, so it takes
    /// no staging file and no rename.
    Encoded {
        /// The encoded file.
        bytes: Vec<u8>,
        /// Its process memory charge, returned once the bytes are dropped.
        _memory: ByteCharge,
    },
}

impl Drop for Workspace {
    /// Drop directory custody only after cleanup. Staging descriptors
    /// retain scratch until they close. A workspace from
    /// [`Workspaces::open`] is emptied on a blocking-pool thread and its
    /// root goes back to the free list before the charge returns, so a
    /// caller woken by that return can reopen it; one that cannot be emptied
    /// is removed instead. Any other workspace, such as a refused or cancelled
    /// open's partial one, is removed here.
    ///
    /// The charge returns only once the directory is confirmed emptied or
    /// removed. When neither succeeds, or the cleanup is dropped unrun as a
    /// runtime shuts down, the bytes may still be on disk, so the whole
    /// charge stays promised for the rest of the process, as a surviving
    /// spill file's does; boot clears the scratch root.
    fn drop(&mut self) {
        let root = std::mem::take(&mut self.root);
        let retained = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let (Some(scratch), Some(retained)) = (&self.scratch, retained) {
            scratch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .merge(retained);
        }
        let scratch = Custody {
            charge: self.scratch.take(),
            root: root.clone(),
        };
        let Some(free) = self.free.take() else {
            if remove(&root) {
                scratch.release();
            }
            return;
        };
        let recycle = move || match empty_root(&root) {
            Ok(()) => {
                free.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(root);
                scratch.release();
            }
            Err(error) => {
                tracing::warn!(root = %root.display(), %error, "workspace could not be emptied for reuse");
                if remove(&root) {
                    scratch.release();
                }
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(recycle)),
            Err(_) => recycle(),
        }
    }
}

/// One-shot failure or observation point for staged file removal.
#[cfg(test)]
type CleanupHook = Box<dyn FnOnce(&Path) + Send>;

/// Directory cleanup and outstanding file descriptors share one reservation.
type ScratchCharge = Arc<std::sync::Mutex<ByteCharge>>;

/// A staging worker may outlive its waiter. Keep input scratch custody or a
/// download's [`StagedWrite`] alive until the last worker closes its file.
#[derive(Clone)]
pub(super) enum Staging {
    /// Prevent reuse of input scratch after an open file has been unlinked.
    Input {
        /// Shared workspace scratch charge kept alive until the file closes.
        _scratch: Option<ScratchCharge>,
    },
    /// Keep a `/work` download's writer turn, staged path, and split charge
    /// alive across every worker until the last descriptor closes.
    Download {
        /// Shared staged-write owner kept alive until the last descriptor closes.
        _staged: Arc<StagedWrite>,
    },
}

/// A workspace's scratch charge while its directory is being cleaned up.
///
/// [`Self::release`] drops the directory’s share after cleanup. Dropped
/// any other way, because cleanup failed or never ran, it keeps the charge
/// promised for the rest of the process.
struct Custody {
    /// The workspace's whole scratch charge, or `None` when uncharged.
    charge: Option<ScratchCharge>,
    /// The root whose bytes the charge covers, for the log.
    root: PathBuf,
}

impl Custody {
    /// Release directory custody. An unlinked file may still be open.
    fn release(mut self) {
        drop(self.charge.take());
    }
}

impl Drop for Custody {
    /// Keep an unreleased charge for the rest of the process.
    fn drop(&mut self) {
        if let Some(charge) = self.charge.take() {
            let error = std::io::Error::other("the workspace cleanup did not confirm deletion");
            retain(charge, &self.root, &error);
        }
    }
}

/// Keep `charge` promised for the rest of the process for `path`, which
/// survived deletion with `error`, so its bytes are never offered as free.
fn retain(charge: ScratchCharge, path: &Path, error: &std::io::Error) {
    tracing::error!(
        path = %path.display(),
        retained_bytes = charge.lock().unwrap_or_else(std::sync::PoisonError::into_inner).bytes(),
        %error,
        "workspace scratch survived deletion; its bytes stay charged"
    );
    std::mem::forget(charge);
}

/// Removes a workspace root, logging a failure; whether it is gone.
fn remove(root: &Path) -> bool {
    match std::fs::remove_dir_all(root) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(root = %root.display(), %error, "workspace removal failed");
            false
        }
    }
}

/// Empties `root`'s `inputs/`, `work/` and `staging/`, keeping only those
/// three directories, without following any link an invocation left.
///
/// # Errors
/// Returns an IO error when `root` contains an unexpected entry, when one of
/// the three expected directories is missing or not a directory, or when an
/// entry cannot be removed.
fn empty_root(root: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !WORKSPACE_DIRS
            .iter()
            .any(|expected| name == std::ffi::OsStr::new(expected))
        {
            return Err(std::io::Error::other(format!(
                "unexpected workspace root entry {}",
                entry.path().display()
            )));
        }
    }
    for dir in WORKSPACE_DIRS {
        let dir = root.join(dir);
        if !std::fs::symlink_metadata(&dir)?.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

/// The directories every workspace root holds.
const WORKSPACE_DIRS: [&str; 3] = ["inputs", "work", "staging"];

/// One materialized `/inputs` file.
struct Input {
    /// Original slots behind the file.
    sources: BTreeSet<SlotName>,
    /// The declared or stored format, the format `fs.extract` reads it as.
    format: Option<MediaFormat>,
    /// Where the file's content sits in its original source.
    origin: Origin,
}

/// Where an `/inputs` file's content sits in its original source, which
/// decides the coordinates its evidence view cites.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// The file holds the source's own bytes.
    Original,
    /// The file encodes the JSON value at this pointer of its source.
    Selected(String),
    /// The file is derived from its sources at no known coordinate.
    Derived,
}

/// One evidence unit: a passage's text and the canonical original-source
/// citation it is issued under.
type Unit = (Citation, String);

/// Materialized evidence units owned together with the process memory
/// they hold, so the units can never outlive their charge: whoever keeps
/// them, a registered view or a reader, keeps it, and the last owner's drop
/// returns it once. Shared as [`HeldUnits`]; the units are only lent out.
struct EvidenceUnits {
    /// The units.
    units: Vec<Unit>,
    /// The process memory the units take, as [`Workspace::held`] counts it.
    _memory: ByteCharge,
}

impl std::ops::Deref for EvidenceUnits {
    type Target = [Unit];

    /// The units.
    fn deref(&self) -> &[Unit] {
        &self.units
    }
}

/// Shared evidence units and their one charge; clones add no charge.
type HeldUnits = Arc<EvidenceUnits>;

/// The evidence view `fs.extract` registered for its output: the original
/// source's units, valid while the output keeps the bytes it was written
/// with.
struct ExtractedView {
    /// SHA-256 of the output as written.
    digest: [u8; 32],
    /// The original source's units, shared with their charge by every
    /// reader, so dropping the view frees nothing a reader still holds.
    units: HeldUnits,
}

/// How an `/inputs` file's evidence view is made.
enum InputView {
    /// JSON-pointer units of the selected value, each under the selection's
    /// pointer in its source.
    Selected(SlotName, String),
    /// Units of the file read as this extractable format through the
    /// Citation Index, or with no declared format as UTF-8 lines, the units
    /// citation validation accepts for the slot; located when the file holds
    /// the source's own bytes, otherwise each citing the whole source.
    Units {
        /// The one original slot.
        slot: SlotName,
        /// The declared or stored format.
        format: Option<MediaFormat>,
        /// Whether the units' locations are the source's own.
        precise: bool,
    },
    /// One whole-source unit: the format has no located text here.
    Whole(SlotName),
    /// None: a file from more than one original input.
    Unavailable(&'static str),
}

/// One invocation's scratch directory.
pub struct Workspace {
    /// Root holding `inputs/`, `work/`, and the unmounted `staging/`;
    /// emptied for reuse or removed on drop.
    root: PathBuf,
    /// Materialized `/inputs` files by virtual path.
    inputs: BTreeMap<String, Input>,
    /// Staged identities let searches retain only documents with aliases.
    mounts: Mounts,
    /// Bytes the inputs, staged or placed, take from the scratch limit.
    inputs_bytes: u64,
    /// Shared by `/work` readers and held exclusively by one `/work` writer at
    /// a time, so reads see stable files and each writer sees the space the
    /// others left; shared so blocking work can own its access guard.
    access: Arc<tokio::sync::RwLock<()>>,
    /// Limits in force.
    limits: HostedLimits,
    /// The scratch charge for the bytes on disk plus any active Python write.
    /// Input staging files can hold the same charge across cancellation.
    scratch: Option<ScratchCharge>,
    /// Split scratch charges from staged writes whose temporary file cleanup
    /// failed or was abandoned. Never shrunk by subsequent admissions; merged
    /// back into `scratch` once at [`Workspace::drop`] for [`Custody`].
    retained: std::sync::Mutex<Option<ByteCharge>>,
    /// The process memory ledger `fs.extract` charges for the document it
    /// reads and the output it builds, or `None` for an uncharged workspace.
    memory: Option<ByteLedger>,
    /// Where an emptied root returns on drop, or `None` to remove it.
    free: Option<FreeRoots>,
    /// Evidence views of `fs.extract` outputs by `/work` path.
    views: std::sync::Mutex<BTreeMap<String, ExtractedView>>,
    /// The Artifact original each `artifacts.download` placed by `/work`
    /// path, with the digest it was written with.
    downloads: std::sync::Mutex<BTreeMap<String, (Sha256Hex, ArtifactFileRef)>>,
    /// Process memory the evidence references this attempt issued hold,
    /// returned with the workspace when the attempt ends.
    issued: std::sync::Mutex<Option<ByteCharge>>,
    /// The Citation Index of the execution's tenant that evidence views
    /// read documents through, or `None` for a workspace materialized
    /// without an evidence reader, which extracts directly.
    index: Option<TenantIndex>,
    /// A test hook invoked immediately before unlinking a staged temporary
    /// file during failure or cancellation cleanup.
    #[cfg(test)]
    before_stage_cleanup: std::sync::Mutex<Option<CleanupHook>>,
}

impl Workspace {
    /// Write `staged` into a fresh directory under `scratch`, charging its
    /// ledger before each byte is written, or, with `None`, under the system
    /// temporary directory uncharged. Each file is written to the staging
    /// directory and placed exactly as [`Workspaces::open`] places a
    /// streamed one.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an invalid path, a duplicate
    /// path, an unsafe or oversized archive, or scratch over the limit,
    /// [`BlockError::Busy`] when the scratch ledger cannot hold the inputs,
    /// and [`BlockError::Retryable`] for a local IO failure.
    pub fn materialize(
        staged: Vec<Staged>,
        limits: HostedLimits,
        scratch: impl Into<Option<ScratchRoot>>,
    ) -> Result<Self, BlockError> {
        let mut workspace = Self::create(limits, scratch.into())?;
        for (index, file) in staged.into_iter().enumerate() {
            let size = u64::try_from(file.bytes.len()).unwrap_or(u64::MAX);
            workspace.reserve(size)?;
            let path = workspace.staged(index);
            std::fs::write(&path, &file.bytes).map_err(io)?;
            workspace.install(Pending {
                path: file.path,
                body: Body::Staged(path),
                size,
                format: file.format,
                sources: file.sources,
                origin: Origin::Original,
            })?;
        }
        Ok(workspace)
    }

    /// An empty workspace in a fresh directory under `scratch`, or, with
    /// `None`, under the system temporary directory uncharged.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] for a local IO failure.
    fn create(limits: HostedLimits, scratch: Option<ScratchRoot>) -> Result<Self, BlockError> {
        let root = match &scratch {
            Some(scratch) => tempfile::tempdir_in(&scratch.dir),
            None => tempfile::tempdir(),
        }
        .map_err(io)?;
        for dir in WORKSPACE_DIRS {
            std::fs::create_dir(root.path().join(dir)).map_err(io)?;
        }
        // From here the workspace's drop owns the removal.
        Ok(Self::empty(root.keep(), limits, scratch))
    }

    /// A workspace over `root`, which already holds the empty
    /// [`WORKSPACE_DIRS`].
    fn empty(root: PathBuf, limits: HostedLimits, scratch: Option<ScratchRoot>) -> Self {
        Self {
            root,
            inputs: BTreeMap::new(),
            mounts: Mounts::default(),
            inputs_bytes: 0,
            access: Arc::new(tokio::sync::RwLock::new(())),
            limits,
            scratch: scratch
                .map(|scratch| Arc::new(std::sync::Mutex::new(scratch.ledger.empty_charge()))),
            retained: std::sync::Mutex::default(),
            memory: None,
            free: None,
            views: std::sync::Mutex::default(),
            downloads: std::sync::Mutex::default(),
            issued: std::sync::Mutex::default(),
            index: None,
            #[cfg(test)]
            before_stage_cleanup: std::sync::Mutex::default(),
        }
    }

    /// Invoke a test callback before unlinking the next staged file.
    #[cfg(test)]
    pub(super) fn set_before_stage_cleanup(&self, hook: CleanupHook) {
        *self
            .before_stage_cleanup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// Share existing custody with the input staging worker without charging
    /// again.
    fn staging(&self) -> Staging {
        Staging::Input {
            _scratch: self.scratch.clone(),
        }
    }

    /// Retain a split scratch charge whose staged temporary file could not be
    /// confirmed deleted; merged back into `scratch` once at [`Drop`].
    fn retain_staged(&self, charge: ByteCharge) {
        let mut retained = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match retained.as_mut() {
            Some(held) => held.merge(charge),
            None => *retained = Some(charge),
        }
    }

    /// The staging path of the `index`th input, outside every mount.
    fn staged(&self, index: usize) -> PathBuf {
        self.root.join("staging").join(index.to_string())
    }

    /// Charge `bytes` more input to the workspace scratch limit and, for a
    /// charged workspace, its scratch ledger, before they are written.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] past the workspace scratch limit and
    /// [`BlockError::Busy`] when the scratch ledger cannot hold `bytes` now.
    fn reserve(&mut self, bytes: u64) -> Result<(), BlockError> {
        let held = self.inputs_bytes.saturating_add(bytes);
        if held > self.limits.scratch_max_bytes {
            return Err(terminal(format!(
                "the workspace exceeds the {}-byte scratch limit",
                self.limits.scratch_max_bytes
            )));
        }
        if let Some(charge) = &self.scratch {
            charge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_grow(bytes)
                .map_err(|_| BlockError::Busy {
                    reason: "process scratch cannot hold the workspace inputs now".to_owned(),
                })?;
        }
        self.inputs_bytes = held;
        Ok(())
    }

    /// Place `file` under its `/inputs` path: write encoded bytes there,
    /// rename a staged plain file into place, or unpack an archive from its
    /// staged file, then remove that file and return its scratch.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an invalid or duplicate path, an
    /// unsafe or oversized archive, or scratch over the limit,
    /// [`BlockError::Busy`] when the scratch ledger cannot hold an unpacked
    /// entry, and [`BlockError::Retryable`] for a local IO failure.
    fn install(&mut self, file: Pending) -> Result<(), BlockError> {
        relative(&file.path, "/inputs/")
            .ok_or_else(|| terminal(format!("{} is not an /inputs path", file.path)))?;
        let staged = match &file.body {
            Body::Encoded { bytes, .. } => {
                let host =
                    self.claim(&file.path, file.format, &file.sources, file.origin.clone())?;
                return std::fs::write(host, bytes).map_err(io);
            }
            Body::Staged(staged) => staged,
        };
        match file.format {
            Some(MediaFormat::Zip) => self.unzip(&file, staged)?,
            Some(MediaFormat::TarGz) => self.untar(&file, staged)?,
            _ => {
                let host =
                    self.claim(&file.path, file.format, &file.sources, file.origin.clone())?;
                return std::fs::rename(staged, host).map_err(io);
            }
        }
        std::fs::remove_file(staged).map_err(io)?;
        self.inputs_bytes = self.inputs_bytes.saturating_sub(file.size);
        if let Some(charge) = &self.scratch {
            charge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .shrink(file.size);
        }
        Ok(())
    }

    /// Record virtual `/inputs` `path` and return its host path, with its
    /// parent directories created.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a duplicate or unsafe path, and
    /// [`BlockError::Retryable`] for a local IO failure.
    fn claim(
        &mut self,
        path: &str,
        format: Option<MediaFormat>,
        sources: &BTreeSet<SlotName>,
        origin: Origin,
    ) -> Result<PathBuf, BlockError> {
        if self.inputs.contains_key(path) {
            return Err(terminal(format!("{path} is materialized twice")));
        }
        let host = self
            .host(path)
            .ok_or_else(|| terminal(format!("{path} is not under /inputs or /work")))?;
        if let Some(parent) = host.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        self.inputs.insert(
            path.to_owned(),
            Input {
                sources: sources.clone(),
                format,
                origin,
            },
        );
        Ok(host)
    }

    /// Unpack `file`'s zip archive, staged at `staged`, under its path
    /// after [`zip_guard`].
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a guarded limit, an entry that is
    /// a link or escapes the archive, or a file over the file limit, and
    /// [`Self::write_entry`]'s errors.
    fn unzip(&mut self, file: &Pending, staged: &Path) -> Result<(), BlockError> {
        let open = || std::fs::File::open(staged).map_err(io);
        zip_guard(open()?, &self.limits.extract()).map_err(extract_refused)?;
        let mut archive = zip::ZipArchive::new(open()?)
            .map_err(|error| terminal(format!("{}: {error}", file.path)))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| terminal(format!("{}: {error}", file.path)))?;
            if entry.is_symlink() {
                return Err(terminal(format!("{} contains a link", file.path)));
            }
            if entry.is_dir() {
                continue;
            }
            let name = entry.enclosed_name().ok_or_else(|| {
                terminal(format!("{} has an entry outside the archive", file.path))
            })?;
            self.write_entry(file, &name, &mut entry)?;
        }
        Ok(())
    }

    /// Unpack `file`'s tar.gz archive, staged at `staged`, under its path,
    /// admitting only regular files and directories, under the entry, byte,
    /// and ratio limits.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an unreadable archive, a link or
    /// special entry, an escaping path, or a limit, and
    /// [`Self::write_entry`]'s errors.
    fn untar(&mut self, file: &Pending, staged: &Path) -> Result<(), BlockError> {
        let budget = self
            .limits
            .archive_max_bytes
            .min(file.size.saturating_mul(self.limits.archive_max_ratio));
        let unreadable = |error: std::io::Error| terminal(format!("{}: {error}", file.path));
        let staged = std::fs::File::open(staged).map_err(io)?;
        // The decoder is capped, so a header understating sizes cannot
        // inflate the stream past the archive budget.
        let mut decoder =
            flate2::read::GzDecoder::new(std::io::BufReader::new(staged)).take(budget + 1);
        let mut archive = tar::Archive::new(&mut decoder);
        let mut count = 0_usize;
        for entry in archive.entries().map_err(unreadable)? {
            let mut entry = entry.map_err(unreadable)?;
            count += 1;
            if count > self.limits.archive_max_entries {
                return Err(terminal(format!(
                    "{} has more than {} entries",
                    file.path, self.limits.archive_max_entries
                )));
            }
            match entry.header().entry_type() {
                tar::EntryType::Directory => continue,
                tar::EntryType::Regular => {}
                _ => {
                    return Err(terminal(format!(
                        "{} contains a link or special file",
                        file.path
                    )));
                }
            }
            let name = entry.path().map_err(unreadable)?.into_owned();
            if name
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(terminal(format!(
                    "{} has an entry outside the archive",
                    file.path
                )));
            }
            self.write_entry(file, &name, &mut entry)?;
        }
        if decoder.limit() == 0 {
            return Err(terminal(format!(
                "{} decompresses past its {budget}-byte limit",
                file.path
            )));
        }
        Ok(())
    }

    /// Stream an archive entry to `<archive path>/<name>`, typed by
    /// extension, charging scratch before each piece is written and refusing
    /// the entry past the file limit.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for an unreadable or oversized entry,
    /// and [`Self::claim`]'s and [`Self::reserve`]'s errors.
    fn write_entry(
        &mut self,
        archive: &Pending,
        name: &Path,
        entry: &mut impl Read,
    ) -> Result<(), BlockError> {
        let name = name.to_string_lossy();
        let format = name
            .strip_suffix(".tar.gz")
            .map(|_| MediaFormat::TarGz)
            .or_else(|| name.rsplit_once('.').and_then(|(_, ext)| ext.parse().ok()))
            .filter(|format: &MediaFormat| !format.is_archive());
        let host = self.claim(
            &format!("{}/{name}", archive.path),
            format,
            &archive.sources,
            // A member is not its archive's bytes, and no locator names it.
            Origin::Derived,
        )?;
        let mut out = Hashing {
            inner: std::fs::File::create_new(host).map_err(io)?,
            hasher: sha2::Sha256::new(),
        };
        let mut buffer = vec![0_u8; 64 << 10];
        let mut written = 0_u64;
        loop {
            let read = entry
                .read(&mut buffer)
                .map_err(|error| terminal(format!("{}: {error}", archive.path)))?;
            if read == 0 {
                if let Some(format) = format.filter(|format| format.is_extractable()) {
                    let digest = <[u8; 32]>::from(out.hasher.finalize());
                    self.mounts.record(Sha256Hex::from(digest), format);
                }
                return Ok(());
            }
            let read_bytes = u64::try_from(read).unwrap_or(u64::MAX);
            written = written.saturating_add(read_bytes);
            if written > self.limits.file_max_bytes {
                return Err(terminal(format!(
                    "{} has an entry over the file limit",
                    archive.path
                )));
            }
            self.reserve(read_bytes)?;
            out.write_all(&buffer[..read]).map_err(io)?;
        }
    }

    /// The host path of a virtual `/inputs` or `/work` path, or `None` for
    /// any other or unsafe path.
    fn host(&self, path: &str) -> Option<PathBuf> {
        let (dir, rest) = relative(path, "/inputs/")
            .map(|rest| ("inputs", rest))
            .or_else(|| relative(path, "/work/").map(|rest| ("work", rest)))?;
        Some(self.root.join(dir).join(rest))
    }

    /// The host directory mounted at `/inputs`.
    #[must_use]
    pub fn inputs_dir(&self) -> PathBuf {
        self.root.join("inputs")
    }

    /// The host directory mounted at `/work`.
    #[must_use]
    pub fn work_dir(&self) -> PathBuf {
        self.root.join("work")
    }

    /// Wait for shared `/work` read access, returning a [`WorkspaceReader`]
    /// bound to this workspace; dropping it lets a waiting writer in once the
    /// last reader finishes.
    ///
    /// Cancelling the wait gives up the request. The returned reader owns both
    /// the workspace handle and its shared guard, so blocking work moved to
    /// another thread keeps read access until its descriptors close.
    pub async fn reader(self: &Arc<Self>) -> WorkspaceReader {
        let guard = Arc::clone(&self.access).read_owned().await;
        WorkspaceReader {
            workspace: Arc::clone(self),
            _guard: guard,
        }
    }

    /// Wait to be the only `/work` writer, returning a [`WorkspaceWriter`]
    /// bound to this workspace; dropping it lets the next reader or writer in.
    ///
    /// Cancelling the wait gives up the turn. The returned writer owns both
    /// the workspace handle and its exclusive guard, so blocking work moved
    /// to another thread keeps the turn until it ends.
    pub async fn writer(self: &Arc<Self>) -> WorkspaceWriter {
        let guard = Arc::clone(&self.access).write_owned().await;
        WorkspaceWriter {
            workspace: Arc::clone(self),
            _guard: guard,
        }
    }

    /// Freeze `/work` file or directory `path` for publication, read while
    /// holding [`Self::reader`] so no `/work` writer changes it mid-read and
    /// later writes never reach the frozen copy.
    ///
    /// A directory is walked completely or refused: every entry must be a
    /// regular file or directory with a UTF-8 name free of backslashes and
    /// control characters, no two relative paths may match under NFC plus
    /// Unicode case folding, and the tree must stay within the entry, depth,
    /// and byte limits. Nothing is renamed, skipped, or truncated. Every
    /// byte read is charged to process memory first, and the returned charge
    /// covers the frozen copy for as long as the caller keeps it. The read
    /// runs on `work`, so the session settles it before its attempt does.
    ///
    /// # Errors
    /// Returns an [`invalid`] refusal: `publication_path` for a path outside
    /// `/work`, `workspace_missing` for a missing path, `regular_file` for a
    /// special file, `publication_tree` for an entry the tree rules refuse,
    /// `work_budget` for content over the byte limit; a busy host stop when
    /// process memory cannot hold the copy now; and an invocation failure
    /// for an unreadable entry.
    pub async fn freeze(
        self: &Arc<Self>,
        path: &str,
        work: &tokio_util::task::TaskTracker,
    ) -> Result<(Frozen, Option<ByteCharge>), ToolError> {
        if relative(path, "/work/").is_none() {
            return Err(invalid(
                "publication_path",
                "path",
                path,
                format!("{path} is not a file or directory this invocation wrote under /work"),
                "a path under /work without empty, . or .. segments",
            ));
        }
        let reader = self.reader().await;
        let path = path.to_owned();
        // The blocking read owns shared access, so a cancelled caller never
        // lets a writer in while the read still runs.
        work.spawn_blocking(move || reader.snapshot(&path))
            .await
            .map_err(|error| invocation(error.to_string()))?
    }

    /// [`Self::freeze`]'s read of `/work` path `path`; the caller holds
    /// [`Self::reader`] and runs it on the blocking pool.
    ///
    /// # Errors
    /// Returns [`Self::freeze`]'s refusals and failures.
    fn snapshot(&self, path: &str) -> Result<(Frozen, Option<ByteCharge>), ToolError> {
        let rest = relative(path, "/work/").ok_or_else(|| outside(path))?;
        let host = self.work_dir().join(rest);
        let mut charge: Option<ByteCharge> = None;
        let mut read = |host: &Path, bytes: u64| -> Result<Vec<u8>, ToolError> {
            let more = self.charge_memory(bytes)?;
            match (&mut charge, more) {
                (Some(held), Some(more)) => held.merge(more),
                (held, more) => *held = held.take().or(more),
            }
            std::fs::read(host).map_err(failed)
        };
        if !host.symlink_metadata().map_err(|_| missing(path))?.is_dir() {
            let (host, _) = self.file(path)?;
            let name = rest.rsplit('/').next().unwrap_or(rest).to_owned();
            let size = host.metadata().map_err(failed)?.len();
            let bytes = read(&host, size)?;
            return Ok((Frozen::File { name, bytes }, charge));
        }
        let mut tree = Tree::default();
        let mut pending = vec![(host, String::new(), 0_usize)];
        while let Some((dir, prefix, depth)) = pending.pop() {
            for entry in std::fs::read_dir(&dir).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let name = entry.file_name().into_string().map_err(|name| {
                    tree_refused(path, &format!("{} is not UTF-8", name.to_string_lossy()))
                })?;
                let relative = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                tree.admit(path, &name, &relative, self.limits.archive_max_entries)?;
                let meta = entry.path().symlink_metadata().map_err(failed)?;
                if meta.is_dir() {
                    if depth + 1 > PUBLICATION_MAX_DEPTH {
                        return Err(tree_refused(
                            path,
                            &format!("{relative} is deeper than {PUBLICATION_MAX_DEPTH} levels"),
                        ));
                    }
                    tree.directories.push(relative.clone());
                    pending.push((entry.path(), relative, depth + 1));
                } else if meta.is_file() {
                    tree.bytes += meta.len();
                    if tree.bytes > self.limits.work_write_max_bytes {
                        return Err(invalid(
                            "work_budget",
                            "path",
                            path,
                            format!(
                                "{path} holds more than the {}-byte /work limit",
                                self.limits.work_write_max_bytes
                            ),
                            "a smaller file or directory",
                        ));
                    }
                    let bytes = read(&entry.path(), meta.len())?;
                    tree.files.push((relative, bytes));
                } else {
                    return Err(tree_refused(
                        path,
                        &format!("{relative} is a link or special file"),
                    ));
                }
            }
        }
        tree.files.sort();
        tree.directories.sort();
        Ok((
            Frozen::Directory {
                files: tree.files,
                directories: tree.directories,
            },
            charge,
        ))
    }

    /// The sandbox mounts: `/inputs` read-only and `/work` writable up to
    /// the space `/work` may still grow by, which is the smaller of the
    /// `/work` write limit and the scratch left after inputs, less what
    /// `/work` holds now.
    ///
    /// Measured from disk, so a write that later fails or is cancelled
    /// still counts and an overwrite counts once. Opens and walks host
    /// directories, so call it on the blocking pool while holding
    /// [`Self::writer`]; otherwise concurrent writers share the remainder.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] when measuring `/work` fails or a
    /// mount directory cannot open.
    pub fn mounts(&self) -> Result<Vec<MountSpec>, BlockError> {
        let unopened = |error: monty_pool::PoolError| BlockError::Retryable {
            reason: format!("a workspace mount failed: {error}"),
        };
        let room = self.work_room().map_err(|reason| BlockError::Retryable {
            reason: format!("measuring /work failed: {reason}"),
        })?;
        let mut work =
            MountSpec::new("/work", self.work_dir(), MountSpecMode::ReadWrite).map_err(unopened)?;
        work.write_bytes_limit = Some(room);
        Ok(vec![
            MountSpec::new("/inputs", self.inputs_dir(), MountSpecMode::ReadOnly)
                .map_err(unopened)?,
            work,
        ])
    }

    /// The bytes `/work` may still grow by: the smaller of the `/work` write
    /// limit and the scratch left after inputs, less what `/work` holds now,
    /// measured from disk. Call it while holding [`Self::writer`].
    ///
    /// # Errors
    /// Returns [`Self::work_held`]'s measurement error.
    fn work_room(&self) -> Result<u64, String> {
        Ok(self.room_beside(self.work_held()?))
    }

    /// Admit one `/work` write of `bytes` replacing `replaced` existing bytes
    /// (`0` for create-only writes and Python mutations).
    ///
    /// Enforces the local `/work` final size `(held - replaced) + bytes`
    /// against [`Self::work_limit`] and covers the peak scratch total
    /// `inputs_bytes + held + bytes` on the process ledger using checked
    /// arithmetic. Never shrinks [`Self::retained`]. When `split` is `true`,
    /// splits off `bytes` into a separate [`ByteCharge`] for a native
    /// [`StagedWrite`] before any bytes are written.
    ///
    /// On a measurement or arithmetic error, the prior scratch charge stays
    /// untouched. Call only while holding [`Self::writer`].
    ///
    /// # Errors
    /// Returns [`WriteRefusal`] naming the limit, process scratch, or
    /// measurement failure that refused the write.
    fn admit_bytes(
        &self,
        bytes: u64,
        replaced: u64,
        split: bool,
    ) -> Result<Option<ByteCharge>, WriteRefusal> {
        let held = self.work_held().map_err(WriteRefusal::Measure)?;
        let final_work = held
            .checked_sub(replaced)
            .and_then(|kept| kept.checked_add(bytes))
            .ok_or_else(|| WriteRefusal::Measure("workspace byte total overflowed".to_owned()))?;
        if final_work > self.work_limit() {
            return Err(WriteRefusal::Limit);
        }
        let Some(charge) = &self.scratch else {
            return Ok(None);
        };
        let want = self
            .inputs_bytes
            .checked_add(held)
            .and_then(|total| total.checked_add(bytes))
            .ok_or_else(|| WriteRefusal::Measure("workspace byte total overflowed".to_owned()))?;
        let mut charge = charge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let charged = charge.bytes();
        match want.checked_sub(charged) {
            None => charge.shrink(charged - want),
            Some(more) => charge.try_grow(more).map_err(|_| WriteRefusal::Scratch)?,
        }
        if split {
            Ok(Some(
                charge
                    .split(bytes)
                    .expect("admitted scratch charge covers staged bytes"),
            ))
        } else {
            Ok(None)
        }
    }

    /// A process memory charge of `bytes`, or `None` for an uncharged
    /// workspace.
    ///
    /// # Errors
    /// Returns a busy host stop when process memory cannot hold `bytes`
    /// now, so the Agent session stops rather than answering the model.
    fn charge_memory(&self, bytes: u64) -> Result<Option<ByteCharge>, ToolError> {
        self.memory
            .as_ref()
            .map(|memory| memory.try_charge(bytes).map_err(|_| memory_busy()))
            .transpose()
    }

    /// Offer `citation`'s next reference to `emit` as
    /// [`EvidenceReferences::issue_with`] does, charging process memory for
    /// the citation the collection keeps while the attempt lives; a passage
    /// `emit` does not show returns its charge.
    ///
    /// # Errors
    /// Returns a busy host stop, issuing nothing, when process memory cannot
    /// hold one more reference now.
    pub(super) fn issue(
        &self,
        references: &EvidenceReferences,
        citation: &Citation,
        emit: impl FnOnce(&str) -> bool,
    ) -> Result<bool, ToolError> {
        let bytes = (std::mem::size_of::<Citation>() + citation.slot.as_str().len()) as u64
            + match &citation.locator {
                Some(Locator::JsonPointer(pointer)) => pointer.len() as u64,
                _ => 0,
            };
        let mut held = self
            .issued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match held.as_mut() {
            Some(charge) => charge.try_grow(bytes).map_err(|_| memory_busy())?,
            None => *held = self.charge_memory(bytes)?,
        }
        let shown = references.issue_with(citation, emit);
        if !shown && let Some(charge) = held.as_mut() {
            charge.shrink(bytes);
        }
        Ok(shown)
    }

    /// Bytes `/work` holds on disk now, failing on any incomplete scan or
    /// arithmetic overflow so callers retain their prior charge on uncertainty.
    ///
    /// # Errors
    /// Returns a description of the directory, entry, metadata, or arithmetic
    /// failure.
    fn work_held(&self) -> Result<u64, String> {
        measure_dir_bytes(&self.work_dir())
    }

    /// Maximum regular-file bytes `/work` may hold after inputs.
    fn work_limit(&self) -> u64 {
        self.limits.work_write_max_bytes.min(
            self.limits
                .scratch_max_bytes
                .saturating_sub(self.inputs_bytes),
        )
    }

    /// The room `/work` has while it holds `held` bytes.
    fn room_beside(&self, held: u64) -> u64 {
        self.work_limit().saturating_sub(held)
    }

    /// Original slots behind `/inputs` file `path`.
    #[must_use]
    pub fn sources(&self, path: &str) -> Option<&BTreeSet<SlotName>> {
        self.inputs.get(path).map(|input| &input.sources)
    }

    /// Read an already resolved workspace file on the blocking pool.
    /// Admit the length from the open handle and never read past that charge.
    ///
    /// # Errors
    /// Returns busy before allocation or an invocation failure for local IO.
    fn read_charged(&self, host: &Path) -> Result<(Vec<u8>, Option<ByteCharge>), ToolError> {
        let mut file = std::fs::File::open(host).map_err(failed)?;
        let size = file.metadata().map_err(failed)?.len();
        let charge = self.charge_memory(size)?;
        let mut bytes = vec![0; usize::try_from(size).map_err(|_| memory_busy())?];
        file.read_exact(&mut bytes).map_err(failed)?;
        Ok((bytes, charge))
    }

    /// The bytes of regular workspace file `path` with the process memory
    /// charge covering them, its declared or stored format, else the one
    /// its extension names, and, for an `/inputs` file holding exactly one
    /// input's own bytes, that input's slot: the original `artifacts.open`
    /// reports.
    ///
    /// The file's length is charged before it is read, and the read stops
    /// at that length, so the charge covers the bytes for as long as the
    /// caller keeps it beside them.
    ///
    /// # Errors
    /// Returns [`Self::file`]'s refusals, a busy host stop when process
    /// memory cannot hold the file now, and an [`invocation`] failure for
    /// a local read error.
    fn opened(&self, path: &str) -> Result<OpenedFile, ToolError> {
        let (host, _) = self.file(path)?;
        let (bytes, charge) = self.read_charged(&host)?;
        let input = self.inputs.get(path);
        let format = input
            .and_then(|input| input.format)
            .or_else(|| super::evidence::extension_format(path));
        let slot = input
            .filter(|input| input.origin == Origin::Original && input.sources.len() == 1)
            .and_then(|input| input.sources.first().cloned());
        Ok(OpenedFile {
            bytes,
            charge,
            format,
            slot,
        })
    }

    /// `fs.list`: files under virtual directory `dir` with their sizes and,
    /// for `/inputs` files, the original slots they came from.
    ///
    /// Collection stops at the tool result limit, and the `/work` walk at a
    /// proportional entry count, so a tree of many small or empty files
    /// costs no more than the result it fills; `truncated` says so.
    ///
    /// # Errors
    /// Returns a `workspace_path` [`invalid`] refusal for a path outside the
    /// workspace.
    fn list(&self, dir: &str) -> Result<Value, ToolError> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        if prefix != "/inputs/" && prefix != "/work/" && self.host(dir).is_none() {
            return Err(outside(dir));
        }
        let mut files = Collected::new(
            &json!({"files": [], "truncated": false}),
            self.limits.tool_result_max_bytes,
        );
        let mut truncated = false;
        for (path, input) in self
            .inputs
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
        {
            let size = self
                .host(path)
                .and_then(|host| std::fs::metadata(host).ok())
                .map_or(0, |meta| meta.len());
            let evidence = !matches!(
                self.input_view(path),
                Some(InputView::Unavailable(_)) | None
            );
            if !files.push(
                json!({"path": path, "size_bytes": size, "sources": input.sources, "evidence": evidence}),
            ) {
                truncated = true;
                break;
            }
        }
        if !truncated && ("/work/".starts_with(&prefix) || prefix.starts_with("/work/")) {
            let (found, cut) = walkdir(&self.work_dir(), self.walk_limit());
            truncated = cut;
            for (path, size) in found {
                let path = format!("/work/{path}");
                if !path.starts_with(&prefix) {
                    continue;
                }
                let evidence = self.registered(&path) && self.units_of(&path)?.is_ok();
                if !files.push(
                    json!({"path": path, "size_bytes": size, "sources": [], "evidence": evidence}),
                ) {
                    truncated = true;
                    break;
                }
            }
        }
        Ok(json!({"files": files.items, "truncated": truncated}))
    }

    /// `fs.read`: the UTF-8 lines of `path` from piece `start`, each with
    /// its line locator, bounded by the tool result limit by their actual
    /// JSON size; `next` resumes.
    ///
    /// Lines longer than an eighth of the result budget are split into
    /// pieces that keep the line's locator, so every character of a long
    /// line is reachable by following `next`. Piece indices depend only on
    /// the file and the limits. `sources` names the original slots of an
    /// `/inputs` file and is empty for `/work` files. Nothing is parsed.
    ///
    /// # Errors
    /// Returns [`Self::text`]'s errors and a `result_limit` [`invalid`]
    /// refusal for a path too long for any piece to fit the limit.
    fn read(&self, path: &str, start: usize) -> Result<Value, ToolError> {
        let (text, sources) = self.text(path)?;
        let units = lines(&text);
        let mut out = Collected::new(
            &json!({"path": path, "sources": sources, "units": [], "next": usize::MAX}),
            self.limits.tool_result_max_bytes,
        );
        let piece = (out.room() / 8).max(4);
        let mut next = None;
        let pieces = units.flat_map(|(locator, text)| {
            pieces(text, piece).map(move |text| (locator.clone(), text))
        });
        for (index, (locator, text)) in pieces.enumerate().skip(start) {
            if !out.push(json!({"locator": locator, "text": text})) {
                if out.items.is_empty() {
                    return Err(invalid(
                        "result_limit",
                        "path",
                        path,
                        format!(
                            "{path} cannot be read within the {}-byte tool result limit",
                            self.limits.tool_result_max_bytes
                        ),
                        "a shorter path",
                    ));
                }
                next = Some(index);
                break;
            }
        }
        Ok(json!({"path": path, "sources": sources, "units": out.items, "next": next}))
    }

    /// `fs.read` in evidence view: the canonical evidence units of `path`
    /// from piece `start`, each with its original `source` citation and the
    /// `reference` `references` issues for it, bounded like [`Self::read`];
    /// `next` resumes.
    ///
    /// The units are the original source's, never a derived file's own
    /// lines: an `/inputs` text file's lines, a JSON file's leaves, one
    /// whole-source unit for a format with no located text, or an
    /// `fs.extract` output's original pages, slides, lines, or pointers.
    /// Only a returned piece is issued a reference.
    ///
    /// # Errors
    /// Returns [`Self::evidence`]'s errors and a `result_limit` [`invalid`]
    /// refusal for a path too long for any piece to fit the limit.
    fn read_evidence(
        &self,
        path: &str,
        start: usize,
        references: &EvidenceReferences,
    ) -> Result<Value, ToolError> {
        let units = self.evidence(path)?;
        #[cfg(test)]
        let _pressure = pg_tests::pressure_after_projection();
        let mut out = Collected::new(
            &json!({"path": path, "units": [], "next": usize::MAX}),
            self.limits.tool_result_max_bytes,
        );
        let piece = (out.room() / 8).max(4);
        let mut next = None;
        let pieces = units
            .iter()
            .flat_map(|(citation, text)| pieces(text, piece).map(move |text| (citation, text)));
        for (index, (citation, text)) in pieces.enumerate().skip(start) {
            let shown = self.issue(references, citation, |reference| {
                out.push(json!({"text": text, "reference": reference, "source": citation}))
            })?;
            if !shown {
                if out.items.is_empty() {
                    return Err(invalid(
                        "result_limit",
                        "path",
                        path,
                        format!(
                            "{path} cannot be read within the {}-byte tool result limit",
                            self.limits.tool_result_max_bytes
                        ),
                        "a shorter path",
                    ));
                }
                next = Some(index);
                break;
            }
        }
        Ok(json!({"path": path, "units": out.items, "next": next}))
    }

    /// `fs.search`: one hit per text line matching `search`, with its line
    /// locator, a bounded snippet, and the file's original slots, across
    /// `/inputs` and readable `/work` text in path then line order, bounded
    /// by the tool result limit.
    ///
    /// A literal query matches as written; `regex` reads it as Rust regex
    /// syntax. Both ignore case unless `case_sensitive`. `path` scopes the
    /// search to one file or, recursively, one directory; `glob` keeps the
    /// files whose basename (a pattern without `/`) or path relative to the
    /// scoped directory (the file's parent for a file scope, the workspace
    /// root without a scope) it matches, `*` within one segment and `**`
    /// across segments. Binary and non-UTF-8 files are skipped unparsed.
    /// Files are visited lazily and the `/work` walk is capped like
    /// [`Self::list`], so the search stops as soon as the result is full.
    ///
    /// # Errors
    /// Returns an [`invalid`] refusal: `search_query` for an empty query,
    /// `search_pattern` for an invalid pattern, [`glob`]'s refusals, and
    /// [`Self::scope`]'s.
    fn search(&self, search: &Search, references: &EvidenceReferences) -> Result<Value, ToolError> {
        if search.query.is_empty() {
            return Err(invalid(
                "search_query",
                "query",
                "",
                "the search query is empty".to_owned(),
                "non-empty text or regex",
            ));
        }
        let pattern = if search.regex {
            search.query.clone()
        } else {
            regex::escape(&search.query)
        };
        let matcher = regex::RegexBuilder::new(&pattern)
            .case_insensitive(!search.case_sensitive)
            .build()
            .map_err(|error| {
                invalid(
                    "search_pattern",
                    "query",
                    &search.query,
                    format!("the search pattern is invalid: {error}"),
                    "Rust regex syntax",
                )
            })?;
        let scope = search
            .path
            .as_deref()
            .map(|path| self.scope(path))
            .transpose()?;
        let glob = search.glob.as_deref().map(glob).transpose()?;
        let base = match &scope {
            None => "/".to_owned(),
            Some(Scope::File(path)) => path
                .rsplit_once('/')
                .map_or_else(String::new, |(parent, _)| format!("{parent}/")),
            Some(Scope::Dir(prefix)) => prefix.clone(),
        };
        let mut matches = Collected::new(
            &json!({"matches": [], "truncated": false}),
            self.limits.tool_result_max_bytes,
        );
        let (work, cut) = walkdir(&self.work_dir(), self.walk_limit());
        let candidates = self
            .inputs
            .keys()
            .cloned()
            .chain(work.into_iter().map(|(path, _)| format!("/work/{path}")))
            .filter(|path| match &scope {
                None => true,
                Some(Scope::File(file)) => path == file,
                Some(Scope::Dir(prefix)) => path.starts_with(prefix.as_str()),
            })
            .filter(|path| {
                glob.as_ref().is_none_or(|(pattern, nested)| {
                    let name = if *nested {
                        path.strip_prefix(base.as_str()).unwrap_or(path)
                    } else {
                        path.rsplit('/').next().unwrap_or(path)
                    };
                    pattern.matches_with(
                        name,
                        glob::MatchOptions {
                            case_sensitive: true,
                            require_literal_separator: true,
                            require_literal_leading_dot: false,
                        },
                    )
                })
            });
        if search.view == View::Evidence {
            return self.search_evidence(candidates, cut, &matcher, references);
        }
        for path in candidates {
            let Ok((text, sources)) = self.text(&path) else {
                continue;
            };
            for (locator, line) in lines(&text) {
                let Some(found) = matcher.find(line) else {
                    continue;
                };
                let hit = json!({
                    "path": path,
                    "locator": locator,
                    "snippet": snippet(line, found.start()),
                    "sources": sources,
                });
                if !matches.push(hit) {
                    return Ok(json!({"matches": matches.items, "truncated": true}));
                }
            }
        }
        Ok(json!({"matches": matches.items, "truncated": cut}))
    }

    /// The evidence view of [`Self::search`] over `candidates`: one match
    /// per evidence unit `matcher` finds, with its bounded snippet, original
    /// `source`, and the `reference` issued for it. `unavailable` counts the
    /// files skipped for having no evidence view, so a search never reads as
    /// covering them; `fs.list` names which files have one. `cut` says the
    /// walk left `/work` files out of `candidates`, so the result is
    /// truncated even when no match fills it.
    ///
    /// # Errors
    /// Returns [`Self::units_for`]'s host failures, such as a busy stop when
    /// process memory cannot hold a file, rather than counting the file.
    fn search_evidence(
        &self,
        candidates: impl Iterator<Item = String>,
        cut: bool,
        matcher: &regex::Regex,
        references: &EvidenceReferences,
    ) -> Result<Value, ToolError> {
        let mut matches = Collected::new(
            &json!({"matches": [], "truncated": false, "unavailable": usize::MAX}),
            self.limits.tool_result_max_bytes,
        );
        let mut unavailable = 0_usize;
        let mut documents = Documents::default();
        for path in candidates {
            let Ok(units) = self.units_for(&path, &mut documents)? else {
                unavailable += 1;
                continue;
            };
            for (citation, text) in units.iter() {
                let Some(found) = matcher.find(text) else {
                    continue;
                };
                let shown = self.issue(references, citation, |reference| {
                    matches.push(json!({
                        "path": path,
                        "text": snippet(text, found.start()),
                        "reference": reference,
                        "source": citation,
                    }))
                })?;
                if !shown {
                    return Ok(
                        json!({"matches": matches.items, "truncated": true, "unavailable": unavailable}),
                    );
                }
            }
        }
        Ok(json!({"matches": matches.items, "truncated": cut, "unavailable": unavailable}))
    }

    /// How `/inputs` file `path`'s evidence view is made, or `None` for a
    /// path that is not an `/inputs` file.
    fn input_view(&self, path: &str) -> Option<InputView> {
        let input = self.inputs.get(path)?;
        let mut sources = input.sources.iter();
        let (Some(slot), None) = (sources.next(), sources.next()) else {
            return Some(InputView::Unavailable(
                "does not come from exactly one original input, so no passage of it names one source",
            ));
        };
        if let Origin::Selected(pointer) = &input.origin {
            return Some(InputView::Selected(slot.clone(), pointer.clone()));
        }
        let units = |format| InputView::Units {
            slot: slot.clone(),
            format,
            precise: input.origin == Origin::Original,
        };
        Some(match input.format {
            None => units(None),
            Some(format) if format.is_extractable() => units(Some(format)),
            _ => InputView::Whole(slot.clone()),
        })
    }

    /// Whether `fs.extract` registered an evidence view for `/work` file
    /// `path`, current or not.
    fn registered(&self, path: &str) -> bool {
        self.views
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(path)
    }

    /// The evidence units of workspace file `path`, each paired with its
    /// canonical original-source citation, refusing a file with none.
    ///
    /// # Errors
    /// Returns [`Self::units_of`]'s errors and an `evidence_view`
    /// [`invalid`] refusal naming why the file has no evidence view.
    fn evidence(&self, path: &str) -> Result<HeldUnits, ToolError> {
        self.units_of(path)?.map_err(|why| {
            invalid(
                "evidence_view",
                "view",
                path,
                format!("{path} has no evidence view: it {why}"),
                "an /inputs file of one original input, or an unchanged fs.extract output",
            )
        })
    }

    /// Read one file without retaining its document for another path.
    ///
    /// # Errors
    /// Returns [`Self::units_for`]'s errors.
    fn units_of(&self, path: &str) -> Result<Result<HeldUnits, &'static str>, ToolError> {
        self.units_for(path, &mut Documents::default())
    }

    /// The evidence units of workspace file `path`, each paired with its
    /// canonical original-source citation, or why it has none.
    ///
    /// An `/inputs` file's units are projected on each call from its bytes'
    /// shared Citation Index output, which a document's first access builds
    /// and later accesses reuse, and hold process memory for their
    /// materialized form, beside the read's own charge while it lasts, until
    /// the caller drops them. A
    /// `/work` file has units only as an unchanged `fs.extract` output of
    /// one original input: its bytes are hashed against the output as
    /// written, and a changed file loses its view for good, whether
    /// `fs.write` or `code.run` changed it. Its readers share the view's
    /// units and charge, which outlive the view until the last reader drops.
    ///
    /// # Errors
    /// Returns [`Self::file`]'s errors, a busy host stop when process memory
    /// cannot hold the read or its index, and an [`invocation`] failure for a
    /// local IO failure or an index that cannot be read or written now; a
    /// file with no evidence view is not an error.
    fn units_for(
        &self,
        path: &str,
        documents: &mut Documents<Option<Arc<Indexed>>>,
    ) -> Result<Result<HeldUnits, &'static str>, ToolError> {
        let (host, _) = self.file(path)?;
        if let Some(view) = self.input_view(path) {
            let mut found = Units::new(self.projection_charge());
            let (slot, format, precise) = match view {
                InputView::Unavailable(why) => return Ok(Err(why)),
                InputView::Whole(slot) => return Ok(Ok(Self::held(&slot, found, false)?)),
                InputView::Selected(slot, selection) => {
                    let (bytes, source) = self.read_charged(&host)?;
                    let mut decoded = self.projection_charge();
                    let Ok(value) =
                        wyrd_extract::decode(&bytes, &mut decoded).map_err(|_| memory_busy())?
                    else {
                        return Ok(Err("does not read as JSON"));
                    };
                    drop(bytes);
                    drop(source);
                    found.json(&value, &selection).map_err(|_| memory_busy())?;
                    drop(value);
                    drop(decoded);
                    return Ok(Ok(Self::held(&slot, found, true)?));
                }
                InputView::Units {
                    slot,
                    format,
                    precise,
                } => (slot, format, precise),
            };
            let (bytes, mut held) = self.read_charged(&host)?;
            if let Some(format) = format {
                let (indexed, extracted);
                let output = if let Some(index) = &self.index {
                    indexed = index
                        .project(&bytes, format, documents, Some(&self.mounts), |output| {
                            Ok(output.ok())
                        })
                        .map_err(host_stop)?;
                    indexed.as_ref().map(|entry| &entry.output)
                } else {
                    extracted = self.extract_document(&bytes, format, held.as_mut())?;
                    extracted.as_ref().ok()
                };
                let Some(output) = output else {
                    return Ok(Err("does not read as its format"));
                };
                found.document(output, &bytes).map_err(|_| memory_busy())?;
            } else if let Ok(text) = std::str::from_utf8(&bytes) {
                found.lines(text).map_err(|_| memory_busy())?;
            }
            // The units now own their text. Release the source and any
            // standalone extraction before allocating the citations.
            drop(bytes);
            drop(held);
            return Ok(Ok(Self::held(&slot, found, precise)?));
        }
        let registered = {
            let views = self
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            views
                .get(path)
                .map(|view| (view.digest, Arc::clone(&view.units)))
        };
        let Some((digest, units)) = registered else {
            return Ok(Err(
                "is scratch with no original source; only an fs.extract output of an /inputs file has one",
            ));
        };
        let (bytes, _held) = self.read_charged(&host)?;
        if <[u8; 32]>::from(sha2::Sha256::digest(&bytes)) != digest {
            self.views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(path);
            return Ok(Err(
                "changed after fs.extract wrote it; extract the original again to a new path",
            ));
        }
        Ok(Ok(units))
    }

    /// Extract directly for an explicit tool call or a workspace without an
    /// index. The caller keeps the charge while it uses the output.
    ///
    /// # Errors
    /// Returns a busy host stop when the output cannot grow. A document
    /// refusal stays distinct so each tool can report it to the model.
    fn extract_document(
        &self,
        bytes: &[u8],
        format: MediaFormat,
        held: Option<&mut ByteCharge>,
    ) -> Result<Result<ExtractOutput, ExtractError>, ToolError> {
        let limits = self.limits.extract();
        match held {
            Some(charge) => Extraction::charged(&limits, charge)
                .run_charged(bytes, format)
                .map_err(|_| memory_busy()),
            None => Ok(Extraction::new(&limits).run(bytes, format)),
        }
    }

    /// Standalone workspaces can run without process resources. Hosted
    /// workspaces always use the process ledger, including during projection.
    fn projection_charge(&self) -> ByteCharge {
        self.memory.as_ref().map_or_else(
            || ByteLedger::new(u64::MAX).empty_charge(),
            ByteLedger::empty_charge,
        )
    }

    /// Move projected buffers into citations. Admit the destination slots
    /// and their source names while the original vector still exists.
    ///
    /// # Errors
    /// Returns a busy host stop when process memory cannot hold them.
    fn held(slot: &SlotName, found: Units, precise: bool) -> Result<HeldUnits, ToolError> {
        let (items, mut memory) = found.into_parts();
        let capacity = items.len().max(1);
        let bytes =
            size_of::<EvidenceUnits>() + capacity * (size_of::<Unit>() + slot.as_str().len());
        memory.try_grow(bytes as u64).map_err(|_| memory_busy())?;
        let mut units = Vec::with_capacity(capacity);
        let mut released = items.capacity() * size_of::<(Locator, String)>();
        for (locator, text) in items {
            if !precise && let Locator::JsonPointer(pointer) = &locator {
                released += pointer.capacity();
            }
            units.push((
                Citation {
                    slot: slot.clone(),
                    locator: precise.then_some(locator),
                    quote: None,
                },
                text,
            ));
        }
        if units.is_empty() {
            units.push((
                Citation {
                    slot: slot.clone(),
                    locator: None,
                    quote: None,
                },
                String::new(),
            ));
        }
        memory.shrink(released as u64);
        Ok(Arc::new(EvidenceUnits {
            units,
            _memory: memory,
        }))
    }

    /// The host path of `path`, a file path under `/work` that does not
    /// exist yet, named by argument `field`.
    ///
    /// # Errors
    /// Returns an [`invalid`] refusal: `output_path` for a path outside
    /// `/work` and `output_exists` for a path that exists.
    fn new_target(&self, path: &str, field: &str) -> Result<PathBuf, ToolError> {
        let rest = relative(path, "/work/").ok_or_else(|| {
            new_path(
                path,
                field,
                format!("{path} is not a new file path under /work"),
            )
        })?;
        let target = self.work_dir().join(rest);
        if target.symlink_metadata().is_ok() {
            return Err(exists(path, field));
        }
        Ok(target)
    }

    /// Create the missing parents of `target`, the host path of new `/work`
    /// file `path`, refusing a parent that resolves outside `/work`.
    ///
    /// # Errors
    /// Returns an `output_path` [`invalid`] refusal for a parent that escapes
    /// `/work` and an [`invocation`] failure for local IO.
    fn confine_parent(&self, target: &Path, path: &str, field: &str) -> Result<(), ToolError> {
        let Some(parent) = target.parent() else {
            return Ok(());
        };
        std::fs::create_dir_all(parent).map_err(failed)?;
        let confined = parent
            .canonicalize()
            .ok()
            .zip(self.work_dir().canonicalize().ok())
            .is_some_and(|(parent, work)| parent.starts_with(work));
        if confined {
            Ok(())
        } else {
            Err(new_path(path, field, format!("{path} escapes /work")))
        }
    }

    /// The Artifact original `artifacts.download` placed at `/work` file
    /// `path`, if the file still holds bytes with digest `sha256`.
    pub fn downloaded(&self, path: &str, sha256: &Sha256Hex) -> Option<ArtifactFileRef> {
        self.downloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
            .filter(|(written, _)| written == sha256)
            .map(|(_, original)| original.clone())
    }

    /// Most `/work` entries a list or search visits: no result could show
    /// more, since every listed entry takes more than 16 bytes.
    const fn walk_limit(&self) -> usize {
        self.limits.tool_result_max_bytes / 16
    }

    /// The search scope `path` names: one workspace file, or a directory as
    /// its `/`-terminated prefix.
    ///
    /// # Errors
    /// Returns a `workspace_missing` [`invalid`] refusal for a path naming
    /// neither.
    fn scope(&self, path: &str) -> Result<Scope, ToolError> {
        if self.file(path).is_ok() {
            return Ok(Scope::File(path.to_owned()));
        }
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let input_dir = prefix == "/inputs/"
            || self
                .inputs
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(input, _)| input.starts_with(&prefix));
        let work_dir = prefix == "/work/"
            || relative(path.trim_end_matches('/'), "/work/").is_some_and(|rest| {
                self.work_dir()
                    .join(rest)
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir())
            });
        if input_dir || work_dir {
            Ok(Scope::Dir(prefix))
        } else {
            Err(missing(path))
        }
    }

    /// The UTF-8 text and sources of workspace file `path`.
    ///
    /// # Errors
    /// Returns [`Self::file`]'s errors, a `utf8_text` [`invalid`] refusal
    /// for bytes that are not UTF-8 text, and an [`invocation`] failure for
    /// a local IO failure.
    fn text(&self, path: &str) -> Result<(String, Value), ToolError> {
        let (host, sources) = self.file(path)?;
        let text = String::from_utf8(std::fs::read(&host).map_err(failed)?).map_err(|_| {
            invalid(
                "utf8_text",
                "path",
                path,
                format!(
                    "{path} is not UTF-8 text; read its evidence view, extract it with fs.extract, or read it with code.run"
                ),
                "a UTF-8 text file",
            )
        })?;
        Ok((text, sources))
    }

    /// The host path and sources of regular workspace file `path`: a
    /// materialized `/inputs` file, or a `/work` file within the work budget.
    ///
    /// # Errors
    /// Returns an [`invalid`] refusal: `workspace_path` for a path outside
    /// the workspace, `workspace_missing` for a missing file,
    /// `regular_file` for a directory or link, and `work_budget` for an
    /// oversized file.
    fn file(&self, path: &str) -> Result<(PathBuf, Value), ToolError> {
        if let Some(input) = self.inputs.get(path) {
            return Ok((
                self.host(path).ok_or_else(|| outside(path))?,
                json!(input.sources),
            ));
        }
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let directory = || {
            invalid(
                "regular_file",
                "path",
                path,
                format!("{path} is a directory; list it with fs.list"),
                "a regular file",
            )
        };
        if prefix == "/inputs/"
            || prefix == "/work/"
            || self
                .inputs
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(input, _)| input.starts_with(&prefix))
        {
            return Err(directory());
        }
        let host = self.host(path).ok_or_else(|| outside(path))?;
        let meta = relative(path, "/work/")
            .and_then(|_| host.symlink_metadata().ok())
            .ok_or_else(|| missing(path))?;
        if meta.is_dir() {
            return Err(directory());
        }
        if !meta.is_file() {
            return Err(invalid(
                "regular_file",
                "path",
                path,
                format!("{path} is not a regular file"),
                "a regular file",
            ));
        }
        if meta.len() > self.limits.work_write_max_bytes {
            return Err(invalid(
                "work_budget",
                "path",
                path,
                format!("{path} exceeds the work budget"),
                "a file within the /work write budget",
            ));
        }
        Ok((host, json!([])))
    }
}

/// Shared `/work` read access bound to the [`Workspace`] it guards.
///
/// Acquired through [`Workspace::reader`]. Every operation that reads the
/// mutable `/work` tree runs through this handle, so concurrent readers can
/// enter together while writers wait until the last reader finishes. No
/// general `Deref` is exposed so callers cannot reach unrestricted methods.
pub struct WorkspaceReader {
    /// The workspace whose `/work` read access this handle owns.
    workspace: Arc<Workspace>,
    /// Release shared access only after the blocking read closes its files.
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl WorkspaceReader {
    /// Own shared read access while a publication reads its snapshot.
    ///
    /// # Errors
    /// Propagates path, budget and IO failures from the workspace.
    fn snapshot(self, path: &str) -> Result<(Frozen, Option<ByteCharge>), ToolError> {
        self.workspace.snapshot(path)
    }

    /// Read regular workspace file `path` whole for `artifacts.open` under
    /// this shared read guard.
    ///
    /// # Errors
    /// Returns path and budget refusals, a busy host stop when process memory
    /// cannot hold the file now, and an invocation failure for local IO.
    pub fn opened(&self, path: &str) -> Result<OpenedFile, ToolError> {
        self.workspace.opened(path)
    }

    /// `fs.list` under this shared read guard.
    ///
    /// # Errors
    /// Returns a `workspace_path` refusal for a path outside the workspace.
    pub fn list(&self, dir: &str) -> Result<Value, ToolError> {
        self.workspace.list(dir)
    }

    /// `fs.read` under this shared read guard.
    ///
    /// # Errors
    /// Returns text-reading errors and a `result_limit` refusal for an
    /// oversized path.
    pub fn read(&self, path: &str, start: usize) -> Result<Value, ToolError> {
        self.workspace.read(path, start)
    }

    /// `fs.read` evidence view under this shared read guard.
    ///
    /// # Errors
    /// Returns path, evidence-view, and budget refusals, a busy host stop when
    /// process memory cannot hold the view or reference, and invocation
    /// failures for local IO.
    pub fn read_evidence(
        &self,
        path: &str,
        start: usize,
        references: &EvidenceReferences,
    ) -> Result<Value, ToolError> {
        self.workspace.read_evidence(path, start, references)
    }

    /// `fs.search` under this shared read guard.
    ///
    /// # Errors
    /// Returns scope, glob, regex, and budget refusals, a busy host stop when
    /// process memory cannot hold an evidence view or reference, and
    /// invocation failures for local IO.
    pub fn search(
        &self,
        search: &Search,
        references: &EvidenceReferences,
    ) -> Result<Value, ToolError> {
        self.workspace.search(search, references)
    }
}

/// Single cleanup scope guard for one native [`StagedWrite`].
///
/// Owns the exclusive [`WorkspaceWriter`], the private temporary file path
/// under `root/staging/`, and the split scratch [`ByteCharge`]. Calling
/// [`Self::cleanup_now`] unlinks the file inline and either returns or retains
/// the charge before releasing the writer turn. Dropping an armed guard
/// without running [`Self::cleanup_now`] (for example when a `spawn_blocking`
/// cleanup task is abandoned during runtime shutdown) automatically retains
/// the charge on the workspace before releasing the writer turn.
struct StagedCleanup {
    /// Exclusive writer turn, dropped only after cleanup finishes or retains.
    writer: WorkspaceWriter,
    /// Private temporary file under `root/staging/` created with `create_new`.
    temp_path: PathBuf,
    /// Split scratch charge covering `temp_path`, if charged.
    charge: Option<ByteCharge>,
}

impl StagedCleanup {
    /// Mark the staged file published, merging its split scratch charge back
    /// into the workspace's main charge and shrinking obsolete `replaced`
    /// bytes while still holding the exclusive writer turn.
    fn disarm_published(&mut self, replaced: u64) {
        let Some(staged) = self.charge.take() else {
            return;
        };
        if let Some(main) = &self.writer.workspace.scratch {
            let mut main = main
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            main.merge(staged);
            main.shrink(replaced);
        }
    }

    /// Unlink the staged temporary file inline on the current thread,
    /// releasing its split scratch charge on confirmed deletion or retaining
    /// it separately on the workspace when deletion fails.
    fn cleanup_now(mut self) {
        #[cfg(test)]
        {
            let hook = self
                .writer
                .workspace
                .before_stage_cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook(&self.temp_path);
            }
        }
        match std::fs::remove_file(&self.temp_path) {
            Ok(()) => {
                drop(self.charge.take());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                drop(self.charge.take());
            }
            Err(error) => {
                tracing::warn!(
                    path = %self.temp_path.display(),
                    %error,
                    "staged workspace file removal failed; retaining its scratch charge"
                );
                if let Some(charge) = self.charge.take() {
                    self.writer.workspace.retain_staged(charge);
                }
            }
        }
    }
}

impl Drop for StagedCleanup {
    /// Retain the split scratch charge if cleanup was abandoned without
    /// confirming deletion of the temporary file.
    fn drop(&mut self) {
        if let Some(charge) = self.charge.take() {
            tracing::error!(
                path = %self.temp_path.display(),
                retained_bytes = charge.bytes(),
                "staged workspace cleanup was abandoned; retaining its scratch charge"
            );
            self.writer.workspace.retain_staged(charge);
        }
    }
}

/// Workspace-owned staged native write for `artifacts.download`, `fs.extract`,
/// and `fs.write`.
///
/// Constructed only by consuming a matching [`WorkspaceWriter`], moving the
/// exclusive writer turn, private temporary path under `root/staging/`, split
/// scratch charge, and destination identity together. Publication atomically
/// renames the staged file into `/work` via [`rustix::fs::renameat_with`]
/// inline; every failure, refused placement, or cancellation shares the single
/// [`StagedCleanup`] path.
pub(super) struct StagedWrite {
    /// Cleanup guard owning the writer turn, temporary path, and split charge;
    /// `None` once published or explicitly cleaned up inline.
    cleanup: Option<StagedCleanup>,
    /// Final host path under `/work`.
    target: PathBuf,
    /// Publication rules and the size of the previous file, if any.
    placement: Placement,
}

/// A new output never replaces an existing destination. Only `fs.write` may do so.
enum Placement {
    /// Create-only publication, preserving the logical destination and argument name.
    Create {
        /// Logical `/work/...` destination path reported in refusals and
        /// recorded on publication, distinct from [`StagedWrite::target`]'s
        /// resolved host path.
        destination: String,
        /// Tool argument name reported in validation refusals (for example
        /// `"output_path"` or `"destination"`).
        field: &'static str,
    },
    /// Replace a checked regular file, returning its previous bytes on success.
    Replace(u64),
}

impl StagedWrite {
    /// Stage a new extraction or verified download under the same budget and confinement rules.
    ///
    /// # Errors
    /// Refuses invalid parents or insufficient capacity. Only errors opening
    /// the private file use the caller’s `on_create_error` mapping.
    fn create(
        writer: WorkspaceWriter,
        target: PathBuf,
        destination: &str,
        field: &'static str,
        bytes: u64,
        on_create_error: fn(std::io::Error) -> ToolError,
    ) -> Result<(Self, std::fs::File), ToolError> {
        Self::prepare(
            writer,
            target,
            Placement::Create {
                destination: destination.to_owned(),
                field,
            },
            bytes,
            destination,
            &[],
            on_create_error,
        )
    }

    /// Reserve before creating the private temporary file under staging.
    ///
    /// # Errors
    /// Returns a repairable local limit, process Busy or a host failure.
    fn prepare(
        writer: WorkspaceWriter,
        target: PathBuf,
        placement: Placement,
        bytes: u64,
        path: &str,
        missing_parents: &[PathBuf],
        on_create_error: fn(std::io::Error) -> ToolError,
    ) -> Result<(Self, std::fs::File), ToolError> {
        let replaced = match placement {
            Placement::Create { .. } => 0,
            Placement::Replace(size) => size,
        };
        let charge = match writer.workspace.admit_bytes(bytes, replaced, true) {
            Ok(charge) => charge,
            Err(WriteRefusal::Scratch) => {
                return Err(host_stop(BlockError::Busy {
                    reason: WriteRefusal::Scratch.to_string(),
                }));
            }
            Err(refusal @ WriteRefusal::Measure(_)) => {
                return Err(host_stop(BlockError::Retryable {
                    reason: refusal.to_string(),
                }));
            }
            Err(refusal @ WriteRefusal::Limit) => {
                let (field, message) = match &placement {
                    Placement::Create { field, .. } => {
                        (*field, format!("{path} cannot be written: {refusal}"))
                    }
                    Placement::Replace(_) => (
                        "content",
                        format!("{path} would exceed the /work write budget"),
                    ),
                };
                return Err(invalid(
                    "work_budget",
                    field,
                    path,
                    message,
                    "fewer or smaller /work files",
                ));
            }
        };
        match &placement {
            Placement::Create { field, .. } => {
                writer.workspace.confine_parent(&target, path, field)?;
            }
            Placement::Replace(_) => {
                for directory in missing_parents {
                    std::fs::create_dir(directory).map_err(failed)?;
                }
            }
        }
        let temp_path = writer
            .workspace
            .root
            .join("staging")
            .join(format!("write-{}", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(on_create_error)?;
        Ok((
            Self {
                cleanup: Some(StagedCleanup {
                    writer,
                    temp_path,
                    charge,
                }),
                target,
                placement,
            },
            file,
        ))
    }

    /// The workspace guarded by this staged write.
    fn workspace(&self) -> &Workspace {
        &self
            .cleanup
            .as_ref()
            .expect("StagedWrite still owns its cleanup guard")
            .writer
            .workspace
    }

    /// Share this staged download's custody with staging workers until every
    /// descriptor closes.
    fn staging(self: &Arc<Self>) -> Staging {
        Staging::Download {
            _staged: Arc::clone(self),
        }
    }

    /// Clean up the staged temporary file inline on the current blocking
    /// worker before returning an error to the caller.
    fn abort(mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup.cleanup_now();
        }
    }

    /// Atomically publish the staged file into `/work` via
    /// [`rustix::fs::renameat_with`], then run `after_publish` while still
    /// holding the exclusive writer turn.
    ///
    /// On success, merges the split charge back into the workspace's main
    /// charge, shrinks `replaced`, disarms cleanup, runs `after_publish`, and
    /// releases the writer turn inline with no background task. On failure,
    /// cleans up the temporary file inline before returning the error.
    ///
    /// # Errors
    /// Returns an `output_exists` validation refusal when a create-only
    /// destination appeared meanwhile, or an invocation failure for local IO.
    fn publish_with(mut self, after_publish: impl FnOnce(&Workspace)) -> Result<(), ToolError> {
        let mut cleanup = self
            .cleanup
            .take()
            .expect("StagedWrite still owns its cleanup guard before publication");
        let (flags, replaced) = match self.placement {
            Placement::Create { .. } => (rustix::fs::RenameFlags::NOREPLACE, 0),
            Placement::Replace(bytes) => (rustix::fs::RenameFlags::empty(), bytes),
        };
        let renamed = rustix::fs::renameat_with(
            rustix::fs::CWD,
            &cleanup.temp_path,
            rustix::fs::CWD,
            &self.target,
            flags,
        )
        .map_err(std::io::Error::from);
        match renamed {
            Ok(()) => {
                cleanup.disarm_published(replaced);
                after_publish(&cleanup.writer.workspace);
                Ok(())
            }
            Err(error) => {
                cleanup.cleanup_now();
                match &self.placement {
                    Placement::Create { destination, field } => {
                        Err(placed(error, destination, field))
                    }
                    Placement::Replace(_) => Err(failed(error)),
                }
            }
        }
    }

    /// Finish a verified download: verify no staging worker still shares this
    /// owner, atomically rename the staged file into `/work` without replacing
    /// an existing file, and record `original` for bytes with digest `sha256`.
    ///
    /// # Errors
    /// Returns an `output_exists` validation refusal when the destination
    /// appeared meanwhile, or an invocation failure if a worker still holds a
    /// clone or local IO fails.
    pub(super) fn place_download(
        self: Arc<Self>,
        sha256: Sha256Hex,
        original: ArtifactFileRef,
    ) -> Result<(), ToolError> {
        let staged = Arc::try_unwrap(self)
            .map_err(|_| invocation("staged download still has an active worker".to_owned()))?;
        let Placement::Create {
            ref destination, ..
        } = staged.placement
        else {
            unreachable!("downloads are create-only")
        };
        let destination = destination.clone();
        staged.publish_with(|workspace| {
            workspace
                .downloads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(destination, (sha256, original));
        })
    }
}

impl Drop for StagedWrite {
    /// On cancellation or unwind before publication, hand cleanup and full
    /// writer custody to the blocking pool without waiting in the caller.
    fn drop(&mut self) {
        let Some(cleanup) = self.cleanup.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(move || cleanup.cleanup_now())),
            Err(_) => cleanup.cleanup_now(),
        }
    }
}

/// Prepared `artifacts.download` holding the already-opened staging descriptor
/// alongside its shared [`StagedWrite`] owner.
///
/// Field order closes `file` before dropping `staged` if cancelled before
/// staging starts.
pub(super) struct PreparedDownload {
    /// Already-opened descriptor under `root/staging/`, declared first so it
    /// closes before `staged` releases custody.
    file: std::fs::File,
    /// Shared staged-write owner moved into workers via [`StagedWrite::staging`].
    staged: Arc<StagedWrite>,
}

impl PreparedDownload {
    /// Hand the file and its owner to the same staging worker. Only a verified
    /// transfer returns the right to install the file.
    ///
    /// # Errors
    /// Propagates the evidence transfer failure after scheduling cleanup.
    pub(super) async fn transfer(
        self,
        evidence: &TenantEvidence,
        stored: &super::evidence::StoredFile,
    ) -> Result<Arc<StagedWrite>, BlockError> {
        evidence
            .stage_download(stored, self.file, self.staged.staging())
            .await?;
        Ok(self.staged)
    }
}

/// Exclusive `/work` writer turn bound to the [`Workspace`] it guards.
///
/// Acquired through [`Workspace::writer`]. Every operation that resizes
/// shared scratch or mutates `/work` runs through this handle, so no caller
/// can change the workspace's reservation without owning its matching writer
/// turn. Native mutations consume this handle into a single [`StagedWrite`].
pub struct WorkspaceWriter {
    /// The workspace whose `/work` turn this handle owns.
    workspace: Arc<Workspace>,
    /// Release the turn only after the last worker has finished.
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl WorkspaceWriter {
    /// The sandbox mounts measured under this writer turn: `/inputs` read-only
    /// and `/work` writable up to the space `/work` may still grow by.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] when measuring `/work` fails or a
    /// mount directory cannot open.
    pub fn mounts(&self) -> Result<Vec<MountSpec>, BlockError> {
        self.workspace.mounts()
    }

    /// Admit one Python `/work` write of `bytes` (`replaced = 0`) under this
    /// writer turn, returning the turn on success.
    ///
    /// # Errors
    /// Returns [`WriteRefusal`] naming the limit, scratch, or measurement
    /// failure that refused the write after releasing this writer turn.
    pub(super) fn admit_write(self, bytes: u64) -> Result<Self, WriteRefusal> {
        self.workspace.admit_bytes(bytes, 0, false)?;
        Ok(self)
    }

    /// `fs.extract`: run the shared extractor over workspace file `path` and
    /// write its `ExtractOutput` JSON to the new `/work` file `output_path`
    /// through [`StagedWrite`].
    ///
    /// # Errors
    /// Returns validation refusals for an invalid, missing, unextractable, or
    /// existing path or exceeded `/work` budget, a busy host stop when process
    /// memory or scratch cannot hold the extraction, and an invocation failure
    /// for local IO or serialization errors.
    pub(super) fn extract(self, path: &str, output_path: &str) -> Result<Value, ToolError> {
        let (host, sources) = self.workspace.file(path)?;
        let format = self
            .workspace
            .inputs
            .get(path)
            .and_then(|input| input.format)
            .or_else(|| {
                path.rsplit_once('.')
                    .and_then(|(_, extension)| extension.parse().ok())
            })
            .filter(|format: &MediaFormat| format.is_extractable())
            .ok_or_else(|| {
                invalid(
                    "extractable_document",
                    "path",
                    path,
                    format!("{path} is not an extractable document"),
                    "a PDF, DOCX, PPTX, XLSX, HTML, or other extractable document",
                )
            })?;
        let target = self.workspace.new_target(output_path, "output_path")?;
        let (bytes, mut held) = self.workspace.read_charged(&host)?;
        let output = self
            .workspace
            .extract_document(&bytes, format, held.as_mut())?
            .map_err(|error| {
                invalid(
                    "extraction_refused",
                    "path",
                    path,
                    format!("{path} cannot be extracted: {}", error.0),
                    "a well-formed document within the extraction limits",
                )
            })?;
        // Only the staged file holds the complete encoding.
        let written = crate::verification::encoded_len(&output, true);
        let (staged, file) =
            StagedWrite::create(self, target, output_path, "output_path", written, failed)?;
        let prepared = (|| -> Result<Option<ExtractedView>, ToolError> {
            let digest = {
                let mut writer = Hashing {
                    inner: std::io::BufWriter::new(file),
                    hasher: sha2::Sha256::new(),
                };
                serde_json::to_writer_pretty(&mut writer, &output).map_err(|error| {
                    invocation(format!("the extraction does not serialize: {error}"))
                })?;
                std::io::Write::flush(&mut writer).map_err(failed)?;
                <[u8; 32]>::from(writer.hasher.finalize())
            };
            // The output's evidence view is its one original source's units, so a
            // passage found in it is cited where it sits in that source. Only a
            // source's own bytes in a declared format have locations citation
            // validation can read; any other lineage cites the whole source.
            let input = staged.workspace().inputs.get(path).and_then(|input| {
                let mut sources = input.sources.iter();
                let slot = sources.next().filter(|_| sources.next().is_none())?;
                Some((
                    slot,
                    input.format.is_some() && input.origin == Origin::Original,
                ))
            });
            input
                .map(|(slot, precise)| -> Result<ExtractedView, ToolError> {
                    let mut found = Units::new(staged.workspace().projection_charge());
                    found.document(&output, &bytes).map_err(|_| memory_busy())?;
                    Ok(ExtractedView {
                        digest,
                        units: Workspace::held(slot, found, precise)?,
                    })
                })
                .transpose()
        })();
        let view = match prepared {
            Ok(view) => view,
            Err(error) => {
                staged.abort();
                return Err(error);
            }
        };
        let evidence = view.is_some();
        staged.publish_with(|workspace| {
            if let Some(view) = view {
                workspace
                    .views
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(output_path.to_owned(), view);
            }
        })?;
        Ok(json!({
            "output_path": output_path,
            "sources": sources,
            "extractor_version": EXTRACT_VERSION,
            "evidence": evidence,
        }))
    }

    /// Begin `artifacts.download` of `size` bytes to new `/work` file
    /// `destination`: admit the write, confine its parents, and open its
    /// private staged file under `root/staging/`, consuming this writer turn
    /// into a shared [`StagedWrite`].
    ///
    /// # Errors
    /// Returns validation refusals for an invalid or existing destination or
    /// exceeded `/work` budget, a busy host stop when process scratch cannot
    /// hold the file now, a retryable host stop when measuring `/work` or
    /// opening the private staging file fails, and an invocation failure for
    /// other local IO errors.
    pub(super) fn begin_download(
        self,
        destination: &str,
        size: u64,
    ) -> Result<PreparedDownload, ToolError> {
        let target = self.workspace.new_target(destination, "destination")?;
        let (staged, file) = StagedWrite::create(
            self,
            target,
            destination,
            "destination",
            size,
            download_stage_failed,
        )?;
        Ok(PreparedDownload {
            file,
            staged: Arc::new(staged),
        })
    }

    /// `fs.write`: create or atomically replace the regular `/work` file
    /// `path` with UTF-8 `content` through [`StagedWrite`].
    ///
    /// # Errors
    /// Returns validation refusals for an invalid path, non-directory parent,
    /// non-regular target, or exceeded `/work` budget, a busy host stop when
    /// process scratch cannot hold the write now, and an invocation failure
    /// for local IO errors.
    pub(super) fn write(self, path: &str, content: &str) -> Result<Value, ToolError> {
        let rest = relative(path, "/work/").ok_or_else(|| {
            invalid(
                "write_path",
                "path",
                path,
                format!("{path} is not a file path under /work; /inputs is read-only"),
                "a file path under /work without empty, . or .. segments",
            )
        })?;
        let segments: Vec<&str> = rest.split('/').collect();
        let (name, parents) = segments.split_last().ok_or_else(|| outside(path))?;
        let mut parent = self.workspace.work_dir();
        let mut missing_parents = Vec::new();
        for segment in parents {
            parent.push(segment);
            if !missing_parents.is_empty() {
                missing_parents.push(parent.clone());
                continue;
            }
            match parent.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(invalid(
                        "write_parent",
                        "path",
                        path,
                        format!("a parent of {path} is a file, link, or special file"),
                        "a path whose existing parents are directories",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing_parents.push(parent.clone());
                }
                Err(error) => return Err(failed(error)),
            }
        }
        let target = parent.join(name);
        let replaced = match target.symlink_metadata() {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => {
                return Err(invalid(
                    "regular_file",
                    "path",
                    path,
                    format!("{path} is a directory, link, or special file"),
                    "a new or existing regular file",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(host_stop(BlockError::Retryable {
                    reason: format!("measuring /work failed: {error}"),
                }));
            }
        };
        let bytes = u64::try_from(content.len()).unwrap_or(u64::MAX);
        let (staged, file) = StagedWrite::prepare(
            self,
            target,
            Placement::Replace(replaced),
            bytes,
            path,
            &missing_parents,
            failed,
        )?;
        let written = {
            let mut file = file;
            file.write_all(content.as_bytes()).map_err(failed)
        };
        if let Err(error) = written {
            staged.abort();
            return Err(error);
        }
        staged.publish_with(|workspace| {
            // The new bytes are scratch, never the extraction a view described.
            workspace
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(path);
        })?;
        Ok(json!({"path": path, "bytes": bytes}))
    }
}

/// Which view of a file `fs.search` and `fs.read` show.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// The file's own UTF-8 lines.
    #[default]
    File,
    /// The original evidence the file holds, each passage with a reference.
    Evidence,
}

/// The arguments of one `fs.search`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// The view searched; the file's own lines by default.
    #[serde(default)]
    pub view: View,
    /// The text, or with `regex` the pattern, a line must contain.
    pub query: String,
    /// Read `query` as Rust regex syntax instead of literal text.
    #[serde(default)]
    pub regex: bool,
    /// Match case exactly instead of ignoring it.
    #[serde(default)]
    pub case_sensitive: bool,
    /// One workspace file or directory to search instead of all of them.
    #[serde(default)]
    pub path: Option<String>,
    /// A filename pattern the searched files must match.
    #[serde(default)]
    pub glob: Option<String>,
}

/// What one `fs.search` scope names.
enum Scope {
    /// Exactly this workspace file.
    File(String),
    /// Every file under this `/`-terminated directory prefix.
    Dir(String),
}

/// `pattern` compiled as a filename glob, and whether it matches whole
/// relative paths (it holds a `/`) rather than basenames.
///
/// # Errors
/// Returns a `search_glob` [`invalid`] refusal for an absolute, `..`, or
/// malformed pattern.
fn glob(pattern: &str) -> Result<(glob::Pattern, bool), ToolError> {
    let refused = |message: String| {
        invalid(
            "search_glob",
            "glob",
            pattern,
            message,
            "a relative glob without .. segments",
        )
    };
    if pattern.starts_with('/') || pattern.split('/').any(|segment| segment == "..") {
        return Err(refused(format!(
            "the glob {pattern} must be relative without .. segments"
        )));
    }
    let compiled = glob::Pattern::new(pattern)
        .map_err(|error| refused(format!("the glob {pattern} is invalid: {error}")))?;
    Ok((compiled, pattern.contains('/')))
}

/// The relative remainder of `path` under `prefix` when every segment is
/// a plain name.
fn relative<'p>(path: &'p str, prefix: &str) -> Option<&'p str> {
    path.strip_prefix(prefix).filter(|rest| {
        rest.split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
    })
}

/// Total bytes of regular files under `dir`, never following links.
///
/// Unlike [`walkdir`], this does not materialize or sort paths and fails on
/// any directory read, entry, metadata, or arithmetic error so capacity
/// accounting never treats an incomplete scan as zero.
///
/// # Errors
/// Returns a message describing the failing filesystem or arithmetic step.
fn measure_dir_bytes(dir: &Path) -> Result<u64, String> {
    let mut total = 0_u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let entries = std::fs::read_dir(&next).map_err(|error| error.kind().to_string())?;
        for entry in entries {
            let entry = entry.map_err(|error| error.kind().to_string())?;
            let path = entry.path();
            let meta =
                std::fs::symlink_metadata(&path).map_err(|error| error.kind().to_string())?;
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                total = total
                    .checked_add(meta.len())
                    .ok_or_else(|| "workspace size overflow".to_owned())?;
            }
        }
    }
    Ok(total)
}

/// Regular files under `dir` as `(relative path, size)`, never following
/// links, sorted by path; stops after visiting `most` entries and then
/// reports `true`.
fn walkdir(dir: &Path, most: usize) -> (Vec<(String, u64)>, bool) {
    let mut found = Vec::new();
    let mut visited = 0_usize;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > most {
                found.sort();
                return (found, true);
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file()
                && let Ok(rest) = entry.path().strip_prefix(dir)
            {
                found.push((rest.to_string_lossy().into_owned(), meta.len()));
            }
        }
    }
    found.sort();
    (found, false)
}

/// Most directory levels below a published directory's root.
// ponytail: fixed depth bound; make it a Deployment limit if trees need it.
const PUBLICATION_MAX_DEPTH: usize = 32;

/// A `/work` file or directory frozen for publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frozen {
    /// One regular file.
    File {
        /// Its basename.
        name: String,
        /// Its bytes.
        bytes: Vec<u8>,
    },
    /// One directory tree, every path relative to its root.
    Directory {
        /// Every regular file and its bytes, sorted by path.
        files: Vec<(String, Vec<u8>)>,
        /// Every directory, empty ones included, sorted.
        directories: Vec<String>,
    },
}

/// A directory tree being frozen.
#[derive(Default)]
struct Tree {
    /// Regular files and their bytes.
    files: Vec<(String, Vec<u8>)>,
    /// Directories.
    directories: Vec<String>,
    /// Folded relative paths seen so far.
    folded: std::collections::HashSet<unicase::UniCase<String>>,
    /// File bytes so far.
    bytes: u64,
}

impl Tree {
    /// Admit entry `name` at `relative` under published `path`: a safe name,
    /// no collision under NFC plus case folding, and within `most` entries.
    ///
    /// # Errors
    /// Returns a `publication_tree` refusal naming the violated rule.
    fn admit(
        &mut self,
        path: &str,
        name: &str,
        relative: &str,
        most: usize,
    ) -> Result<(), ToolError> {
        use unicode_normalization::UnicodeNormalization as _;
        if name.contains('\\') || name.chars().any(char::is_control) {
            return Err(tree_refused(
                path,
                &format!("{relative:?} holds a backslash or control character"),
            ));
        }
        if !self
            .folded
            .insert(unicase::UniCase::unicode(relative.nfc().collect()))
        {
            return Err(tree_refused(
                path,
                &format!("{relative} collides with another entry ignoring case and normalization"),
            ));
        }
        if self.folded.len() > most {
            return Err(tree_refused(
                path,
                &format!("it holds more than {most} entries"),
            ));
        }
        Ok(())
    }
}

/// A directory publication refused because of `reason`.
fn tree_refused(path: &str, reason: &str) -> ToolError {
    invalid(
        "publication_tree",
        "path",
        path,
        format!("{path} cannot be published: {reason}"),
        "a tree of regular files and directories with distinct UTF-8 names",
    )
}

/// A writer hashing every byte it passes to `inner`.
struct Hashing<W> {
    /// Where the bytes go.
    inner: W,
    /// SHA-256 of the bytes written so far.
    hasher: sha2::Sha256,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// `text` in consecutive pieces of at most `size` bytes on character
/// boundaries; empty text is one empty piece. `size` must be at least 4,
/// the longest UTF-8 character.
fn pieces(text: &str, size: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let (head, tail) = text.split_at(text.floor_char_boundary(size));
        rest = (!tail.is_empty()).then_some(tail);
        Some(head)
    })
}

/// JSON items gathered until their serialized size would overflow a tool
/// result whose fixed envelope is already accounted for.
struct Collected {
    /// Items that fit.
    items: Vec<Value>,
    /// Bytes still free for items and their separators.
    room: usize,
}

impl Collected {
    /// Room for items in a `max`-byte result shaped like `envelope`, whose
    /// item array is empty and whose other fields are at their largest.
    fn new(envelope: &Value, max: usize) -> Self {
        Self {
            items: Vec::new(),
            room: max.saturating_sub(envelope.to_string().len()),
        }
    }

    /// Bytes still free for items.
    const fn room(&self) -> usize {
        self.room
    }

    /// Keep `item` when its serialized size and separator fit; `false`
    /// once the result is full.
    fn push(&mut self, item: Value) -> bool {
        let size = item.to_string().len() + 1;
        if size > self.room {
            return false;
        }
        self.room -= size;
        self.items.push(item);
        true
    }
}

/// At most 160 bytes of `text` from 40 before the match at byte `at`,
/// cut on UTF-8 boundaries and independent of the match's length, so a
/// regex spanning a long line still yields a hit that fits the result.
fn snippet(text: &str, at: usize) -> String {
    let text = &text[text.floor_char_boundary(at.saturating_sub(40))..];
    text[..text.floor_char_boundary(160)].to_owned()
}

/// A terminal error with `reason`.
const fn terminal(reason: String) -> BlockError {
    BlockError::Terminal { reason }
}

/// A retryable local IO failure.
fn io(error: std::io::Error) -> BlockError {
    BlockError::Retryable {
        reason: format!("workspace IO failed: {error}"),
    }
}

/// A local IO failure during a tool call.
fn failed(error: std::io::Error) -> ToolError {
    invocation(format!("workspace IO failed: {error}"))
}

/// A retryable host stop when opening a private download staging file fails.
fn download_stage_failed(error: std::io::Error) -> ToolError {
    host_stop(stage_failed(error))
}

/// A tool call the model can repair: Validation naming the violated `rule`,
/// the argument `field`, its `value`, and what was `expected`.
fn invalid(rule: &str, field: &str, value: &str, message: String, expected: &str) -> ToolError {
    tool_error(&WyrdError::Validation {
        message,
        details: json!({"rule": rule, "field": field, "value": value, "expected": expected}),
    })
}

/// A path outside `/inputs` and `/work`, or with an unsafe segment.
fn outside(path: &str) -> ToolError {
    invalid(
        "workspace_path",
        "path",
        path,
        format!("{path} is not under /inputs or /work"),
        "a path under /inputs or /work without empty, . or .. segments",
    )
}

/// The refusal of `path`, named by `field`, as a new `/work` file path,
/// saying why in `message`.
fn new_path(path: &str, field: &str, message: String) -> ToolError {
    invalid(
        "output_path",
        field,
        path,
        message,
        "a new file path under /work",
    )
}

/// The refusal of new `/work` file `path`, named by `field`, that exists.
fn exists(path: &str, field: &str) -> ToolError {
    invalid(
        "output_exists",
        field,
        path,
        format!("{path} already exists"),
        "a /work path that does not exist yet",
    )
}

/// The refusal of a no-clobber rename into new `/work` file `path` that
/// failed with `error`.
fn placed(error: std::io::Error, path: &str, field: &str) -> ToolError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        exists(path, field)
    } else {
        failed(error)
    }
}

/// A workspace path naming no file or directory.
fn missing(path: &str) -> ToolError {
    invalid(
        "workspace_missing",
        "path",
        path,
        format!("{path} does not exist"),
        "a path fs.list reports",
    )
}

#[cfg(test)]
mod pg_tests;
#[cfg(test)]
mod tests;
