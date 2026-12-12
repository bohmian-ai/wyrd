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
//! Outputs are charged to the process memory ledger by an upper bound on
//! their decoded size, and retained ones bounded by a retention budget; an output larger than that budget is still returned
//! to its caller, charged while it is used, and served from storage next.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use vala_verify::blocks::BlockError;
use wyrd_extract::{EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::DataTenantId;
use wyrd_spec::MediaFormat;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::verifier::extract::ExtractOutput;
use wyrd_storage::StorageHandle;
use wyrd_storage::error::StorageError;
use wyrd_storage::tenant_path;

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
    /// Process memory charged for `output`, sized by [`resident_bound`].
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
        let _building = build.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = self.remembered(&key) {
            return Ok(Ok(self.hit(&self.memory_hits, "memory_hit", found)));
        }
        let path = tenant_path::citation_index(tenant, &key.1, &key.2).map_err(|_| {
            BlockError::Terminal {
                reason: "the extractor profile is not a valid index path".to_owned(),
            }
        })?;
        let bound = stored_bound(limits);
        match runtime.block_on(storage.get_object_bounded(&path, bound)) {
            Ok(stored) if (stored.len() as u64) <= bound => {
                let size = resident_bound(&stored);
                // The object and its decoded form are both held while decoding.
                let mut charge = self.charge(stored.len() as u64 + size)?;
                if let Ok(output) = serde_json::from_slice::<ExtractOutput>(&stored) {
                    charge.shrink(stored.len() as u64);
                    drop(stored);
                    let found = self.retain(key, output, charge, size);
                    return Ok(Ok(self.hit(&self.storage_hits, "storage_hit", found)));
                }
                tracing::warn!("a citation index object does not decode; extracting again");
            }
            Ok(_) => tracing::warn!("a citation index object exceeds its bound; extracting again"),
            Err(StorageError::ObjectNotFound { .. }) => {}
            Err(_) => {
                tracing::warn!(backend = ?storage.backend(), "the citation index read failed");
                return Err(BlockError::Retryable {
                    reason: "the citation index cannot be read now".to_owned(),
                });
            }
        }
        let output = match Extraction::new(limits).run(bytes, format) {
            Ok(output) => output,
            Err(refused) => return Ok(Err(refused)),
        };
        let json = serde_json::to_vec(&output).map_err(|error| BlockError::Terminal {
            reason: format!("the extraction output does not serialize: {error}"),
        })?;
        let size = resident_bound(&json);
        let written = json.len() as u64;
        // The output and its serialized form are both held until written.
        let mut charge = self.charge(written + size)?;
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
        charge.shrink(written);
        let found = self.retain(key, output, charge, size);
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

    /// A process memory charge of `bytes`.
    ///
    /// # Errors
    /// Returns [`BlockError::Busy`] when process memory cannot hold them.
    fn charge(&self, bytes: u64) -> Result<ByteCharge, BlockError> {
        self.memory.try_charge(bytes).map_err(|_| BlockError::Busy {
            reason: "process memory cannot hold the citation index now".to_owned(),
        })
    }

    /// `output` as a shared entry, retained under `key` when `size` fits the
    /// retention budget, evicting the least recently used entries first.
    fn retain(
        &self,
        key: Key,
        output: ExtractOutput,
        memory: ByteCharge,
        size: u64,
    ) -> Arc<Indexed> {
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

/// A conservative bound on the process memory the decoded form of `json`,
/// one serialized [`ExtractOutput`], holds.
///
/// Every decoded string, its text included, is at most twice its serialized
/// bytes once spare capacity is counted, and every value is counted from each
/// byte that can open, separate, or key one. Each such value is charged a
/// [`serde_json::Value`] header twice over, for the spare capacity of the
/// growing `Vec` holding it, plus a key `String` header and a map node's
/// links, which cover a typed field or an object entry alike. A string
/// holding such a byte only raises the bound.
fn resident_bound(json: &[u8]) -> u64 {
    const PER_VALUE: u64 =
        (2 * size_of::<serde_json::Value>() + size_of::<String>() + 4 * size_of::<usize>()) as u64;
    let values = json
        .iter()
        .filter(|byte| matches!(byte, b',' | b'[' | b'{' | b':'))
        .count() as u64
        + 1;
    (json.len() as u64).saturating_mul(2) + values.saturating_mul(PER_VALUE)
}

/// The largest index object a lookup reads: the extracted text bound with
/// room for JSON structure and escaping.
fn stored_bound(limits: &ExtractLimits) -> u64 {
    (limits.extract_text_max_bytes as u64)
        .saturating_mul(16)
        .saturating_add(1024 * 1024)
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
