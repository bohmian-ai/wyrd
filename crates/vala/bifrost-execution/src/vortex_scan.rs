//! Oracle's hot scan over Bifrost Vortex objects.
//!
//! A hot leaf reads Vortex objects through `vortex-datafusion`'s
//! [`VortexSource`] on a fork of the Bifrost session whose work runs on the
//! polling Tokio runtime, where Oracle polls the query's stream on its CPU lanes as it polls
//! a Parquet scan. The session holds no memory pool: the query's pool is
//! charged by the operators above the scan, as over Parquet. Wyrd adds only the reader factory, which
//! opens each object through the node's store and proves its seal's tenant and
//! decodes its schema after the footer is read and before any data segment
//! is requested.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, OnceLock, RwLock, Weak};
use std::time::Duration;

use arrow::datatypes::{DataType, Field, SchemaRef};
use datafusion::common::{HashMap as DfHashMap, TableReference};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileSource;
use datafusion::datasource::source::DataSourceExec;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::{
    CachedFileMetadataEntry, FileMetadata, FileMetadataCache,
};
use datafusion::execution::cache::{Cache, CacheEntryInfo};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::object_store::ObjectStore;
use datafusion::object_store::local::LocalFileSystem;
use datafusion::physical_plan::ExecutionPlan;
use datafusion_datasource::TableSchema;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt as _};
use object_store::ObjectMeta;
use object_store::path::Path;
use tokio_util::sync::CancellationToken;
use vortex::array::buffer::BufferHandle;
use vortex::array::memory::MemorySessionExt;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::VortexResult;
use vortex::file::{OpenOptionsSessionExt, VortexFile};
use vortex::io::object_store::ObjectStoreReadAt;
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{CoalesceConfig, ReadAtRequest, ReadAtStream, VortexReadAt};
use vortex::layout::layouts::chunked::Chunked as ChunkedLayoutTag;
use vortex::layout::layouts::dict::Dict as DictLayoutTag;
use vortex::layout::layouts::struct_::Struct as StructLayoutTag;
use vortex::layout::layouts::zoned::Zoned as ZonedLayoutTag;
use vortex::layout::segments::{SegmentCache, SegmentFuture, SegmentId, SegmentSource};
use vortex::session::{SessionExt as _, VortexSession};
use vortex_datafusion::reader::VortexReaderFactory;
use vortex_datafusion::{
    CachedVortexMetadata, VortexPhysicalCodec, VortexSource, VortexTableOptions,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::error::BifrostError;

use crate::catalog::PrimingLease;
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::errors::mark_vortex_stale;
use crate::hot_files::HotObjects;
use crate::resources::vortex_runtime::laned_vortex_runtime;
use crate::resources::{DecodeBufferDepot, MetadataReservation, OracleMetadataResources};
use crate::storage::dictionary::cache::{
    CachedFrontCodedFingerprintsEntry, CachedOpenedVortexFile, ChargedByteLengths, FingerprintRuns,
    FrontCodedEncodedSource, FrontCodedSliceCursor, ResidentFrontCodedFingerprints,
    into_arc_u32_with_peak, opened_vortex_file_cache, segment_cache_key_for_meta,
};
#[cfg(test)]
use crate::storage::dictionary::cache::{
    FrontCodedFingerprintsStore, FrontCodedResolveMetricsCollector,
};
use crate::storage::file_cache::{
    CacheAdmissionError, CacheAdmissionOutcome, ChargedEntry, DemandedGranules,
    DictFingerprintTable, DictSliceCoordEntry, DictSliceCoords, DictSliceSegmentKey,
    FieldMetadataKey, FlatDict, FlatDictKey, GranuleStats, ImmutableFileCache, MetadataKind,
    NullableFlatDict, ObjectIdentity, PreparedColumnGranules, PreparedColumnKey,
    PreparedColumnStats, PreparedFileIndex, PreparedIndexKey, RetainedFlatDict, StatScalar,
    UncachedFlatDictReservation, UncachedNullableFlatDictReservation, UnwrappedSegment,
    UnwrappedSegmentKey, path_hash_of, varbin_array_from_retained_flat_dict,
};
use crate::storage::{
    BifrostStorage, DecodedOnPairCache, RangeCache, SegmentExternalOwner, SegmentIdentity,
    StorageOrigin, buffer_segment_identity, buffer_segment_path, buffer_storage_origin,
    origin_in_larger_read,
};
use crate::vortex::{SealRefusal, VortexSeal, bifrost_session, storage_schema};

/// Demand-specific length/emptiness mode for front-coded dictionary decoding
/// without full [`FlatDict`] string expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FrontCodedLengthDemand {
    /// Compact views carry each entry's exact byte length (`octet_length`,
    /// `bit_length`, emptiness `= ''` / `<> ''`, and ASCII `char_length`).
    ByteLengthsAndEmptiness,
    /// Compact views carry each entry's exact UTF-8 character length (`length` /
    /// `char_length`, emptiness `= ''` / `<> ''`, and ASCII `byte_length`).
    CharLengthsAndEmptiness,
}

/// Mutable per-attempt cancellation and governed memory-pool context bound to
/// a [`VortexSource`], [`ImmutableSegmentUnwrapCache`], [`FrontCodedDictCache`],
/// and [`TenantVortexReaderFactory`] prior to physical execution.
#[derive(Debug)]
pub(crate) struct VortexAttemptContext {
    /// Active query attempt cancellation token.
    cancel: RwLock<CancellationToken>,
    /// Active query execution memory pool for namespace-refusal fallback charging.
    memory_pool: RwLock<Option<Arc<dyn MemoryPool>>>,
    /// Stable column IDs (`PARQUET:field_id` or fallback column index) whose
    /// front-coded dictionaries are consumed strictly for byte length,
    /// character length, emptiness (`= ''` / `<> ''`), or nullability checks,
    /// mapped to their required [`FrontCodedLengthDemand`].
    length_only_cols: RwLock<HashMap<u32, FrontCodedLengthDemand>>,
    /// Stable column IDs whose front-coded dictionaries are consumed strictly
    /// for hash/fingerprint identity without expanding full string payloads.
    hash_only_cols: RwLock<std::collections::HashSet<u32>>,
    /// Stable column IDs whose front-coded dictionaries are consumed for
    /// hash/fingerprint identity alongside pushed emptiness/nullability
    /// predicates (`= ''`, `<> ''`, `IS [NOT] NULL`), served as compact
    /// emptiness-preserving `VarBinView`s attached to `16 B/code`
    /// [`CachedFrontCodedFingerprintsEntry`] tables without full payload
    /// expansion.
    hash_only_emptiness_cols: RwLock<std::collections::HashSet<u32>>,
}

impl VortexAttemptContext {
    /// Creates an unbound attempt context with a live token and no pool.
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            cancel: RwLock::new(CancellationToken::new()),
            memory_pool: RwLock::new(None),
            length_only_cols: RwLock::new(HashMap::new()),
            hash_only_cols: RwLock::new(std::collections::HashSet::new()),
            hash_only_emptiness_cols: RwLock::new(std::collections::HashSet::new()),
        })
    }

    /// Binds `cancel` (when `Some`) and `memory_pool` (when `Some`) for an
    /// executing query attempt without clobbering an already-bound token or
    /// pool when a caller has none to supply.
    pub(crate) fn bind(
        &self,
        cancel: Option<CancellationToken>,
        memory_pool: Option<Arc<dyn MemoryPool>>,
    ) {
        if let Some(cancel) = cancel
            && let Ok(mut guard) = self.cancel.write()
        {
            *guard = cancel;
        }
        if let Some(pool) = memory_pool
            && let Ok(mut guard) = self.memory_pool.write()
        {
            *guard = Some(pool);
        }
    }

    /// Replaces the map of column IDs eligible for demand-specific front-coded
    /// length and emptiness decoding without full string expansion.
    fn bind_length_only_cols(&self, cols: impl IntoIterator<Item = (u32, FrontCodedLengthDemand)>) {
        if let Ok(mut guard) = self.length_only_cols.write() {
            guard.clear();
            guard.extend(cols);
        }
    }

    /// Returns the demand-specific length/emptiness mode for `col_id` on this
    /// query attempt, or `None` when full string payloads are required.
    #[must_use]
    fn length_only_demand(&self, col_id: u32) -> Option<FrontCodedLengthDemand> {
        self.length_only_cols
            .read()
            .ok()
            .and_then(|guard| guard.get(&col_id).copied())
    }

    /// Replaces the set of column IDs eligible for front-coded fingerprint-only
    /// dictionary consumption without full string payload expansion.
    pub(crate) fn bind_hash_only_cols(&self, cols: impl IntoIterator<Item = u32>) {
        if let Ok(mut guard) = self.hash_only_cols.write() {
            guard.clear();
            guard.extend(cols);
        }
    }

    /// Returns whether `col_id` is marked for hash/fingerprint-only dictionary
    /// consumption without full string payload expansion.
    #[must_use]
    fn is_hash_only_col(&self, col_id: u32) -> bool {
        self.hash_only_cols
            .read()
            .is_ok_and(|guard| guard.contains(&col_id))
    }

    /// Replaces the set of column IDs eligible for front-coded fingerprint-only
    /// dictionary consumption with emptiness/nullability predicate preservation
    /// (`= ''`, `<> ''`, `IS [NOT] NULL`) without full string payload expansion.
    pub(crate) fn bind_hash_only_emptiness_cols(&self, cols: impl IntoIterator<Item = u32>) {
        if let Ok(mut guard) = self.hash_only_emptiness_cols.write() {
            guard.clear();
            guard.extend(cols);
        }
    }

    /// Returns whether `col_id` is marked for hash/fingerprint-only dictionary
    /// consumption with emptiness/nullability predicate preservation.
    #[must_use]
    fn is_hash_only_emptiness_col(&self, col_id: u32) -> bool {
        self.hash_only_emptiness_cols
            .read()
            .is_ok_and(|guard| guard.contains(&col_id))
    }

    /// Returns a cheap clone of the current attempt cancellation token.
    #[must_use]
    fn cancellation_token(&self) -> CancellationToken {
        self.cancel
            .read()
            .map_or_else(|_| CancellationToken::new(), |g| g.clone())
    }

    /// Returns the bound query execution memory pool, if any.
    #[must_use]
    fn memory_pool(&self) -> Option<Arc<dyn MemoryPool>> {
        self.memory_pool
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone))
    }
}

/// Session variable attaching an [`Arc<VortexAttemptContext>`] to a bound
/// [`VortexSource`]'s [`VortexSession`].
#[derive(Debug, Clone)]
struct VortexAttemptSession(
    /// Shared per-attempt cancellation token and execution memory-pool context.
    Arc<VortexAttemptContext>,
);

impl vortex::session::SessionVar for VortexAttemptSession {
    /// Returns this session variable as a shared `&dyn Any` for `SessionExt::get_opt`.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Returns this session variable as a mutable `&mut dyn Any`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Session variable attaching the warehouse [`ObjectStore`] bound to a
/// [`VortexSource`]'s [`VortexSession`] so footer-inspection callers (such as
/// Phase-2 Top-K payload pre-admission) read from the exact same store as
/// [`TenantVortexReaderFactory`] rather than DataFusion's unprefixed
/// `LocalFileSystem`.
#[derive(Debug, Clone)]
struct VortexStoreSession(Arc<dyn ObjectStore>);

impl vortex::session::SessionVar for VortexStoreSession {
    /// Returns this session variable as a shared `&dyn Any` for `SessionExt::get_opt`.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Returns this session variable as a mutable `&mut dyn Any`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Per-scan session variable carrying merged `wyrd.col_stats_dir.v2` heavy-hitter
/// `top_q16` shares computed from validated cached footers at planning time.
#[derive(Debug, Clone, Default)]
struct ColumnTopQ16Session(Arc<std::sync::OnceLock<std::collections::HashMap<String, u16>>>);

impl vortex::session::SessionVar for ColumnTopQ16Session {
    /// Returns this session variable as a shared `&dyn Any` for `SessionExt::get_opt`.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Returns this session variable as a mutable `&mut dyn Any`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Records merged per-column `top_q16` heavy-hitter shares onto `source`'s
/// [`VortexSession`] from validated persisted footers at planning time.
///
/// `shares` is collected only when `source` is a Vortex source carrying the
/// session variable; the first recording wins.
pub fn set_source_column_top_q16(
    source: &dyn datafusion::datasource::physical_plan::FileSource,
    shares: impl IntoIterator<Item = (String, u16)>,
) {
    use vortex::session::SessionExt as _;
    if let Some(vs) = (source as &dyn std::any::Any).downcast_ref::<VortexSource>()
        && let Some(var) = vs.vortex_session().get_opt::<ColumnTopQ16Session>()
    {
        let _ = var.0.set(shares.into_iter().collect());
    }
}

/// Returns the persisted `wyrd.col_stats_dir.v2` heavy-hitter `top_q16` share for
/// `col_name` from `session`, or `0` when absent.
#[must_use]
pub(crate) fn session_column_top_q16(session: &VortexSession, col_name: &str) -> u32 {
    use vortex::session::SessionExt as _;
    session
        .get_opt::<ColumnTopQ16Session>()
        .and_then(|var| var.0.get().and_then(|map| map.get(col_name)).copied())
        .map_or(0, u32::from)
}

/// Session variable attaching the node's [`DecodedOnPairCache`] onto a
/// [`VortexSource`]'s [`VortexSession`] so fused dictionary operators reuse
/// cached decoded dictionaries (and [`ImmutableFileCache`] [`FlatDict`]s)
/// across queries instead of re-decompressing `OnPair` values per scan.
#[derive(Debug, Clone)]
struct VortexDecodedOnPairCacheSession(Arc<DecodedOnPairCache>);

impl vortex::session::SessionVar for VortexDecodedOnPairCacheSession {
    /// Returns this session variable as a shared `&dyn Any` for `SessionExt::get_opt`.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Returns this session variable as a mutable `&mut dyn Any`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Returns the node's [`DecodedOnPairCache`] attached to `session`, if any.
#[must_use]
pub(crate) fn session_decoded_onpair_cache(
    session: &VortexSession,
) -> Option<Arc<DecodedOnPairCache>> {
    use vortex::session::SessionExt as _;
    session
        .get_opt::<VortexDecodedOnPairCacheSession>()
        .map(|var| Arc::clone(&var.0))
}

/// Attaches `cache` onto `session` for unit tests exercising
/// [`session_decoded_onpair_cache`] without a full warehouse object store.
#[cfg(test)]
#[must_use]
pub(crate) fn with_session_decoded_onpair_cache(
    session: VortexSession,
    cache: Arc<DecodedOnPairCache>,
) -> VortexSession {
    session.with_some(VortexDecodedOnPairCacheSession(cache))
}

/// Session variable attaching the scan's [`FrontCodedDictCache`] onto a
/// [`VortexSource`]'s [`VortexSession`] so [`crate::fused::dictionary`]
/// can resolve hash-only front-coded dictionaries directly into
/// `DictValuesSlice::FrontCodedFingerprints` without dummy `VarBinView`s.
#[derive(Debug, Clone)]
struct VortexFrontCodedCacheSession(Arc<FrontCodedDictCache>);

impl vortex::session::SessionVar for VortexFrontCodedCacheSession {
    /// Returns this session variable as a shared `&dyn Any` for `SessionExt::get_opt`.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Returns this session variable as a mutable `&mut dyn Any`.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Attaches `cache` onto `session` for unit tests exercising
/// [`try_resolve_front_coded_fingerprints`] without a full warehouse object store.
#[cfg(test)]
#[must_use]
pub(crate) fn with_session_front_coded_cache_for_test(
    session: VortexSession,
    cache: Arc<FrontCodedDictCache>,
) -> VortexSession {
    session.with_some(VortexFrontCodedCacheSession(cache))
}

/// RAII guard clearing `hash_only_cols` on [`VortexAttemptContext`] and
/// releasing any governed `hash_only_front_coded_keys` backing on
/// [`FrontCodedDictCache`] when dropped so a fallback to generic execution or
/// reuse of a [`VortexSource`] never retains uncharged metadata or stale
/// fingerprint-only bindings.
pub(crate) struct HashOnlyColsGuard {
    /// Attempt context whose `hash_only_cols` set is cleared on drop.
    attempt: Option<Arc<VortexAttemptContext>>,
    /// Session front-coded cache whose governed key set is released on drop.
    fc_cache: Option<Arc<FrontCodedDictCache>>,
}

impl Drop for HashOnlyColsGuard {
    fn drop(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            attempt.bind_hash_only_cols(std::iter::empty());
            attempt.bind_hash_only_emptiness_cols(std::iter::empty());
        }
        if let Some(fc_cache) = self.fc_cache.take() {
            fc_cache.clear_hash_only_front_coded_keys();
        }
    }
}

/// Binds `cols` as hash/fingerprint-only columns on `source`'s
/// [`VortexAttemptContext`], returning a [`HashOnlyColsGuard`] that clears the
/// binding and releases any governed front-coded key tracking on drop.
#[must_use]
pub(crate) fn scoped_bind_hash_only_cols(
    source: &VortexSource,
    cols: impl IntoIterator<Item = u32>,
) -> HashOnlyColsGuard {
    use vortex::session::SessionExt as _;
    let session = source.vortex_session();
    let attempt = session
        .get_opt::<VortexAttemptSession>()
        .map(|var| Arc::clone(&var.0));
    let fc_cache = session
        .get_opt::<VortexFrontCodedCacheSession>()
        .map(|var| Arc::clone(&var.0));
    if let Some(ref attempt) = attempt {
        attempt.bind_hash_only_cols(cols);
    }
    HashOnlyColsGuard { attempt, fc_cache }
}

/// Binds `cols` as emptiness-and-fingerprint-only columns on `source`'s
/// [`VortexAttemptContext`], returning a [`HashOnlyColsGuard`] that clears the
/// binding and releases any governed front-coded key tracking on drop.
#[must_use]
pub(crate) fn scoped_bind_hash_only_emptiness_cols(
    source: &VortexSource,
    cols: impl IntoIterator<Item = u32>,
) -> HashOnlyColsGuard {
    use vortex::session::SessionExt as _;
    let session = source.vortex_session();
    let attempt = session
        .get_opt::<VortexAttemptSession>()
        .map(|var| Arc::clone(&var.0));
    let fc_cache = session
        .get_opt::<VortexFrontCodedCacheSession>()
        .map(|var| Arc::clone(&var.0));
    if let Some(ref attempt) = attempt {
        attempt.bind_hash_only_emptiness_cols(cols);
    }
    HashOnlyColsGuard { attempt, fc_cache }
}

/// Captures a [`HashOnlyColsGuard`] directly from an active [`VortexSession`]
/// so operators whose `hash_only_cols` / `hash_only_emptiness_cols` were bound
/// via [`bind_plan_attempt_context`] deterministically release any governed
/// `hash_only_front_coded_keys` reservation when ingest completes or aborts.
#[must_use]
pub(crate) fn scoped_hash_only_guard_from_session(session: &VortexSession) -> HashOnlyColsGuard {
    use vortex::session::SessionExt as _;
    let attempt = session
        .get_opt::<VortexAttemptSession>()
        .map(|var| Arc::clone(&var.0));
    let fc_cache = session
        .get_opt::<VortexFrontCodedCacheSession>()
        .map(|var| Arc::clone(&var.0));
    HashOnlyColsGuard { attempt, fc_cache }
}

/// Resolves a raw front-coded dictionary `values` array into a governed
/// 16-byte-per-code [`CachedFrontCodedFingerprintsEntry`] when `exec_ctx`'s
/// session carries a [`FrontCodedDictCache`] and `values` belongs to a
/// proven hash-only column on the active attempt.
///
/// Returns `Ok(None)` when `values` is not a mapped hash-only front-coded
/// dictionary segment.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] on corrupt front-coded stream data.
pub(crate) fn try_resolve_front_coded_fingerprints(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<Arc<CachedFrontCodedFingerprintsEntry>>> {
    use vortex::session::SessionExt as _;
    if let Some(entry) = extract_front_coded_fingerprints(values) {
        return Ok(Some(entry));
    }
    let Some(fc_cache) = exec_ctx
        .session()
        .get_opt::<VortexFrontCodedCacheSession>()
        .map(|var| Arc::clone(&var.0))
    else {
        return Ok(None);
    };
    fc_cache
        .try_decode_hash_only_fingerprints_sync(values, exec_ctx)
        .map_err(|err| {
            let msg = err.to_string();
            if msg.contains("ResourcesExhausted")
                || msg.contains("memory pool exhausted")
                || msg.contains("Failed to allocate additional")
            {
                DataFusionError::ResourcesExhausted(msg)
            } else if msg.contains("cancelled") {
                DataFusionError::Execution(msg)
            } else {
                DataFusionError::External(Box::new(err))
            }
        })
}

/// Process-wide test counter incremented on every call to
/// [`lookup_cached_opened_vortex_file`].
///
/// Scoped to the current test process: isolated per test under `cargo nextest`
/// (which runs each test in its own process). Callers in a shared process
/// should sample `after - before` deltas around synchronous or single-test
/// windows rather than assuming a zero baseline.
#[cfg(test)]
static OPENED_FILE_CACHE_LOOKUP_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns total calls to [`lookup_cached_opened_vortex_file`] in this test
/// process.
#[cfg(test)]
#[must_use]
pub(crate) fn opened_file_cache_lookup_calls() -> usize {
    OPENED_FILE_CACHE_LOOKUP_CALLS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Looks up a previously validated [`CachedOpenedVortexFile`] for `file`
/// scoped to `session`'s owning tenant, store, and [`FileMetadataCache`].
///
/// Performs zero object-store IO and zero heap allocations on warm hits.
#[must_use]
pub(crate) fn lookup_cached_opened_vortex_file(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
) -> Option<Arc<CachedOpenedVortexFile>> {
    use vortex::session::SessionExt as _;

    #[cfg(test)]
    OPENED_FILE_CACHE_LOOKUP_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

    let lifecycle = session.get_opt::<VortexScanLifecycleSession>()?;
    let meta_cache = lifecycle.metadata_cache.as_ref()?.upgrade()?;
    let store = session
        .get_opt::<VortexStoreSession>()
        .map_or_else(|| Arc::clone(fallback_store), |var| Arc::clone(&var.0));
    opened_vortex_file_cache().get_validated(
        &meta_cache,
        &store,
        &file.object_meta,
        lifecycle.tenant,
    )
}

/// Returns `file`'s whole-object row count when it is proven without IO and
/// spans more than one zone granule, so row windows can advance a retained
/// reader in place. The count comes from exact file statistics, else the
/// validated footer of a file this source's tenant already opened.
///
/// Returns `None` while the count is only estimated (the catalog's inexact
/// statistics) or not yet known, so schedulers keep byte-range units rather
/// than bound row windows on a guess, and for a file of at most one granule,
/// which a single window covers whole.
///
/// Performs zero object-store IO.
#[must_use]
pub(crate) fn partitionable_file_rows(
    source: &VortexSource,
    store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
) -> Option<u64> {
    use datafusion::common::stats::Precision;

    let rows = match file.statistics.as_ref().map(|s| s.num_rows) {
        Some(Precision::Exact(rows)) => u64::try_from(rows).ok(),
        _ => lookup_cached_opened_vortex_file(source.vortex_session(), store, file)
            .map(|cached| cached.file().row_count()),
    };
    rows.filter(|&rows| rows > crate::vortex::DEFAULT_ROW_BLOCK_SIZE as u64)
}

/// Opens a [`vortex::file::VortexFile`] using the warehouse [`ObjectStore`]
/// bound onto `session` via [`VortexStoreSession`] when present, falling back
/// to `fallback_store` for plain listing-table [`VortexSource`]s.
///
/// This is the single canonical lightweight opener for fused footer/zoned-stats
/// callers in `oracle/`, ensuring tenant-scoped warehouse paths always resolve
/// against the same prefixed store as [`TenantVortexReaderFactory`] rather than
/// DataFusion's unprefixed `LocalFileSystem`.
///
/// Fused operators answer from what this returns (footer row counts and
/// statistics, zone maps, payload rows) without passing the scan opener's
/// seal check, so the tenant proof lives here: when `session` belongs to a
/// tenant's scan source, a file that source's tenant has not already proved
/// in [`OpenedVortexFileCache`] is opened with its metadata segments and its
/// seal must name that tenant. A proved file keeps the lightweight open
/// without user metadata segments outside the tail read.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if opening or decoding the Vortex
/// file fails, [`BifrostError::QueryTenantInvariant`] in its catalog envelope
/// when the file's seal does not prove the session's tenant, or the
/// [`SealRefusal`] when that seal is malformed.
pub(crate) async fn open_session_vortex_file(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
) -> DataFusionResult<vortex::file::VortexFile> {
    use vortex::session::SessionExt as _;
    let store = session
        .get_opt::<VortexStoreSession>()
        .map_or_else(|| Arc::clone(fallback_store), |var| Arc::clone(&var.0));
    let lifecycle = session.get_opt::<VortexScanLifecycleSession>();
    let cached = lifecycle.as_ref().and_then(|lifecycle| {
        let meta_cache = lifecycle.metadata_cache.as_ref()?.upgrade()?;
        opened_vortex_file_cache().get_validated(
            &meta_cache,
            &store,
            &file.object_meta,
            lifecycle.tenant,
        )
    });
    let mut options =
        bound_optional_reads(session.open_options()).with_file_size(file.object_meta.size);

    if let Some(lifecycle) = lifecycle {
        let reads = Arc::new(StaleMarkingReads::for_store(
            Arc::clone(&store),
            &file.object_meta.location,
            session.handle(),
            lifecycle.ranges.clone(),
            lifecycle.cache_writes,
            #[cfg(any(test, feature = "test-support"))]
            Some(Arc::clone(&lifecycle.counters)),
        ));
        if lifecycle.ranges.is_some() || lifecycle.immutable_file_cache.is_some() {
            let (object, path) = segment_cache_key_for_meta(&file.object_meta);
            options = options.with_segment_cache(Arc::new(CachedSegments {
                cache: lifecycle.ranges.clone(),
                immutable_file_cache: lifecycle.immutable_file_cache.clone(),
                tenant: Some(lifecycle.tenant),
                object,
                path,
                cache_writes: lifecycle.cache_writes,
            }));
        }
        if let Some(cached) = cached {
            options = options.with_footer(cached.file().footer().clone());
            if let Some(meta) = cached.file().loaded_metadata() {
                options = options.with_metadata(meta.clone());
            }
            return options
                .open_read(reads)
                .await
                .map_err(|e| DataFusionError::External(Box::new(e)));
        }
        let opened = options
            .include_metadata()
            .open_read(reads)
            .await
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        read_cached_vortex_schema(&opened, lifecycle.tenant, &file.object_meta.location)?;
        return Ok(opened);
    }

    options
        .open_object_store(&store, file.object_meta.location.clone())
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Opens a [`vortex::file::VortexFile`] with user-defined metadata segments
/// eagerly loaded via `.include_metadata()`, strictly for callers that consume
/// file metadata or seal segments directly.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if opening or decoding the Vortex
/// file or its metadata segments fails.
#[cfg(test)]
pub(crate) async fn open_session_vortex_file_with_metadata(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
) -> DataFusionResult<vortex::file::VortexFile> {
    use vortex::session::SessionExt as _;
    let store = session
        .get_opt::<VortexStoreSession>()
        .map_or_else(|| Arc::clone(fallback_store), |var| Arc::clone(&var.0));
    session
        .open_options()
        .include_metadata()
        .with_file_size(file.object_meta.size)
        .open_object_store(&store, file.object_meta.location.clone())
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Opens a Vortex file's [`Footer`](vortex::file::Footer) via lightweight
/// [`open_session_vortex_file`] without fetching out-of-tail metadata segments.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if opening or decoding the Vortex
/// footer fails.
#[cfg(test)]
pub(crate) async fn open_session_footer(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
) -> DataFusionResult<vortex::file::Footer> {
    let opened = open_session_vortex_file(session, fallback_store, file).await?;
    Ok(opened.footer().clone())
}

/// Binds an executing query attempt's `cancel` token (when `Some`) and
/// `memory_pool` (when `Some`) directly onto `source`'s [`VortexAttemptSession`].
pub(super) fn bind_source_attempt_context(
    source: &VortexSource,
    cancel: Option<CancellationToken>,
    memory_pool: Option<Arc<dyn MemoryPool>>,
) {
    use vortex::session::SessionExt as _;

    if let Some(session_var) = source.vortex_session().get_opt::<VortexAttemptSession>() {
        session_var.0.bind(cancel, memory_pool);
    }
}

/// Returns the attempt [`CancellationToken`] currently bound on `source`'s
/// [`VortexAttemptSession`], when present.
pub(super) fn source_attempt_cancel(source: &VortexSource) -> Option<CancellationToken> {
    use vortex::session::SessionExt as _;

    source
        .vortex_session()
        .get_opt::<VortexAttemptSession>()
        .map(|session_var| session_var.0.cancellation_token())
}

/// Walks `plan` top-down and binds `cancel` (when `Some`) and `memory_pool`
/// (when `Some`) onto every embedded [`VortexSource`] leaf (`DataSourceExec`,
/// `VortexAggregateExec`, and `VortexTopKScanExec`).
pub fn bind_plan_attempt_context(
    plan: &dyn ExecutionPlan,
    cancel: Option<CancellationToken>,
    memory_pool: Option<Arc<dyn MemoryPool>>,
) {
    if let Some(data_source) = (plan as &dyn std::any::Any).downcast_ref::<DataSourceExec>()
        && let Some(file_scan) = (data_source.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
        )
        && let Some(vortex_src) =
            (file_scan.file_source().as_ref() as &dyn std::any::Any).downcast_ref::<VortexSource>()
    {
        bind_source_attempt_context(vortex_src, cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::FusedScalarAggregateExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::FusedDictGroupExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::FusedDistinctRidersExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::FusedTwoPassTopKExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::FusedUnorderedLimitExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(topk) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::fused::VortexTopKScanExec>()
    {
        bind_source_attempt_context(
            topk.phase1_vortex_source(),
            cancel.clone(),
            memory_pool.clone(),
        );
        bind_source_attempt_context(
            topk.phase2_vortex_source(),
            cancel.clone(),
            memory_pool.clone(),
        );
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<crate::aggregate_exec::VortexAggregateExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
        let len_only_cols = crate::vortex_scan::dict_eval::length_and_emptiness_only_col_ids(agg);
        let (hash_only_cols, hash_only_emptiness_cols) =
            crate::aggregate_exec::scan_requirements::hash_only_col_ids_for_vortex_agg(agg);
        let session = agg.vortex_source().vortex_session();
        {
            use vortex::session::SessionExt as _;
            if let Some(session_var) = session.get_opt::<VortexAttemptSession>() {
                session_var.0.bind_length_only_cols(len_only_cols);
                session_var.0.bind_hash_only_cols(hash_only_cols);
                session_var
                    .0
                    .bind_hash_only_emptiness_cols(hash_only_emptiness_cols);
            }
            if let Some(fc_var) = session.get_opt::<VortexFrontCodedCacheSession>() {
                fc_var.0.clear_hash_only_front_coded_keys();
            }
        }
    }
    for child in plan.children() {
        bind_plan_attempt_context(child.as_ref(), cancel.clone(), memory_pool.clone());
    }
}

pub(crate) mod column_dict;
pub(crate) mod derived_dict;
pub mod dict_eval;
pub mod morsel;
pub(crate) mod prepared_lanes;
pub(crate) mod vector;
pub(crate) mod worker_cursor;
pub(crate) mod worker_session;

pub(crate) use worker_cursor::WorkerScanCursor;

include!("vortex_scan/segments.rs");
include!("vortex_scan/front_coded.rs");
include!("vortex_scan/fingerprints.rs");
include!("vortex_scan/lengths.rs");
include!("vortex_scan/dictionary_cache.rs");
include!("vortex_scan/opened_files.rs");
include!("vortex_scan/prepared_index.rs");
include!("vortex_scan/field_metadata.rs");

/// Process-wide Oracle [`VortexSession`] bound to [`laned_vortex_runtime`]
/// with [`vortex::scan::plan::partition::PartitionSession`] already registered
/// on the parent Bifrost session.
///
/// Cloning this session is an O(1) `Arc` bump with zero `ArcSwap` writes;
/// per-query tenant isolation lives on [`TenantVortexReaderFactory`] and
/// [`OpenedFileMetadataCache`], never on the session.
static ORACLE_VORTEX_SESSION: LazyLock<VortexSession> = LazyLock::new(|| {
    let session = bifrost_session(laned_vortex_runtime());
    register_dict_length_kernels(&session);
    session
});

/// Process-wide Oracle [`vortex_datafusion::convert::ExpressionConverter`]
/// bound to [`ORACLE_VORTEX_SESSION`], avoiding per-scan converter and UDF-map
/// allocations.
static ORACLE_EXPRESSION_CONVERTER: LazyLock<
    Arc<dyn vortex_datafusion::convert::ExpressionConverter>,
> = LazyLock::new(|| crate::vortex::variant::get::expression_converter(&ORACLE_VORTEX_SESSION));

/// Returns a cheap clone of the shared process-wide Oracle [`VortexSession`].
///
/// Every Oracle scan, distributed stage codec, and footer open shares this
/// session rather than forking per query. No mutable per-query or per-tenant
/// state is stored on the session.
#[must_use]
pub fn oracle_vortex_session() -> VortexSession {
    ORACLE_VORTEX_SESSION.clone()
}

/// Returns a cheap clone of the shared process-wide Oracle
/// [`vortex_datafusion::convert::ExpressionConverter`].
#[must_use]
pub fn oracle_expression_converter() -> Arc<dyn vortex_datafusion::convert::ExpressionConverter> {
    Arc::clone(&ORACLE_EXPRESSION_CONVERTER)
}

/// The file source of a hot leaf over Vortex objects in `objects`, read as
/// `tenant` against table `schema`.
///
/// Plan it with [`crate::hot_files::hot_file_scan`]. Warehouse objects are
/// immutable, so their footers are cached in the node's footer cache and
/// their segments in the node's byte cache; staged runs can be rewritten
/// and are opened uncached from local disk.
#[cfg(any(test, feature = "test-support"))]
pub fn vortex_source(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
) -> Arc<dyn FileSource> {
    vortex_source_with_options(objects, tenant, schema, true, None)
}

/// Target row count per aligned Vortex execution batch across initial sources,
/// follower binding, and cached-plan rebinding.
///
/// Matches Vortex V2's `MAX_ROWS_PER_CHUNK` (`8 * 8,192 = 65,536`) so eligible
/// aggregate and bulk scans avoid 8× `RecordBatch` slicing overhead while
/// `PreparedVortexIndex` preserves `8,192`-row pruning granules and selective
/// Top-K / `LIMIT` paths keep their own scheduling and early-stop bounds.
pub(super) const VORTEX_EXECUTION_BATCH_ROWS: usize = 65_536;

/// Like `vortex_source`, with explicit control over whether warehouse
/// segment cache misses are admitted into the node's [`RangeCache`] and
/// per-file `VortexTableOptions::scan_concurrency`.
///
/// Bulk scans whose estimated read size exceeds the cache ceiling pass
/// `cache_writes = false` so they still read hot cached segments without
/// evicting them. Sorted / multi-file scans pass `scan_concurrency = Some(1)`
/// so DataFusion partitions parallelize across files without per-file task
/// over-subscription; single-large-file scans pass a bounded `Some(2..=4)`.
pub fn vortex_source_with_options(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
    cache_writes: bool,
    scan_concurrency: Option<usize>,
) -> Arc<dyn FileSource> {
    let session = oracle_vortex_session();
    let mut options = VortexTableOptions::default();
    options.scan_v2 = true;
    let mut source = VortexSource::new(TableSchema::from(Arc::clone(schema)), session.clone())
        .with_options(options)
        .with_projection_pushdown(true);
    if let Some(concurrency) = scan_concurrency {
        source = source.with_scan_concurrency(concurrency);
    }
    tenant_reads(source, objects, tenant, cache_writes).with_batch_size(VORTEX_EXECUTION_BATCH_ROWS)
}

/// The codec that carries a Vortex file scan in a distributed stage plan.
///
/// The leader's planning session and every follower's stage session install
/// it once, as their only user codec, so both encode it at the same position;
/// decoded scans read with the Bifrost session and are bound to the
/// follower's tenant reads by [`bind_warehouse_source`].
pub fn vortex_stage_codec() -> VortexPhysicalCodec {
    VortexPhysicalCodec::new(oracle_vortex_session())
}

/// `source`, a Vortex scan a distributed stage decoded, bound to `tenant`'s
/// reads of this node's warehouse `storage`.
///
/// The wire carries the scan, never its process-local reads, as it carries a
/// Parquet scan without its reader factory; this installs the same reads
/// [`vortex_source_with_options`] composes. The decoded files, byte ranges, predicates,
/// projection and options are kept.
pub fn bind_warehouse_source(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> Arc<dyn FileSource> {
    bind_warehouse_source_with_options(source, storage, tenant, true)
}

/// Like [`bind_warehouse_source`], with explicit control over whether warehouse
/// segment cache misses are admitted into the node's [`RangeCache`].
pub(super) fn bind_warehouse_source_with_options(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    tenant_reads(
        source.clone(),
        &HotObjects::Warehouse(Arc::clone(storage)),
        tenant,
        cache_writes,
    )
    .with_batch_size(VORTEX_EXECUTION_BATCH_ROWS)
}

/// Clones `source` with fresh DataFusion/Vortex metric registries and scan
/// caches and binds tenant-proving warehouse reads in-memory, avoiding a
/// `datafusion_proto` round-trip on physical-plan cache hits.
pub fn bind_warehouse_vortex_source_fresh(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<VortexSource> {
    let bound = tenant_reads(
        source.clone_with_fresh_metrics(),
        &HotObjects::Warehouse(Arc::clone(storage)),
        tenant,
        cache_writes,
    )
    .with_batch_size(VORTEX_EXECUTION_BATCH_ROWS);
    bound.downcast_ref::<VortexSource>().map_or_else(
        || Arc::new(source.clone_with_fresh_metrics()),
        |vx| Arc::new(vx.clone()),
    )
}

/// Internal Vortex metrics-registry marker recording the `RangeCache`
/// write-admission decision bound to a [`VortexSource`].
const RANGE_CACHE_WRITES_METRIC: &str = "wyrd.range_cache.writes";

/// Returns the `RangeCache` write-admission decision recorded when `source`
/// was bound via [`vortex_source_with_options`] or
/// [`bind_warehouse_source_with_options`], if present.
#[must_use]
pub fn source_cache_writes(source: &VortexSource) -> Option<bool> {
    source
        .metrics_registry()
        .snapshot()
        .into_iter()
        .find_map(|metric| {
            if metric.name() == RANGE_CACHE_WRITES_METRIC {
                match metric.value() {
                    vortex::metrics::MetricValue::Counter(counter) => Some(counter.value() != 0),
                    _ => None,
                }
            } else {
                None
            }
        })
}

/// Session variable recording the shared [`DecodeBufferDepot`] attached to a
/// forked scan [`VortexSession`].
#[derive(Clone, Debug)]
struct VortexDecodeDepotSession {
    /// Shared decode buffer depot backing this scan session.
    depot: DecodeBufferDepot,
}

impl vortex::session::SessionVar for VortexDecodeDepotSession {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Attaches the node's shared, budget-derived [`DecodeBufferDepot`] directly
/// to a forked scan [`VortexSession`] so decode buffers are reused across
/// queries with zero global mutex on warm allocations or deallocations.
#[must_use]
pub(super) fn attach_decode_buffer_depot(
    session: VortexSession,
    depot: DecodeBufferDepot,
) -> VortexSession {
    depot.activate();
    let alloc_ref = depot.as_allocator_ref();
    let session_var = VortexDecodeDepotSession { depot };
    debug_assert!(session_var.depot.max_retained_bytes() > 0);
    session.with_allocator(alloc_ref).with_some(session_var)
}

/// Returns the [`ScanLifecycleCounters`] bound to `source` via
/// [`tenant_reads`], if present.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn scan_lifecycle_counters(source: &VortexSource) -> Option<Arc<ScanLifecycleCounters>> {
    source
        .vortex_session()
        .get_opt::<VortexScanLifecycleSession>()
        .map(|session| Arc::clone(&session.counters))
}

/// Attaches immutable-file segment unwrap and front-coded dictionary caches to
/// `session` for scans reading warehouse objects.
fn attach_immutable_file_caches(
    session: VortexSession,
    file_cache: Arc<ImmutableFileCache>,
    range_cache: Option<Arc<RangeCache>>,
    attempt: Arc<VortexAttemptContext>,
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    metadata_resources: Option<OracleMetadataResources>,
) -> VortexSession {
    let fc_cache = Arc::new(
        FrontCodedDictCache::new(Arc::clone(&file_cache), Arc::clone(&attempt), dict_slices)
            .with_metadata_resources(metadata_resources),
    );
    session
        .with_some(vortex::layout::layouts::flat::SegmentUnwrapSession::new(
            Arc::new(ImmutableSegmentUnwrapCache {
                immutable_file_cache: file_cache,
                range_cache,
                attempt,
            }),
        ))
        .with_some(VortexFrontCodedCacheSession(Arc::clone(&fc_cache)))
        .with_some(vortex::layout::layouts::dict::FrontCodedDictSession::new(
            fc_cache,
        ))
}

/// Cache handles attached to [`VortexScanLifecycleSession`] for tenant scans.
struct TenantSessionCaches {
    /// Weak handle to the node's footer cache scoping [`OpenedVortexFileCache`].
    metadata_cache: Option<Weak<FileMetadataCache>>,
    /// Node byte-range/segment cache for warehouse reads.
    ranges: Option<Arc<RangeCache>>,
    /// Unified tenant-isolated Layer-1 unwrapped segment cache.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Whether cold segment misses should admit raw bytes into `ranges`.
    cache_writes: bool,
}

/// Builds the forked scan [`VortexSession`] for `tenant` over `store`,
/// attaching the attempt context, lifecycle counters, caches, and decode depot.
fn build_tenant_vortex_session(
    store: Arc<dyn ObjectStore>,
    tenant: DataTenantId,
    attempt: Arc<VortexAttemptContext>,
    #[cfg(any(test, feature = "test-support"))] counters: Arc<ScanLifecycleCounters>,
    caches: TenantSessionCaches,
    decode_depot: Option<DecodeBufferDepot>,
) -> VortexSession {
    let mut session = oracle_vortex_session()
        .fork()
        .with_some(VortexAttemptSession(attempt))
        .with_some(VortexStoreSession(store))
        .with_some(VortexScanLifecycleSession {
            tenant,
            #[cfg(any(test, feature = "test-support"))]
            counters,
            metadata_cache: caches.metadata_cache,
            ranges: caches.ranges,
            immutable_file_cache: caches.immutable_file_cache,
            cache_writes: caches.cache_writes,
        })
        .with_some(crate::fused::top_k_scan::Phase2AdaptiveLaneSession::new())
        .with_some(ColumnTopQ16Session::default());
    if let Some(depot) = decode_depot
        && depot.max_retained_bytes() > 0
    {
        session = attach_decode_buffer_depot(session, depot);
    }
    session
}

/// Installs on `source` the reads of `objects` as `tenant`: the tenant-proving
/// reader factory over the objects' store and byte cache, the footer cache for
/// warehouse objects, the shared pool-governed decode buffer depot, and the
/// shared Variant-aware expression converter.
fn tenant_reads(
    source: VortexSource,
    objects: &HotObjects,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    vortex::metrics::MetricBuilder::new(source.metrics_registry().as_ref())
        .counter(RANGE_CACHE_WRITES_METRIC)
        .add(u64::from(cache_writes));
    let (
        store,
        cache,
        ranges,
        immutable_file_cache,
        decoded_onpair_cache,
        metadata_resources,
        decode_depot,
    ) = match objects {
        HotObjects::Warehouse(storage) => {
            let metadata_resources = storage.storage().metadata_resources().cloned();
            let decode_depot = metadata_resources
                .as_ref()
                .map(OracleMetadataResources::decode_depot);
            (
                Arc::clone(storage.storage().objects()),
                storage.storage().metadata_cache().cloned(),
                storage.storage().data_cache().cloned(),
                storage.storage().immutable_file_cache().cloned(),
                storage.storage().decoded_onpair_cache().cloned(),
                metadata_resources,
                decode_depot,
            )
        }
        HotObjects::Staged { decode_depot, .. } => (
            Arc::new(LocalFileSystem::new()) as Arc<dyn ObjectStore>,
            None,
            None,
            None,
            None,
            None,
            decode_depot.clone(),
        ),
    };
    let attempt = VortexAttemptContext::new();
    #[cfg(any(test, feature = "test-support"))]
    let counters = ScanLifecycleCounters::new();
    let dict_slices = Arc::new(RwLock::new(HashMap::new()));
    let store_for_meta = Arc::downgrade(&store);
    let mut session = build_tenant_vortex_session(
        Arc::clone(&store),
        tenant,
        Arc::clone(&attempt),
        #[cfg(any(test, feature = "test-support"))]
        Arc::clone(&counters),
        TenantSessionCaches {
            metadata_cache: cache.as_ref().map(Arc::downgrade),
            ranges: ranges.clone(),
            immutable_file_cache: immutable_file_cache.clone(),
            cache_writes,
        },
        decode_depot,
    );
    if let Some(onpair_cache) = decoded_onpair_cache.clone() {
        session = session.with_some(VortexDecodedOnPairCacheSession(onpair_cache));
    }
    let ranges_for_unwrap = ranges.clone();
    let factory = TenantVortexReaderFactory {
        store,
        metadata_cache: cache.clone(),
        ranges,
        immutable_file_cache: immutable_file_cache.clone(),
        decoded_onpair_cache,
        dict_slices: Arc::clone(&dict_slices),
        attempt: Arc::clone(&attempt),
        metadata_resources: metadata_resources.clone(),
        #[cfg(any(test, feature = "test-support"))]
        counters,
        cache_writes,
        tenant,
    };
    if let Some(file_cache) = immutable_file_cache {
        session = attach_immutable_file_caches(
            session,
            file_cache,
            ranges_for_unwrap,
            attempt,
            dict_slices,
            metadata_resources,
        );
    }
    let source = source
        .with_session(session)
        .with_expression_converter(oracle_expression_converter())
        .with_vortex_reader_factory(Arc::new(factory));
    Arc::new(match cache {
        Some(cache) => source.with_file_metadata_cache(Arc::new(OpenedFileMetadataCache {
            inner: cache,
            store: Some(store_for_meta),
            tenant,
        })),
        None => source,
    })
}

/// Returns whether `path` is already in canonical `object_store::path::Path`
/// form so `Path::from(path).as_ref() == path` without allocating a `Path`.
#[must_use]
fn is_canonical_object_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

/// Synchronously looks up a validated warehouse [`CachedOpenedVortexFile`] in
/// the process-level [`OpenedVortexFileCache`] without allocating a
/// `PartitionedFile`, `Path`, or async future on canonical warehouse paths.
///
/// Used by Oracle's table provider footer cache as a zero-overhead fast path
/// when every file in the scan is already warm in cache.
#[must_use]
pub fn try_get_cached_vortex_file(
    cache: &Arc<FileMetadataCache>,
    path: &str,
    tenant: DataTenantId,
    size: u64,
) -> Option<Arc<CachedOpenedVortexFile>> {
    if is_canonical_object_path(path) {
        opened_vortex_file_cache().get_by_str(cache, path, tenant, size)
    } else {
        let location = Path::from(path);
        opened_vortex_file_cache().get(cache, &location, tenant, size)
    }
}

/// Opens and validates one warehouse Vortex object for `tenant`, reusing the
/// process-level bounded [`OpenedVortexFileCache`] across queries.
///
/// Reads and validates `vortex_file`'s tenant seal for `tenant` at `location`,
/// for a file opened with its metadata segments.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTenantInvariant`] in its catalog envelope when
/// the file does not prove `tenant`, or [`SealRefusal`] when the seal is
/// invalid.
fn read_cached_vortex_schema(
    vortex_file: &VortexFile,
    tenant: DataTenantId,
    location: &Path,
) -> DataFusionResult<arrow::datatypes::Schema> {
    VortexSeal::read_schema(vortex_file, tenant).map_err(|refusal| match refusal {
        SealRefusal::Tenant(detail) => {
            tracing::error!(
                detail = %detail,
                path = %location,
                "opened Vortex object does not prove the authenticated tenant"
            );
            crate::errors::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
        }
        refusal @ SealRefusal::Invalid(_) => DataFusionError::External(Box::new(refusal)),
    })
}

/// Borrowed segment-cache handles attached to cache-only sizing handles
/// opened via [`open_cached_vortex_file`].
#[derive(Clone, Copy, Default)]
pub struct VortexSegmentCaches<'a> {
    /// Node byte-range/segment cache checked on cache-only sizing probes.
    pub ranges: Option<&'a Arc<RangeCache>>,
    /// Unified tenant-isolated Layer-1 cache checked ahead of `ranges` so
    /// post-Zstd-unwrap segments remain visible after raw Zstd eviction.
    pub immutable_file_cache: Option<&'a Arc<ImmutableFileCache>>,
}

/// One warehouse file opened on its footer whose seal proved its tenant, and
/// which no cache retains yet.
struct ValidatedVortexFile {
    /// Object the file was opened from.
    meta: ObjectMeta,
    /// Identity its segments and facts are cached under.
    object: ObjectIdentity,
    /// Authenticated tenant the seal proved.
    tenant: DataTenantId,
    /// The file as read.
    file: VortexFile,
    /// Whether its footer came from the node's footer cache.
    footer_is_cached: bool,
    /// The file rebound to segments already in the node's caches, so sizing on
    /// it never reads the store; with no cache it answers from the footer alone.
    sizing_file: VortexFile,
    /// Schema the seal carries.
    schema: arrow::datatypes::Schema,
    /// That schema as storage types.
    storage_schema: SchemaRef,
    /// See [`CachedOpenedVortexFile::sizing_summary`].
    sizing_summary: crate::vortex::evidence::VortexFileSizingSummary,
    /// See [`CachedOpenedVortexFile::dict_slice_coords`].
    dict_slice_coords: Arc<[DictSliceCoordEntry]>,
    /// What [`Self::into_entry`]'s result retains, known before it is built.
    charged_bytes: usize,
}

impl ValidatedVortexFile {
    /// Opens `meta` through [`open_footer`], reading raw bytes through
    /// `raw_reads`, and validates its seal for `tenant`.
    ///
    /// # Errors
    ///
    /// Same conditions as [`open_cached_vortex_file`].
    async fn read(
        store: &Arc<dyn ObjectStore>,
        cache: &Arc<FileMetadataCache>,
        segment_caches: VortexSegmentCaches<'_>,
        raw_reads: Option<&Arc<RangeCache>>,
        tenant: DataTenantId,
        meta: ObjectMeta,
    ) -> DataFusionResult<Self> {
        let path = meta.location.to_string();
        let (file, footer_is_cached) =
            open_footer(store, cache, raw_reads, path, meta.size).await?;
        let schema = read_cached_vortex_schema(&file, tenant, &meta.location)?;
        let storage_schema = storage_schema(&schema);
        let (object, segment_path) = segment_cache_key_for_meta(&meta);
        let segments: Arc<dyn SegmentSource> =
            if segment_caches.ranges.is_some() || segment_caches.immutable_file_cache.is_some() {
                Arc::new(CacheOnlySegments {
                    cache: segment_caches.ranges.cloned(),
                    immutable_file_cache: segment_caches.immutable_file_cache.cloned(),
                    tenant: Some(tenant),
                    object,
                    path: segment_path,
                })
            } else {
                Arc::new(MetadataOnlySegments)
            };
        let sizing_file = file.clone().with_segment_source(segments);
        let sizing_summary =
            crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());
        let dict_slice_coords: Arc<[DictSliceCoordEntry]> =
            collect_dict_slice_coords(file.footer().layout(), Some(&schema), object).into();
        let charged_bytes = estimate_opened_file_bytes(
            estimate_vortex_metadata_bytes(&file),
            &storage_schema,
            &sizing_summary,
            &dict_slice_coords,
        );
        Ok(Self {
            meta,
            object,
            tenant,
            file,
            footer_is_cached,
            sizing_file,
            schema,
            storage_schema,
            sizing_summary,
            dict_slice_coords,
            charged_bytes,
        })
    }

    /// The key this file's facts are cached under.
    const fn facts_key(&self) -> PreparedIndexKey {
        PreparedIndexKey {
            tenant_id: self.tenant,
            object: self.object,
        }
    }

    /// Builds the entry [`OpenedVortexFileCache`] retains for `store` and
    /// `cache`, owning `facts` and `reservation`.
    fn into_entry(
        self,
        store: &Arc<dyn ObjectStore>,
        cache: &Arc<FileMetadataCache>,
        facts: Option<Arc<ChargedEntry<PreparedFileIndex>>>,
        reservation: Option<MetadataReservation>,
    ) -> Arc<CachedOpenedVortexFile> {
        let reservation = reservation.map(Arc::new);
        let prepared_index = Arc::new(facts.map_or_else(OnceLock::new, OnceLock::from));
        let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
            cached_metadata: Arc::new(CachedVortexMetadata::new(&self.file)),
            prepared_index: Arc::clone(&prepared_index),
            _reservation: reservation.clone(),
        });
        Arc::new(CachedOpenedVortexFile {
            file: Arc::new(self.sizing_file),
            file_metadata,
            storage_schema: self.storage_schema,
            sizing_summary: self.sizing_summary,
            dict_slice_coords: self.dict_slice_coords,
            object_meta: self.meta,
            store: Some(Arc::downgrade(store)),
            owner: Arc::downgrade(cache),
            charged_bytes: self.charged_bytes,
            prepared_index,
            reservation,
        })
    }
}

/// On a cache hit for `(path, tenant)`, returns the already-validated
/// `Arc<CachedOpenedVortexFile>` (including its pre-built cache-only sizing
/// `LayoutReader`) without touching `FileMetadataCache`, re-opening the file,
/// or re-verifying the seal. On a miss, opens through [`open_footer`],
/// validates the tenant seal via [`VortexSeal::read_schema`], builds the
/// cache-only sizing `LayoutReader` (backed strictly by `ImmutableFileCache`
/// and [`RangeCache::peek_segment_arc`] so sizing never triggers remote IO),
/// charges [`OracleMetadataResources`], publishes the footer-level facts, and
/// caches the footer and the validated entry. Nothing is cached for an object
/// whose seal is refused.
///
/// # Errors
///
/// Returns the Vortex open error (marked stale when missing),
/// [`BifrostError::QueryTenantInvariant`] when the seal does not prove
/// `tenant`, or [`SealRefusal`] when the seal is invalid.
pub async fn open_cached_vortex_file(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    segment_caches: VortexSegmentCaches<'_>,
    metadata_resources: Option<&OracleMetadataResources>,
    tenant: DataTenantId,
    path: String,
    size: u64,
) -> DataFusionResult<Arc<CachedOpenedVortexFile>> {
    let meta = PartitionedFile::new(path, size).object_meta;
    if let Some(hit) = opened_vortex_file_cache().get(cache, &meta.location, tenant, size) {
        return Ok(hit);
    }
    metrics::counter!("bifrost_vortex_file_cache_misses_total").increment(1);
    let ranges = segment_caches.ranges;
    let opened =
        ValidatedVortexFile::read(store, cache, segment_caches, ranges, tenant, meta).await?;
    let (reservation, should_cache) = match metadata_resources {
        Some(resources) => {
            if let Ok(res) = resources.try_reserve_metadata(opened.charged_bytes) {
                (Some(res), true)
            } else {
                metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                (None, false)
            }
        }
        None => (None, true),
    };
    // Planning reads the facts of the first request too, so a plan built cold
    // carries the same evidence as one built warm.
    let facts = match segment_caches.immutable_file_cache {
        Some(file_cache) => {
            let footer = opened.file.footer();
            let schema = Some(&opened.schema);
            publish_file_facts(file_cache, opened.facts_key(), footer, schema, None).await?
        }
        None => None,
    };
    if !opened.footer_is_cached {
        // A value of its own: the footer cache keeps its charge while anyone
        // holds the one it was given, and the opened file outlives that
        // cache's entry.
        let footer = Arc::new(CachedVortexMetadata::new(&opened.file));
        let footer = CachedFileMetadataEntry::new(opened.meta.clone(), footer);
        cache.put(&opened.meta.location, footer);
    }
    let location = opened.meta.location.clone();
    let entry = opened.into_entry(store, cache, facts, reservation);
    if should_cache {
        opened_vortex_file_cache().insert(&location, tenant, Arc::clone(&entry));
    }
    Ok(entry)
}

/// Opens and validates one warehouse object as [`open_cached_vortex_file`]
/// does, retaining it for a later query only while boot priming's `lease`
/// admits it, and reports whether the node now retains it.
///
/// Root memory is reserved, and another builder of the same facts waited for,
/// before the lease is entered; dropping the future abandons either. The
/// file's facts and cached metadata are built only once their memory is
/// reserved, and the lease is charged only for what this call inserts, so a
/// file another reader retained first costs it nothing. Neither the raw footer
/// bytes nor a second copy in the node's footer cache is kept: scans find the
/// footer in the retained entry.
///
/// # Errors
///
/// Same conditions as [`open_cached_vortex_file`].
pub async fn prime_vortex_file(
    storage: &BifrostStorage,
    lease: &PrimingLease,
    path: &str,
    size: u64,
) -> DataFusionResult<bool> {
    let Some(cache) = storage.metadata_cache() else {
        return Ok(false);
    };
    let tenant = lease.binding().tenant;
    if try_get_cached_vortex_file(cache, path, tenant, size).is_some() {
        return Ok(true);
    }
    if !lease.is_current() {
        return Ok(false);
    }
    let (store, file_cache) = (storage.objects(), storage.immutable_file_cache());
    let segment_caches = VortexSegmentCaches {
        ranges: storage.data_cache(),
        immutable_file_cache: file_cache,
    };
    let meta = PartitionedFile::new(path.to_owned(), size).object_meta;
    let opened =
        ValidatedVortexFile::read(store, cache, segment_caches, None, tenant, meta).await?;
    let bytes = opened.charged_bytes;
    if !lease.admits(bytes) {
        return Ok(false);
    }
    let reservation = match storage.metadata_resources() {
        Some(resources) => match resources.try_reserve_metadata(bytes) {
            Ok(reservation) => Some(reservation),
            Err(_) => return Ok(false),
        },
        None => None,
    };
    let facts = match file_cache {
        Some(file_cache) => {
            let footer = opened.file.footer();
            let build = || build_prepared_file_facts(footer, Some(&opened.schema));
            let estimated = estimate_file_facts_bytes(footer);
            file_cache
                .prime_prepared_index(opened.facts_key(), estimated, lease, build)
                .await
        }
        None => None,
    };
    let retained = opened_vortex_file_cache();
    let location = opened.meta.location.clone();
    let inserted = lease
        .publish(bytes, || {
            let entry = opened.into_entry(store, cache, facts, reservation);
            retained
                .insert_if_absent(cache, &location, tenant, size, entry)
                .then_some(())
        })
        .is_some();
    Ok(inserted
        || retained
            .get_for_owner(cache, &location, tenant)
            .is_some_and(|entry| entry.object_meta().size == size))
}

/// Opens one warehouse object on its Vortex footer and metadata segments,
/// reading its segments through the node's byte cache `ranges` as the scan
/// does, and reports whether that footer came from the node's footer cache.
///
/// The cached entry is keyed and validated exactly as the scan's opener keys
/// it, and costs one lookup. A footer read here is not cached: it proves
/// nothing until the caller validates the tenant seal it carries.
///
/// # Errors
///
/// Returns the Vortex open error, marked stale when the object no longer
/// exists.
async fn open_footer(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    ranges: Option<&Arc<RangeCache>>,
    path: String,
    size: u64,
) -> DataFusionResult<(VortexFile, bool)> {
    let meta = PartitionedFile::new(path, size).object_meta;
    let cached = cache
        .get(&meta.location)
        .filter(|entry| entry.is_valid_for(&meta))
        .and_then(|entry| {
            entry
                .file_metadata
                .as_any()
                .downcast_ref::<CachedVortexMetadata>()
                .map(|cached| (cached.footer().clone(), cached.metadata().cloned()))
        });
    let session = oracle_vortex_session();
    let reads = Arc::new(StaleMarkingReads::for_store(
        Arc::clone(store),
        &meta.location,
        session.handle(),
        ranges.cloned(),
        true,
        #[cfg(any(test, feature = "test-support"))]
        None,
    ));
    let mut options = bound_optional_reads(session.open_options()).with_file_size(size);
    if let Some(ranges) = ranges {
        let (object, path) = segment_cache_key_for_meta(&meta);
        options = options.with_segment_cache(Arc::new(CachedSegments {
            cache: Some(Arc::clone(ranges)),
            immutable_file_cache: None,
            tenant: None,
            object,
            path,
            cache_writes: true,
        }));
    }
    let open = |options: vortex::file::VortexOpenOptions| async move {
        options
            .open(reads)
            .await
            .map_err(|error| DataFusionError::External(Box::new(error)))
    };
    if let Some((footer, Some(metadata))) = cached {
        let file = open(
            options
                .include_metadata()
                .with_footer(footer)
                .with_metadata(metadata),
        )
        .await?;
        return Ok((file, true));
    }
    Ok((open(options.include_metadata()).await?, false))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::ops::Range;

    use arrow::array::{Array, AsArray, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Int64Type, Schema};
    use async_trait::async_trait;
    use bytes::Bytes;
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use object_store::ObjectStoreExt as _;
    use object_store::PutPayload;
    use object_store::path::Path;
    use vortex::array::VortexSessionExecute as _;
    use vortex::arrow::{ArrowSessionExt as _, ExecuteArrowExt as _};
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    use super::*;
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::errors::is_tenant_invariant_error;
    use crate::storage::dictionary::key::fp128_bytes;
    use crate::storage::file_cache::{CacheOutcome, TestFlightPause};
    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::test_fixtures::FIXTURE_TENANT;
    use crate::test_fixtures::{
        HotTable, large_batch, logged_warehouse, swap_leaf_scans_with_projection, texts, variant_of,
    };
    use crate::vortex::KEY_TENANT;
    use crate::vortex::tests::{
        FOOTER_WINDOW, LoggedStore, ReadLog, overlaps, payload_ranges, segment_ranges,
    };
    use crate::vortex::tests::{open, write_sealed, write_with_segments};
    use wyrd_types::variant::variant_field;

    include!("vortex_scan/tests/hot_scans.rs");
    include!("vortex_scan/tests/metadata.rs");
    include!("vortex_scan/tests/segment_cache.rs");
    include!("vortex_scan/tests/flat_dict.rs");
    include!("vortex_scan/tests/cancellation.rs");
    include!("vortex_scan/tests/dictionary_cache.rs");
    include!("vortex_scan/tests/dictionary_kernels.rs");
    include!("vortex_scan/tests/fingerprint_cache.rs");
    include!("vortex_scan/tests/restart_blocks.rs");
    include!("vortex_scan/tests/dictionary_consumers.rs");
    include!("vortex_scan/tests/persistent_cursor.rs");
    mod field_metadata;
    mod prepared_index_budget;
    mod prepared_lanes;

    /// Segment source wrapper counting every segment read triggered by
    /// [`TenantVortexReaderFactory::ensure_prepared_index`].
    struct CountingSegmentSource {
        /// Underlying segment source delegated to on each request.
        inner: Arc<dyn SegmentSource>,
        /// Total number of segment read requests observed.
        requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SegmentSource for CountingSegmentSource {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.request(id)
        }
    }

    /// Builds a [`TenantVortexReaderFactory`] wired to `storage` for unit tests.
    fn test_reader_factory_for_storage(
        storage: &crate::storage::BifrostStorage,
        decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    ) -> TenantVortexReaderFactory {
        TenantVortexReaderFactory {
            store: Arc::clone(storage.objects()),
            metadata_cache: storage.metadata_cache().cloned(),
            ranges: storage.data_cache().cloned(),
            immutable_file_cache: storage.immutable_file_cache().cloned(),
            decoded_onpair_cache,
            dict_slices: Arc::new(RwLock::new(HashMap::new())),
            attempt: VortexAttemptContext::new(),
            metadata_resources: storage.metadata_resources().cloned(),
            counters: ScanLifecycleCounters::new(),
            cache_writes: true,
            tenant: *FIXTURE_TENANT,
        }
    }

    /// Writes a sealed two-column Vortex file for prepared-index refusal tests
    /// and returns `(schema, file_len, counting_file, segment_requests)`.
    ///
    /// # Panics
    ///
    /// Panics if building, persisting, or opening the fixture fails.
    async fn setup_prepared_refusal_fixture(
        store: &Arc<dyn ObjectStore>,
        path: &Path,
    ) -> (
        SchemaRef,
        u64,
        VortexFile,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(0..10_000_i64)),
                Arc::new(StringArray::from_iter_values(
                    (0..10_000).map(|i| format!("row-{i}")),
                )),
            ],
        )
        .expect("record batch");
        let bytes = write_sealed(&batch, &[], *FIXTURE_TENANT);
        store
            .put(path, PutPayload::from_bytes(Bytes::from(bytes.clone())))
            .await
            .expect("put vortex file");
        let segment_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opened = oracle_vortex_session()
            .open_options()
            .include_metadata()
            .open_object_store(store, path.clone())
            .await
            .expect("open vortex file");
        let vortex_file = opened
            .clone()
            .with_segment_source(Arc::new(CountingSegmentSource {
                inner: opened.segment_source(),
                requests: Arc::clone(&segment_requests),
            }));
        (schema, bytes.len() as u64, vortex_file, segment_requests)
    }

    /// Proves that when `prepared_indexes` refuses admission (`capacity <
    /// estimated`), [`TenantVortexReaderFactory::ensure_prepared_index`] returns
    /// `Ok(None)` with zero segment reads, and that an admitted build still
    /// reads none: file facts come from the footer alone.
    ///
    /// # Panics
    ///
    /// Panics if either call requests a segment or refusal publishes an index.
    #[tokio::test]
    async fn ensure_prepared_index_performs_zero_segment_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("warehouse/prepared-refusal/part-000.vortex");
        let store = warehouse.storage().objects();
        let (schema, file_len, vortex_file, segment_requests) =
            setup_prepared_refusal_fixture(store, &path).await;
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache enabled");
        let factory = TenantVortexReaderFactory {
            metadata_cache: None,
            ranges: None,
            metadata_resources: None,
            ..test_reader_factory_for_storage(warehouse.storage(), None)
        };

        // Tighten `prepared_indexes` cap below the file's estimated size so
        // admission is refused before the facts are built.
        file_cache.set_prepared_indexes_cap_for_test(Some(64));
        let reads_before = log.ranges(file_len).len();
        let refusals_before = file_cache.stats()[1].refusals;
        let object = ObjectIdentity::from_path(path.as_ref(), None);

        let refused = factory
            .ensure_prepared_index(object, &vortex_file, Some(schema.as_ref()))
            .await
            .expect("refusal must return Ok(None), not an error");
        assert!(
            refused.is_none(),
            "refused prepared_indexes admission must return Ok(None)"
        );
        assert_eq!(
            segment_requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "refused ensure_prepared_index must perform zero Vortex segment reads"
        );
        assert_eq!(
            log.ranges(file_len).len(),
            reads_before,
            "refused ensure_prepared_index must perform zero object-store reads"
        );
        assert!(
            file_cache.stats()[1].refusals > refusals_before,
            "refused admission must record a prepared_indexes refusal"
        );
        let key = PreparedIndexKey {
            tenant_id: *FIXTURE_TENANT,
            object,
        };
        assert!(
            file_cache.get_prepared_index(&key).is_none(),
            "refused index must not be cached"
        );

        // Restoring normal budget admits the footer facts.
        file_cache.set_prepared_indexes_cap_for_test(None);
        let admitted = factory
            .ensure_prepared_index(object, &vortex_file, Some(schema.as_ref()))
            .await
            .expect("admitted ensure_prepared_index succeeds")
            .expect("index must be cached once capacity is restored");
        assert_eq!(admitted.value().columns.len(), 2);
        assert!(
            admitted
                .value()
                .columns
                .iter()
                .all(|c| c.file_stats.exact && !c.granules.is_resident()),
            "admitted facts must carry exact file statistics and no granules"
        );
        assert_eq!(
            segment_requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "building file facts must read no segment"
        );
    }

    /// Verifies warm `OpenedVortexFileCache` hits in `validate_file` reuse
    /// cached `dict_slice_coords` without re-walking the root layout tree,
    /// while still re-registering coordinates into a fresh `DecodedOnPairCache`
    /// and exposing `DecodedOnPairCache` via `session_decoded_onpair_cache`.
    #[tokio::test]
    async fn opened_file_cache_hit_skips_collect_dict_slice_coords_and_reregisters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let storage = warehouse.storage();
        let store = Arc::clone(storage.objects());
        let path = Path::from("warehouse/dict_coords.vortex");

        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, false).with_metadata(HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                "42".to_owned(),
            )])),
        ]));
        let urls: Vec<String> = (0..1024)
            .map(|i| format!("https://example.com/path/{}", i % 16))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(arrow::array::StringArray::from(urls))],
        )
        .expect("record batch");
        let bytes = write_sealed(&batch, &[], *FIXTURE_TENANT);
        let size = u64::try_from(bytes.len()).expect("len fits u64");
        store
            .put(&path, PutPayload::from_bytes(Bytes::from(bytes)))
            .await
            .expect("put sealed vortex file");

        let onpair_cache = Arc::new(DecodedOnPairCache::new(4 << 20, None));
        let session = with_session_decoded_onpair_cache(
            oracle_vortex_session().fork(),
            Arc::clone(&onpair_cache),
        );
        let resolved_cache = session_decoded_onpair_cache(&session)
            .expect("session_decoded_onpair_cache must return attached cache");
        assert!(Arc::ptr_eq(&resolved_cache, &onpair_cache));

        let pf = PartitionedFile::new(path.to_string(), size);
        let vortex_file = session
            .open_options()
            .include_metadata()
            .with_file_size(size)
            .open_object_store(&store, path.clone())
            .await
            .expect("open vortex file");

        // Cold validate_file populates OpenedVortexFileCache + dict_slice_coords.
        let factory = test_reader_factory_for_storage(storage, Some(Arc::clone(&onpair_cache)));
        let _ = factory
            .validate_file(&pf, &vortex_file, false)
            .await
            .expect("cold validate_file");
        let cached = opened_vortex_file_cache()
            .get(
                storage.metadata_cache().expect("metadata cache"),
                &path,
                *FIXTURE_TENANT,
                size,
            )
            .expect("entry cached after cold validate_file");

        // Warm validate_file with a brand-new DecodedOnPairCache (simulating
        // eviction) must NOT re-walk `collect_dict_slice_coords` yet must
        // re-register every cached coordinate into the fresh cache.
        let fresh_onpair = Arc::new(DecodedOnPairCache::new(4 << 20, None));
        let warm_factory =
            test_reader_factory_for_storage(storage, Some(Arc::clone(&fresh_onpair)));

        let calls_before =
            COLLECT_DICT_SLICE_COORDS_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        let _ = warm_factory
            .validate_file(&pf, &vortex_file, true)
            .await
            .expect("warm validate_file");
        let calls_after =
            COLLECT_DICT_SLICE_COORDS_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            calls_after, calls_before,
            "warm validate_file must reuse cached dict_slice_coords without calling collect_dict_slice_coords"
        );
        for &((obj, seg_id), expected_coords) in cached.dict_slice_coords() {
            assert_eq!(
                fresh_onpair.lookup_dict_slice(obj, seg_id),
                Some(expected_coords),
                "warm validate_file must re-register cached dict slice coordinates"
            );
        }
    }
}
