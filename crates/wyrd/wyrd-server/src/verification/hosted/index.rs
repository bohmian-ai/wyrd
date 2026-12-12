//! The server Citation Index: one persistent, shared canonical extraction
//! per tenant document.
//!
//! Workspace evidence views (`fs.search`/`fs.read` with `view='evidence'`)
//! and required-citation validation both need a supported document's
//! canonical [`ExtractOutput`]. [`CitationIndex`] is the one process owner
//! that produces it: the bytes the server itself acquired and verified are
//! hashed here, and the output is looked up by `(tenant, sha256,
//! extractor version)` in process memory, then in the tenant's internal
//! storage object ([`tenant_path::citation_index`]), and only then extracted
//! with the shared server extractor and written back. A later verification,
//! including one in a restarted process over the same storage, reuses it.
//!
//! The index saves parsing work only. It never grants access: a caller
//! reaches it only after the usual tenant, source, tool and selection
//! authorization read the bytes, and the key's tenant and digest come from
//! that read, never from client upload metadata. Concurrent misses of one key
//! coalesce into one build. A refused document, a cancelled build, or a
//! storage or memory failure publishes nothing, so a later access retries.
//! Output capacity is admitted as the document grows. A separate retention
//! budget bounds the cache. An output larger than that budget is returned
//! to its caller, charged while it is used, and served from storage next.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError, Weak};

use futures_util::TryStreamExt as _;
use vala_verify::blocks::BlockError;
use wyrd_extract::{EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::DataTenantId;
use wyrd_spec::MediaFormat;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::verifier::extract::ExtractOutput;
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path;
use wyrd_storage::{StorageHandle, ValidatedPath};

/// Bytes of canonical outputs the process keeps in memory between uses.
// ponytail: a fixed budget beside the process ledger; derive it from the
// Deployment memory limit if retention measurably matters.
pub const RETAINED_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// One index identity: tenant, server-computed digest, and the extractor
/// [`profile`] that produced the output.
type Key = (DataTenantId, Sha256Hex, String);

/// The extractor identity of an output: [`EXTRACT_VERSION`], the format the
/// bytes were read as, and the limits they were read under.
///
/// Equal bytes declared as different formats extract differently, and a
/// lowered limit must refuse what it refuses on a cold build, so each is part
/// of the identity; a changed limit or version builds a new entry.
#[must_use]
pub fn profile(format: MediaFormat, limits: &ExtractLimits) -> String {
    let ExtractLimits {
        archive_max_bytes,
        archive_max_entries,
        archive_max_ratio,
        extract_max_pages,
        extract_text_max_bytes,
    } = limits;
    format!(
        "{EXTRACT_VERSION}/{format}/{archive_max_bytes}-{archive_max_entries}-\
         {archive_max_ratio}-{extract_max_pages}-{extract_text_max_bytes}"
    )
}

/// A canonical output and the process memory its use holds.
///
/// The charge lives as long as the output: a retained entry and every
/// caller share one [`Arc`], and the last drop returns the memory.
#[derive(Debug)]
pub struct Indexed {
    /// The canonical extraction of the document.
    pub output: ExtractOutput,
    /// Process memory charged for `output`, held until the last reader drops it.
    _memory: ByteCharge,
}

/// Lookup outcomes observed by one [`CitationIndex`] since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexCounts {
    /// Lookups answered from process memory.
    pub memory_hit: u64,
    /// Lookups answered from the persisted index object.
    pub storage_hit: u64,
    /// Lookups that ran the extractor and published its output.
    pub extracted: u64,
    /// Lookups that found another lookup building their key and waited for
    /// it instead of building again.
    pub waited: u64,
}

/// Outputs kept in process memory, least recently used evicted first.
#[derive(Default)]
struct Retained {
    /// Each retained output, its retained size, and when it was last used.
    entries: HashMap<Key, (Arc<Indexed>, u64, u64)>,
    /// Retained bytes across `entries`.
    bytes: u64,
    /// The use clock.
    tick: u64,
}

/// The process-lifetime Citation Index shared by every execution.
pub struct CitationIndex {
    /// Process memory, charged for every output in use or retained.
    memory: ByteLedger,
    /// Most bytes of outputs retained between uses.
    retain_max_bytes: u64,
    /// Outputs retained between uses.
    retained: Mutex<Retained>,
    /// One build lock per key being looked up, so concurrent misses build
    /// once; entries die with their last waiter.
    builds: Mutex<HashMap<Key, Weak<Mutex<()>>>>,
    /// Lookups answered from memory.
    memory_hits: AtomicU64,
    /// Lookups answered from storage.
    storage_hits: AtomicU64,
    /// Lookups that extracted.
    extracted: AtomicU64,
    /// Lookups that waited on another's build.
    waited: AtomicU64,
}

impl CitationIndex {
    /// An empty index charging `memory` and retaining at most
    /// `retain_max_bytes` of outputs between uses.
    #[must_use]
    pub fn new(memory: ByteLedger, retain_max_bytes: u64) -> Self {
        Self {
            memory,
            retain_max_bytes,
            retained: Mutex::default(),
            builds: Mutex::default(),
            memory_hits: AtomicU64::new(0),
            storage_hits: AtomicU64::new(0),
            extracted: AtomicU64::new(0),
            waited: AtomicU64::new(0),
        }
    }

    /// An index over an unbounded ledger that retains everything, for an
    /// evidence reader a test builds outside a server's hosted blocks.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unbounded() -> Arc<Self> {
        Arc::new(Self::new(ByteLedger::new(u64::MAX), u64::MAX))
    }

    /// The lookup outcomes since this index started.
    #[must_use]
    pub fn counts(&self) -> IndexCounts {
        IndexCounts {
            memory_hit: self.memory_hits.load(Ordering::Relaxed),
            storage_hit: self.storage_hits.load(Ordering::Relaxed),
            extracted: self.extracted.load(Ordering::Relaxed),
            waited: self.waited.load(Ordering::Relaxed),
        }
    }

    /// The canonical output of `bytes` read as `format` for `tenant`, from
    /// memory, then `storage`, then a fresh extraction under `limits` that
    /// is written back to `storage`.
    ///
    /// Runs blocking work and drives the storage IO on `runtime`, so call it
    /// from a blocking-pool thread, never an async task. `bytes` must be the
    /// bytes the caller's authorized read verified; the key is their SHA-256
    /// computed here.
    ///
    /// # Errors
    /// Returns `Ok(Err(_))` with the extractor's refusal for a document that
    /// does not extract, which is never recorded, [`BlockError::Busy`] when
    /// process memory cannot hold the output, and [`BlockError::Retryable`]
    /// when the index object cannot be read or written now. Neither error
    /// publishes an entry, so a later lookup retries.
    ///
    /// # Panics
    /// Panics when called from inside an async task, as
    /// [`tokio::runtime::Handle::block_on`] does.
    #[tracing::instrument(
        level = "debug",
        name = "verification.citation_index",
        skip_all,
        fields(%tenant, %format, bytes = bytes.len(), outcome = tracing::field::Empty)
    )]
    pub fn output(
        &self,
        storage: &StorageHandle,
        runtime: &tokio::runtime::Handle,
        tenant: DataTenantId,
        bytes: &[u8],
        format: MediaFormat,
        limits: &ExtractLimits,
    ) -> Result<Result<Arc<Indexed>, ExtractError>, BlockError> {
        let key: Key = (tenant, Sha256Hex::digest(bytes), profile(format, limits));
        if let Some(found) = self.remembered(&key) {
            return Ok(Ok(self.hit(&self.memory_hits, "memory_hit", found)));
        }
        let build = self.build_lock(&key);
        let _building = match build.try_lock() {
            Ok(building) => building,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.waited.fetch_add(1, Ordering::Relaxed);
                build.lock().unwrap_or_else(PoisonError::into_inner)
            }
        };
        if let Some(found) = self.remembered(&key) {
            return Ok(Ok(self.hit(&self.memory_hits, "memory_hit", found)));
        }
        let path = tenant_path::citation_index(tenant, &key.1, &key.2).map_err(|_| {
            BlockError::Terminal {
                reason: "the extractor profile is not a valid index path".to_owned(),
            }
        })?;
        if let Some((stored, _body)) = runtime.block_on(self.read(storage, &path))? {
            let mut charge = self.memory.empty_charge();
            if let Ok(output) = wyrd_extract::reload(&stored, format, &mut charge).map_err(busy)? {
                let found = self.retain(key, output, charge);
                return Ok(Ok(self.hit(&self.storage_hits, "storage_hit", found)));
            }
            tracing::warn!("a citation index object does not decode; extracting again");
        }
        let mut charge = self.memory.empty_charge();
        let output = match Extraction::charged(limits, &mut charge)
            .run_charged(bytes, format)
            .map_err(busy)?
        {
            Ok(output) => output,
            Err(refused) => return Ok(Err(refused)),
        };
        let written = crate::verification::encoded_len(&output, false);
        let _encoding = self.memory.try_charge(written).map_err(busy)?;
        let mut json = Vec::with_capacity(usize::try_from(written).map_err(busy)?);
        serde_json::to_writer(&mut json, &output).map_err(|error| BlockError::Terminal {
            reason: format!("the extraction output does not serialize: {error}"),
        })?;
        // An existing object is an equal concurrent or earlier build of the
        // same bytes and extractor, so not creating is as good as creating.
        runtime
            .block_on(storage.create_object(&path, json))
            .map_err(|_| {
                tracing::warn!(backend = ?storage.backend(), "the citation index write failed");
                BlockError::Retryable {
                    reason: "the citation index cannot be written now".to_owned(),
                }
            })?;
        let found = self.retain(key, output, charge);
        Ok(Ok(self.hit(&self.extracted, "extracted", found)))
    }

    /// Count and trace `found` as `outcome`.
    fn hit(&self, counter: &AtomicU64, outcome: &'static str, found: Arc<Indexed>) -> Arc<Indexed> {
        counter.fetch_add(1, Ordering::Relaxed);
        tracing::Span::current().record("outcome", outcome);
        metrics::counter!(
            crate::app::metrics::CITATION_INDEX_LOOKUPS_TOTAL,
            "outcome" => outcome
        )
        .increment(1);
        found
    }

    /// The retained output of `key`, marked as just used.
    fn remembered(&self, key: &Key) -> Option<Arc<Indexed>> {
        let mut retained = self.retained.lock().unwrap_or_else(PoisonError::into_inner);
        retained.tick += 1;
        let tick = retained.tick;
        let (found, _, used) = retained.entries.get_mut(key)?;
        *used = tick;
        Some(Arc::clone(found))
    }

    /// The build lock of `key`, shared with every concurrent lookup of it.
    fn build_lock(&self, key: &Key) -> Arc<Mutex<()>> {
        let mut builds = self.builds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(live) = builds.get(key).and_then(Weak::upgrade) {
            return live;
        }
        builds.retain(|_, waiting| waiting.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        builds.insert(key.clone(), Arc::downgrade(&lock));
        lock
    }

    /// Bound the GET by admitting its exact encoded size before polling the
    /// body, just as the writer does before encoding. The extracted text
    /// limit does not bound structure such as empty CSV cells.
    ///
    /// # Errors
    /// Memory pressure is busy. A failed or incomplete transfer is retryable.
    async fn read(
        &self,
        storage: &StorageHandle,
        path: &ValidatedPath,
    ) -> Result<Option<(Vec<u8>, ByteCharge)>, BlockError> {
        let failed = || BlockError::Retryable {
            reason: "the citation index cannot be read now".to_owned(),
        };
        let (mut stream, size) = match storage.get_object_stream(path).await {
            Ok(opened) => opened,
            Err(StorageError::ObjectNotFound { .. }) => return Ok(None),
            Err(_) => return Err(failed()),
        };
        let charge = self.memory.try_charge(size).map_err(busy)?;
        let size = usize::try_from(size).map_err(busy)?;
        let mut body = Vec::new();
        body.try_reserve_exact(size).map_err(busy)?;
        while let Some(chunk) = stream.try_next().await.map_err(|_| failed())? {
            if chunk.len() > size - body.len() {
                return Err(failed());
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() != size {
            return Err(failed());
        }
        Ok(Some((body, charge)))
    }

    /// `output` as a shared entry, retained under `key` when its charge fits the
    /// retention budget, evicting the least recently used entries first.
    fn retain(&self, key: Key, output: ExtractOutput, memory: ByteCharge) -> Arc<Indexed> {
        let size = memory.bytes();
        let found = Arc::new(Indexed {
            output,
            _memory: memory,
        });
        if size > self.retain_max_bytes {
            return found;
        }
        let mut retained = self.retained.lock().unwrap_or_else(PoisonError::into_inner);
        // ponytail: linear LRU scan; the budget keeps entries few.
        while retained.bytes + size > self.retain_max_bytes {
            let Some(oldest) = retained
                .entries
                .iter()
                .min_by_key(|(_, (_, _, used))| *used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((_, freed, _)) = retained.entries.remove(&oldest) {
                retained.bytes -= freed;
            }
        }
        retained.tick += 1;
        let tick = retained.tick;
        if let Some((_, replaced, _)) = retained
            .entries
            .insert(key, (Arc::clone(&found), size, tick))
        {
            retained.bytes -= replaced;
        }
        retained.bytes += size;
        found
    }
}

/// Report process pressure independently of document validity.
fn busy(_: impl std::error::Error) -> BlockError {
    BlockError::Busy {
        reason: "process memory cannot hold the citation index now".to_owned(),
    }
}

/// The Citation Index bound to one execution's tenant and storage, as the
/// evidence reader and its workspaces use it.
#[derive(Clone)]
pub struct TenantIndex {
    /// The process index.
    pub(super) index: Arc<CitationIndex>,
    /// The storage holding the tenant's index objects.
    pub(super) storage: Arc<StorageHandle>,
    /// The runtime that drives storage IO from blocking work.
    pub(super) runtime: tokio::runtime::Handle,
    /// The execution tenant, the index namespace.
    pub(super) tenant: DataTenantId,
}

impl TenantIndex {
    /// [`CitationIndex::output`] for this tenant.
    ///
    /// # Errors
    /// Returns [`CitationIndex::output`]'s errors.
    ///
    /// # Panics
    /// Panics when called from inside an async task.
    pub fn output(
        &self,
        bytes: &[u8],
        format: MediaFormat,
        limits: &ExtractLimits,
    ) -> Result<Result<Arc<Indexed>, ExtractError>, BlockError> {
        self.index.output(
            &self.storage,
            &self.runtime,
            self.tenant,
            bytes,
            format,
            limits,
        )
    }
}

#[cfg(test)]
mod tests;
