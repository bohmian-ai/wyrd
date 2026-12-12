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
#[cfg(test)]
use vortex::layout::LayoutReaderRef;
use vortex::layout::layouts::chunked::Chunked as ChunkedLayoutTag;
use vortex::layout::layouts::dict::Dict as DictLayoutTag;
use vortex::layout::layouts::struct_::Struct as StructLayoutTag;
use vortex::layout::layouts::zoned::Zoned as ZonedLayoutTag;
use vortex::layout::segments::{SegmentCache, SegmentFuture, SegmentId, SegmentSource};
use vortex::session::VortexSession;
use vortex_datafusion::reader::VortexReaderFactory;
use vortex_datafusion::{
    CachedVortexMetadata, VortexPhysicalCodec, VortexSource, VortexTableOptions,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::error::BifrostError;

use super::exec::{HotObjects, mark_vortex_stale};
use super::telemetry::laned_vortex_runtime;
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::resources::{DecodeBufferDepot, MetadataReservation, OracleMetadataResources};
use crate::storage::file_cache::{
    CacheAdmissionError, CacheAdmissionOutcome, ChargedEntry, DictFingerprintTable,
    DictSliceCoordEntry, DictSliceCoords, DictSliceSegmentKey, FlatDict, FlatDictKey, GranuleStats,
    ImmutableFileCache, NullableFlatDict, ObjectIdentity, PreparedColumnStats, PreparedFileIndex,
    PreparedIndexKey, RetainedFlatDict, StatScalar, UncachedFlatDictReservation,
    UncachedNullableFlatDictReservation, UnwrappedSegment, UnwrappedSegmentKey, path_hash_of,
    varbin_array_from_retained_flat_dict,
};
use crate::storage::{
    DecodedOnPairCache, RangeCache, SegmentExternalOwner, SegmentIdentity, StorageOrigin,
    buffer_segment_identity, buffer_storage_origin,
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

/// Session variable attaching the node's [`DecodedOnPairCache`] onto a
/// [`VortexSource`]'s [`VortexSession`] so fused dictionary operators reuse
/// cached decoded dictionaries (and [`ImmutableFileCache`] [`FlatDict`]s)
/// across queries instead of re-decompressing `OnPair`/`FSST` values per scan.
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
/// [`VortexSource`]'s [`VortexSession`] so [`crate::oracle::fused::dictionary`]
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

/// Opens a [`vortex::file::VortexFile`] using the warehouse [`ObjectStore`]
/// bound onto `session` via [`VortexStoreSession`] when present, falling back
/// to `fallback_store` for plain listing-table [`VortexSource`]s.
///
/// This is the single canonical opener for every fused metadata/footer/zoned-stats
/// caller in `oracle/`, ensuring tenant-scoped warehouse paths always resolve
/// against the same prefixed store as [`TenantVortexReaderFactory`] rather than
/// DataFusion's unprefixed `LocalFileSystem`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if opening or decoding the Vortex
/// file fails.
pub(crate) async fn open_session_vortex_file(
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
        .with_file_size(file.object_meta.size)
        .open_object_store(&store, file.object_meta.location.clone())
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Opens a Vortex file's [`Footer`](vortex::file::Footer) via
/// [`open_session_vortex_file`].
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if opening or decoding the Vortex
/// footer fails.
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

/// Walks `plan` top-down and binds `cancel` (when `Some`) and `memory_pool`
/// (when `Some`) onto every embedded [`VortexSource`] leaf (`DataSourceExec`,
/// `VortexAggregateExec`, and `VortexTopKScanExec`).
pub(super) fn bind_plan_attempt_context(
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
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::FusedScalarAggregateExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::FusedDictGroupExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::FusedDistinctRidersExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::FusedTwoPassTopKExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(agg) =
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::FusedUnorderedLimitExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
    }
    if let Some(topk) =
        (plan as &dyn std::any::Any).downcast_ref::<super::fused::VortexTopKScanExec>()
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
        (plan as &dyn std::any::Any).downcast_ref::<super::vortex_engine::VortexAggregateExec>()
    {
        bind_source_attempt_context(agg.vortex_source(), cancel.clone(), memory_pool.clone());
        let len_only_cols = super::vortex_engine::dict_eval::length_and_emptiness_only_col_ids(agg);
        let (hash_only_cols, hash_only_emptiness_cols) =
            super::vortex_engine::ingest::hash_only_col_ids_for_vortex_agg(agg);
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

/// One object's Vortex reads, failing as stale when the object is gone and
/// staging eligible segment reads in [`RangeCache`] for zero-copy admission.
///
/// A hot leaf's objects are pinned by its Oracle cut; one that vanished
/// was expired underneath the query, so its not-found read is classified
/// as the stale-object refusal Parquet hot scans raise. When `ranges` is
/// attached and `cache_writes` is enabled, uniquely owned host read buffers
/// are wrapped in a shared ledger-charged backing so [`CachedSegments::put`]
/// can admit them zero-copy while Vortex's cache adapter retains its handle.
struct StaleMarkingReads {
    /// The store reads.
    inner: Arc<dyn VortexReadAt>,
    /// Optional node byte cache for zero-copy staged segment charging.
    ranges: Option<Arc<RangeCache>>,
    /// Whether newly read segments should be staged for cache admission.
    cache_writes: bool,
    /// Precomputed BLAKE3 digest of the warehouse object path for O(1)
    /// [`StorageOrigin`] provenance tagging on every host read.
    path_hash: [u8; 32],
}

impl StaleMarkingReads {
    /// Stages a freshly read host buffer for zero-copy cache admission when
    /// `ranges` is attached and `cache_writes` is enabled, and tags every
    /// non-empty host buffer with its warehouse [`StorageOrigin`].
    fn wrap_read_handle(
        ranges: Option<&RangeCache>,
        cache_writes: bool,
        path_hash: [u8; 32],
        file_offset: u64,
        handle: BufferHandle,
    ) -> BufferHandle {
        if !handle.is_on_host() {
            return handle;
        }
        let mut buf = handle.unwrap_host();
        if cache_writes && let Some(ranges) = ranges {
            buf = ranges.prepare_segment_read(buf);
        }
        if !buf.is_empty() {
            let alignment = buf.alignment();
            let base_ptr = buf.as_ptr().addr();
            let base_len = buf.len();
            buf = ByteBuffer::from_external_owner(
                SegmentExternalOwner::from_byte_buffer(
                    buf,
                    StorageOrigin {
                        path_hash,
                        file_offset,
                        base_ptr,
                        base_len,
                    },
                ),
                alignment,
            );
        }
        BufferHandle::new_host(buf)
    }
}

impl VortexReadAt for StaleMarkingReads {
    fn uri(&self) -> Option<&Arc<str>> {
        self.inner.uri()
    }

    fn coalesce_config(&self) -> Option<CoalesceConfig> {
        self.inner.coalesce_config()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    /// The object's size.
    ///
    /// # Errors
    ///
    /// The returned future fails with the store's error, marked stale when
    /// the object no longer exists.
    fn size(&self) -> BoxFuture<'static, VortexResult<u64>> {
        self.inner
            .size()
            .map(|size| size.map_err(mark_vortex_stale))
            .boxed()
    }

    /// Reads `length` bytes at `offset` from the store.
    ///
    /// # Errors
    ///
    /// The returned future fails with the store's error, marked stale when
    /// the object no longer exists.
    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> BoxFuture<'static, VortexResult<BufferHandle>> {
        let ranges = self.ranges.clone();
        let cache_writes = self.cache_writes;
        let path_hash = self.path_hash;
        self.inner
            .read_at(offset, length, alignment)
            .map(move |read| {
                read.map(|handle| {
                    Self::wrap_read_handle(
                        ranges.as_deref(),
                        cache_writes,
                        path_hash,
                        offset,
                        handle,
                    )
                })
                .map_err(mark_vortex_stale)
            })
            .boxed()
    }

    /// Reads a batch of ranges from the store as one batch.
    ///
    /// # Errors
    ///
    /// Each failed range carries the store's error, marked stale when the
    /// object no longer exists.
    fn read_ranges(&self, requests: Arc<[ReadAtRequest]>) -> ReadAtStream {
        let ranges = self.ranges.clone();
        let cache_writes = self.cache_writes;
        let path_hash = self.path_hash;
        self.inner
            .read_ranges(requests)
            .map(move |(request, read)| {
                let offset = request.offset;
                let mapped = read
                    .map(|handle| {
                        Self::wrap_read_handle(
                            ranges.as_deref(),
                            cache_writes,
                            path_hash,
                            offset,
                            handle,
                        )
                    })
                    .map_err(mark_vortex_stale);
                (request, mapped)
            })
            .boxed()
    }
}

/// One warehouse object's Vortex segments in the node's byte cache.
///
/// The cache and its charging are the ones Parquet hot scans use for byte
/// ranges: warehouse objects are immutable, so a segment read once is
/// served again without a store read. An open answered wholly from the
/// footer cache confirms the object still exists in
/// [`TenantVortexReaderFactory::validate_file`], before any lookup here.
struct CachedSegments {
    /// The node's byte cache, when configured.
    cache: Option<Arc<RangeCache>>,
    /// Unified tenant-isolated [`ImmutableFileCache`] for Layer-1 unwrapped
    /// segments.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Owning tenant scoping [`ImmutableFileCache`] lookups and
    /// [`SegmentIdentity`] provenance tagging.
    tenant: Option<DataTenantId>,
    /// Immutable 32-byte object identity derived from `path`.
    object: ObjectIdentity,
    /// The object's normalized path in the cache, shared across segment lookups
    /// to avoid cloning a `String` per segment.
    path: Arc<str>,
    /// Whether misses should admit newly read segments into `cache`.
    ///
    /// Bulk scans larger than `cache.limit_bytes()` set this to `false` so
    /// they still benefit from hot cached segments without evicting them.
    cache_writes: bool,
}

/// Wraps a cached [`ChargedEntry<UnwrappedSegment>`] in a zero-copy
/// [`ByteBuffer`] whose external owner pins the `Arc<ChargedEntry<...>>` so
/// its [`MetadataReservation`] stays live until the last borrower drops even
/// after LRU eviction.
fn pin_charged_unwrapped_segment(
    entry: Arc<ChargedEntry<UnwrappedSegment>>,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    segment_id: u32,
) -> ByteBuffer {
    let bytes = &entry.value().bytes;
    if bytes.is_empty() {
        return bytes.clone();
    }
    let align = bytes.alignment();
    let (path_hash, file_offset) = buffer_storage_origin(bytes).unwrap_or((object.to_bytes(), 0));
    let origin = StorageOrigin {
        path_hash,
        file_offset,
        base_ptr: bytes.as_ptr().addr(),
        base_len: bytes.len(),
    };
    let identity = SegmentIdentity {
        tenant_id,
        object,
        segment_id,
    };
    ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_charged_unwrapped(entry, origin, identity),
        align,
    )
}

/// Execution-pool reservation owner keeping an uncached Layer-1 unwrapped
/// segment charged against the executing query's [`MemoryPool`] on cache
/// namespace refusal until the last segment handle drops.
struct UnwrappedPoolReservation {
    /// Unwrapped segment bytes kept alive for the lifetime of this owner.
    bytes: ByteBuffer,
    /// Query memory-pool reservation released when this owner drops.
    _reservation: MemoryReservation,
}

impl AsRef<[u8]> for UnwrappedPoolReservation {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Decodes `host` through Zstd-3 and tags the resulting post-wrapper buffer
/// with `identity` and `origin_pair` for Layer-1 [`ImmutableFileCache`] storage.
///
/// # Errors
///
/// Propagates any Zstd decompression error from `zstd_unwrap_segment`.
fn build_unwrapped_segment(
    host: &ByteBuffer,
    uncompressed_len: u64,
    origin_pair: ([u8; 32], u64),
    identity: SegmentIdentity,
) -> VortexResult<UnwrappedSegment> {
    let unwrapped = vortex::layout::layouts::flat::zstd_unwrap_segment(
        BufferHandle::new_host(host.clone()),
        uncompressed_len,
    )?;
    let unwrapped_buf = unwrapped.to_host_sync();
    let align = unwrapped_buf.alignment();
    let origin = StorageOrigin {
        path_hash: origin_pair.0,
        file_offset: origin_pair.1,
        base_ptr: unwrapped_buf.as_ptr().addr(),
        base_len: unwrapped_buf.len(),
    };
    let tagged = if unwrapped_buf.is_empty() {
        unwrapped_buf
    } else {
        ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer_with_identity(unwrapped_buf, origin, identity),
            align,
        )
    };
    Ok(UnwrappedSegment { bytes: tagged })
}

/// Reserves `bytes` against `attempt`'s bound query [`MemoryPool`] under
/// `consumer_name` **before** running an uncached decode or expansion allocation.
///
/// # Errors
///
/// Returns a Vortex error naming `context` when the bound query `MemoryPool`
/// rejects the requested reservation.
fn reserve_execution_before_alloc(
    attempt: &VortexAttemptContext,
    consumer_name: &str,
    bytes: usize,
    context: &str,
) -> VortexResult<Option<MemoryReservation>> {
    if bytes == 0 {
        return Ok(None);
    }
    let Some(pool) = attempt.memory_pool() else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new(consumer_name).register(&pool);
    reservation.try_grow(bytes).map_err(|err| {
        vortex::error::vortex_err!("query memory pool exhausted {context}: {err}")
    })?;
    Ok(Some(reservation))
}

/// Attaches a pre-admitted (or post-reconciled) execution [`MemoryReservation`]
/// onto an uncached [`UnwrappedSegment`], preserving [`SegmentIdentity`]
/// provenance for downstream [`FlatDict`] caching until last drop.
fn wrap_uncached_unwrapped_segment(
    seg: UnwrappedSegment,
    identity: SegmentIdentity,
    origin_pair: ([u8; 32], u64),
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<BufferHandle> {
    if seg.bytes.is_empty() {
        return Ok(BufferHandle::new_host(seg.bytes));
    }
    let actual_len = seg.bytes.len();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual_len > reserved {
            res.try_grow(actual_len - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted unwrapping segment {}: {err}",
                    identity.segment_id
                )
            })?;
        } else if actual_len < reserved {
            res.shrink(reserved - actual_len);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-unwrapped-segment").register(&pool);
        res.try_grow(actual_len).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted unwrapping segment {}: {err}",
                identity.segment_id
            )
        })?;
        reservation = Some(res);
    }
    if let Some(res) = reservation {
        let align = seg.bytes.alignment();
        let owned = ByteBuffer::from_external_owner(
            UnwrappedPoolReservation {
                bytes: seg.bytes,
                _reservation: res,
            },
            align,
        );
        let tagged = SegmentExternalOwner::tag_buffer(owned, identity, origin_pair.0);
        return Ok(BufferHandle::new_host(tagged));
    }
    Ok(BufferHandle::new_host(seg.bytes))
}

/// Converts a Layer-1 [`CacheAdmissionOutcome`] into a [`BufferHandle`],
/// pinning cache reservations for admitted segments, or admitting execution
/// memory **before** calling `build_refused` when namespace admission was
/// refused.
///
/// # Errors
///
/// Returns an error if the bound query [`MemoryPool`] rejects the uncached
/// segment reservation before decode or if Zstd decompression fails.
fn finish_unwrapped_admission(
    outcome: CacheAdmissionOutcome<UnwrappedSegment>,
    target_len: usize,
    identity: SegmentIdentity,
    origin_pair: ([u8; 32], u64),
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> VortexResult<UnwrappedSegment>,
) -> VortexResult<BufferHandle> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => {
            Ok(BufferHandle::new_host(pin_charged_unwrapped_segment(
                entry,
                identity.tenant_id,
                identity.object,
                identity.segment_id,
            )))
        }
        CacheAdmissionOutcome::Uncached(seg) => {
            wrap_uncached_unwrapped_segment(seg, identity, origin_pair, None, attempt)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-unwrapped-segment",
                target_len,
                &format!("unwrapping segment {}", identity.segment_id),
            )?;
            let seg = build_refused()?;
            wrap_uncached_unwrapped_segment(seg, identity, origin_pair, reservation, attempt)
        }
    }
}

/// Session-scoped Layer-1 segment unwrapper shared across V1 (`FlatReader`),
/// V2 (`segment_scan::execute`), and follower-bound Vortex scans.
///
/// Reserves `uncompressed_len` before calling `zstd_unwrap_segment`, caches
/// post-wrapper Layer-1 bytes once per `(DataTenantId, ObjectIdentity, SegmentId)`
/// with single-flight coalescing and attempt cancellation propagation, and
/// falls back cleanly to query-governed uncached unwrap on namespace refusal.
struct ImmutableSegmentUnwrapCache {
    /// Unified tenant-isolated Layer-1 cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
    /// Shared mutable per-attempt cancellation and execution-pool binding.
    attempt: Arc<VortexAttemptContext>,
}

impl fmt::Debug for ImmutableSegmentUnwrapCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImmutableSegmentUnwrapCache")
            .field(
                "is_cancelled",
                &self.attempt.cancellation_token().is_cancelled(),
            )
            .finish_non_exhaustive()
    }
}

impl vortex::layout::layouts::flat::SegmentUnwrapCache for ImmutableSegmentUnwrapCache {
    fn unwrap_segment(
        &self,
        segment: BufferHandle,
        uncompressed_len: u64,
    ) -> VortexResult<BufferHandle> {
        let target_len = usize::try_from(uncompressed_len).map_err(|_| {
            vortex::error::vortex_err!("Zstd uncompressed length {uncompressed_len} exceeds usize")
        })?;
        // Already-unwrapped segment from Layer-1 cache: return untouched so
        // its borrower-pinned owner stays intact without re-entering Zstd.
        if segment.len() == target_len {
            return Ok(segment);
        }
        let host = segment.to_host_sync();
        let Some((identity, _)) = buffer_segment_identity(&host) else {
            return vortex::layout::layouts::flat::zstd_unwrap_segment(
                BufferHandle::new_host(host),
                uncompressed_len,
            );
        };
        let origin_pair = buffer_storage_origin(&host).unwrap_or((identity.object.to_bytes(), 0));
        let key = UnwrappedSegmentKey {
            tenant_id: identity.tenant_id,
            object: identity.object,
            segment_id: identity.segment_id,
        };
        let estimated = target_len.saturating_add(std::mem::size_of::<UnwrappedSegment>());
        let cancel = self.attempt.cancellation_token();
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_unwrapped_segment_cancellable(key, estimated, &cancel, || {
                build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity)
            }) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(vortex::error::vortex_err!(
                    "segment unwrap cancelled for segment {}",
                    identity.segment_id
                ));
            }
            Err(CacheAdmissionError::Build(err)) => return Err(err),
        };
        finish_unwrapped_admission(
            outcome,
            target_len,
            identity,
            origin_pair,
            &self.attempt,
            || build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity),
        )
    }

    fn unwrap_segment_async<'a>(
        &'a self,
        segment: BufferHandle,
        uncompressed_len: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = VortexResult<BufferHandle>> + Send + 'a>>
    {
        Box::pin(async move {
            let target_len = usize::try_from(uncompressed_len).map_err(|_| {
                vortex::error::vortex_err!(
                    "Zstd uncompressed length {uncompressed_len} exceeds usize"
                )
            })?;
            if segment.len() == target_len {
                return Ok(segment);
            }
            let host = segment.into_host().await;
            let Some((identity, _)) = buffer_segment_identity(&host) else {
                return vortex::layout::layouts::flat::zstd_unwrap_segment(
                    BufferHandle::new_host(host),
                    uncompressed_len,
                );
            };
            let origin_pair =
                buffer_storage_origin(&host).unwrap_or((identity.object.to_bytes(), 0));
            let key = UnwrappedSegmentKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                segment_id: identity.segment_id,
            };
            let estimated = target_len.saturating_add(std::mem::size_of::<UnwrappedSegment>());
            let cancel = self.attempt.cancellation_token();
            let outcome = match self
                .immutable_file_cache
                .try_get_or_insert_unwrapped_segment_async(
                    key,
                    estimated,
                    Some(&cancel),
                    || async {
                        build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity)
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(vortex::error::vortex_err!(
                        "segment unwrap cancelled for segment {}",
                        identity.segment_id
                    ));
                }
                Err(CacheAdmissionError::Build(err)) => return Err(err),
            };
            finish_unwrapped_admission(
                outcome,
                target_len,
                identity,
                origin_pair,
                &self.attempt,
                || build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity),
            )
        })
    }
}

/// Extracts canonical [`SegmentIdentity`] from any host buffer owned by
/// `array` before eager `VarBinViewArray` canonicalization drops provenance.
fn extract_segment_identity_from_array(array: &vortex::array::ArrayRef) -> Option<SegmentIdentity> {
    let mut stack = vec![array.clone()];
    let mut visited = 0_usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > 128 {
            return None;
        }
        for handle in node.buffer_handles() {
            if let Some(host) = handle.as_host_opt()
                && !host.is_empty()
                && let Some((identity, _)) = buffer_segment_identity(host)
            {
                return Some(identity);
            }
        }
        for child in node.slots().iter().flatten() {
            stack.push(child.clone());
        }
    }
    None
}

/// Zero-copy reader over front-coded dictionary entries backed directly by a
/// Vortex `VarBinView` or `VarBin` array without staging a canonical
/// `VarBinViewArray` copy.
enum FrontCodedEncodedSource {
    /// Direct host-buffer view over a `VarBinViewArray`.
    VarBinView {
        /// Owned `VarBinViewArray` handle keeping host buffers alive.
        vbv: vortex::array::arrays::VarBinViewArray,
        /// Cached host-buffer slices matching `vbv.data_buffers()`.
        buffers: Vec<ByteBuffer>,
    },
    /// Direct host-buffer view over a `VarBinArray` (`offsets + bytes`) with
    /// zero `VarBinViewArray` staging copy.
    VarBin {
        /// Owned `VarBinArray` handle keeping offsets and bytes alive.
        vb: vortex::array::arrays::VarBinArray,
        /// Primitive offsets array (`u32`, `u64`, `i32`, or `i64`).
        offsets: vortex::array::arrays::PrimitiveArray,
        /// Contiguous encoded bytes buffer.
        bytes: ByteBuffer,
    },
}

impl FrontCodedEncodedSource {
    /// Attempts to borrow `values` directly as a `VarBinView` or `VarBin`
    /// front-coded source without staging a `VarBinViewArray` copy.
    fn try_borrow(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> Option<Self> {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray, VarBin, VarBinView};

        if let Some(vbv) = values.as_opt::<VarBinView>() {
            let owned = vbv.into_owned();
            let buffers = owned
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            return Some(Self::VarBinView {
                vbv: owned,
                buffers,
            });
        }
        if let Some(vb) = values.as_opt::<VarBin>() {
            let owned = vb.into_owned();
            let offsets_ref = owned.offsets();
            let offsets = if let Some(prim) = offsets_ref.as_opt::<Primitive>() {
                prim.into_owned()
            } else {
                offsets_ref
                    .clone()
                    .execute::<PrimitiveArray>(exec_ctx)
                    .ok()?
            };
            let bytes = owned.bytes().clone();
            return Some(Self::VarBin {
                vb: owned,
                offsets,
                bytes,
            });
        }
        None
    }

    /// Returns the number of dictionary entries.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::VarBinView { vbv, .. } => vbv.len(),
            Self::VarBin { vb, .. } => vb.len(),
        }
    }

    /// Returns whether the underlying array dtype is binary rather than UTF-8.
    #[inline]
    fn is_binary(&self) -> bool {
        use vortex::array::dtype::DType;
        match self {
            Self::VarBinView { vbv, .. } => matches!(vbv.dtype(), DType::Binary(_)),
            Self::VarBin { vb, .. } => matches!(vb.dtype(), DType::Binary(_)),
        }
    }

    /// Evaluates the dictionary entry validity mask.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if validity execution fails.
    fn validity_mask(
        &self,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::mask::Mask> {
        let n = self.len();
        match self {
            Self::VarBinView { vbv, .. } => vbv.validity()?.execute_mask(n, exec_ctx),
            Self::VarBin { vb, .. } => vb.validity()?.execute_mask(n, exec_ctx),
        }
    }

    /// Returns the raw front-coded encoded byte slice for entry `idx`.
    #[inline]
    fn encoded_slice(&self, idx: usize) -> Option<&[u8]> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv, buffers } => {
                let view = vbv.views().get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    buffers
                        .get(vref.buffer_index as usize)?
                        .get(vref.as_range())
                }
            }
            Self::VarBin { offsets, bytes, .. } => {
                let (start, end) = match offsets.ptype() {
                    PType::U32 => {
                        let s = offsets.as_slice::<u32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::U64 => {
                        let s = offsets.as_slice::<u64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I32 => {
                        let s = offsets.as_slice::<i32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I64 => {
                        let s = offsets.as_slice::<i64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    _ => return None,
                };
                bytes.get(start..end)
            }
        }
    }
}

/// Computes exact expanded UTF-8 payload byte total for a front-coded
/// [`FrontCodedEncodedSource`] (all-valid or nullable) before allocating the
/// target [`FlatDict::bytes`] buffer.
fn estimate_front_coded_expanded_payload_bytes(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
) -> Option<usize> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let all_valid = matches!(mask, vortex::mask::Mask::AllTrue(_));
    let n = source.len();
    let mut prev_len = 0_usize;
    let mut total_bytes = 0_usize;
    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            prev_len = 0;
            continue;
        }
        let encoded = source.encoded_slice(idx)?;
        let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.len()
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len).ok()?;
            shared.saturating_add(suffix.len())
        };
        total_bytes = total_bytes.saturating_add(cur_len);
        prev_len = cur_len;
    }
    Some(total_bytes)
}

/// Internal classification for front-coded [`FlatDict`] construction failures
/// separating recoverable overflow fallbacks from actual corrupt streams.
enum FrontCodedDecodeErr {
    /// Dictionary cannot use the flat path (`u32` offset overflow);
    /// fall back to legacy `VarBinView` decoding.
    FallbackToDefault,
    /// Corrupt or unreadable front-coded Vortex stream error.
    Vortex(vortex::error::VortexError),
}

/// Decodes front-coded UTF-8/binary dictionary `values` (all-valid or nullable)
/// directly into contiguous [`FlatDict`] buffers plus an optional compact
/// validity bitmask in a single direct pass without intermediate
/// `VarBinViewArray` staging copies for `VarBin` or `VarBinView` inputs.
///
/// NULL entries occupy zero payload bytes (`offsets[i] == offsets[i + 1]`),
/// reset the front-coded prefix state (`prev_len = 0`) to match Vortex's
/// default decoder, never set `empty_code`, and force `is_sorted = false`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
fn build_flat_dict_parts_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FlatDict, Option<vortex::buffer::BitBuffer>), FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let source = if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
        borrowed
    } else {
        immutable_file_cache.record_staged_varbinview_copy();
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        let buffers = vbv
            .data_buffers()
            .iter()
            .map(|handle| handle.as_host().clone())
            .collect();
        FrontCodedEncodedSource::VarBinView { vbv, buffers }
    };
    let n = source.len();
    let owned_mask;
    let mask = if let Some(m) = precomputed_validity {
        m
    } else {
        owned_mask = source
            .validity_mask(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        &owned_mask
    };
    let all_valid = mask.all_true();
    let estimated_bytes = if let Some(est) = precomputed_payload_bytes {
        est
    } else {
        immutable_file_cache.record_prefix_scan();
        estimate_front_coded_expanded_payload_bytes(&source, mask).unwrap_or(n.saturating_mul(16))
    };
    if u32::try_from(estimated_bytes).is_err() {
        return Err(FrontCodedDecodeErr::FallbackToDefault);
    }

    let mut offsets = Vec::with_capacity(n.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::with_capacity(estimated_bytes);
    let mut prev_start = 0_usize;
    let mut prev_end = 0_usize;
    let mut is_sorted = all_valid;
    let mut empty_code = None;

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            let cur_end = bytes.len();
            offsets
                .push(u32::try_from(cur_end).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
            prev_start = cur_end;
            prev_end = cur_end;
            continue;
        }
        let encoded = source.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let cur_start = bytes.len();
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            bytes.extend_from_slice(encoded);
        } else {
            let prev_len = prev_end.saturating_sub(prev_start);
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            bytes.extend_from_within(prev_start..prev_start + shared);
            bytes.extend_from_slice(suffix);
        }
        let cur_end = bytes.len();
        if idx > 0 && is_sorted && bytes[prev_start..prev_end] >= bytes[cur_start..cur_end] {
            is_sorted = false;
        }
        if cur_start == cur_end && empty_code.is_none() {
            empty_code = u32::try_from(idx).ok();
        }
        offsets.push(u32::try_from(cur_end).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
        prev_start = cur_start;
        prev_end = cur_end;
    }

    let is_binary = source.is_binary();
    drop(source);

    let payload_bytes_written = bytes.len();
    let offset_bytes_written = offsets.len().saturating_mul(std::mem::size_of::<u32>());
    immutable_file_cache.record_direct_decode_bytes(payload_bytes_written, offset_bytes_written);

    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(offsets),
        bytes,
        is_sorted,
        empty_code,
        is_binary,
    };
    let validity = (!all_valid).then(|| mask.to_bit_buffer());
    Ok((flat, validity))
}

/// Maximum number of decoded `<= 32`-entry restart blocks retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded memo before FIFO eviction.
const MAX_MEMOIZED_RESTART_BLOCKS: usize = 256;

/// Maximum cumulative payload and offset bytes retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded restart-block memo.
const MAX_MEMOIZED_RESTART_BLOCK_BYTES: usize = 2 << 20;

/// Compact decoded representation of one `<= 32`-entry front-coded restart
/// block retained in [`RestartBlockMemo`] so repeated and sibling-entry lookups
/// avoid re-executing compressed `OnPair`/`Pco` arrays.
#[derive(Debug)]
struct DecodedRestartBlock {
    /// Contiguous reconstructed bytes for all valid entries in this block.
    bytes: Box<[u8]>,
    /// Prefix offsets (`len == block_len + 1`) indexing into `bytes`.
    offsets: Box<[u32]>,
    /// Bitmask of valid (non-NULL) entries within this `<= 32`-entry block.
    valid_mask: u32,
    /// Exact per-block heap bytes charged for this block (`payload + offsets +
    /// struct + Arc strong/weak header`), independent of collection capacity.
    block_bytes: usize,
}

impl DecodedRestartBlock {
    /// Returns the reconstructed byte slice for entry `offset_in_block`, or
    /// `None` if that entry is NULL or out of bounds.
    #[inline]
    fn entry(&self, offset_in_block: usize) -> Option<&[u8]> {
        if offset_in_block >= 32 || (self.valid_mask & (1_u32 << offset_in_block)) == 0 {
            return None;
        }
        let start = *self.offsets.get(offset_in_block)? as usize;
        let end = *self.offsets.get(offset_in_block + 1)? as usize;
        self.bytes.get(start..end)
    }

    /// Computes the exact per-block heap footprint in bytes for a memoized
    /// restart block with `payload_bytes` reconstructed bytes and `block_len`
    /// entries (`payload + offsets + struct + Arc` strong/weak header).
    #[inline]
    fn block_bytes_for(payload_bytes: usize, block_len: usize) -> usize {
        let offsets_bytes = block_len
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<u32>());
        let arc_header_bytes = 2_usize.saturating_mul(std::mem::size_of::<usize>());
        payload_bytes
            .saturating_add(offsets_bytes)
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(arc_header_bytes)
    }
}

/// Bounded, durably governed FIFO memo of decoded `<= 32`-entry restart blocks
/// for one [`CachedFrontCodedFingerprintsEntry`], tracking per-block bytes,
/// in-flight concurrent reservations, and actual `HashMap`/`VecDeque` capacity
/// separately and releasing all charged bytes on drop.
#[derive(Debug, Default)]
struct RestartBlockMemo {
    /// Decoded blocks keyed by restart-block index (`code / FRONT_CODE_BLOCK_SIZE`).
    blocks: HashMap<u32, Arc<DecodedRestartBlock>>,
    /// Insertion order for bounded FIFO eviction.
    order: std::collections::VecDeque<u32>,
    /// Cumulative per-block heap bytes currently retained across `blocks`.
    total_block_bytes: usize,
    /// Number of in-flight concurrent misses holding pre-reserved memo slots.
    pending_slots: usize,
    /// Cumulative per-block heap bytes reserved by in-flight concurrent misses.
    pending_bytes: usize,
    /// Durable query-execution memory reservation tracking exact retained
    /// `total_block_bytes + pending_bytes + collection_bytes()` until drop.
    reservation: Option<MemoryReservation>,
}

impl RestartBlockMemo {
    /// Creates an empty [`RestartBlockMemo`] backed by optional durable
    /// `reservation`.
    fn with_reservation(reservation: Option<MemoryReservation>) -> Self {
        Self {
            blocks: HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_block_bytes: 0,
            pending_slots: 0,
            pending_bytes: 0,
            reservation,
        }
    }

    /// Computes conservative power-of-two bucket count for a `hashbrown` map
    /// with reported capacity `cap`.
    #[inline]
    fn hash_map_buckets(cap: usize) -> usize {
        if cap == 0 {
            0
        } else if cap <= 3 {
            4
        } else if cap <= 7 {
            8
        } else {
            cap.saturating_mul(8).div_ceil(7).next_power_of_two()
        }
    }

    /// Computes conservative backing bytes for `buckets` `hashbrown` slots plus
    /// control bytes and SIMD group padding.
    #[inline]
    fn hash_map_bytes_for_buckets(buckets: usize) -> usize {
        if buckets == 0 {
            0
        } else {
            buckets
                .saturating_mul(std::mem::size_of::<(u32, Arc<DecodedRestartBlock>)>() + 1)
                .saturating_add(16)
        }
    }

    /// Returns the exact conservative heap bytes currently allocated by the
    /// `HashMap` bucket table (with control bytes) and `VecDeque` backing
    /// buffer.
    #[inline]
    fn collection_bytes(&self) -> usize {
        Self::hash_map_bytes_for_buckets(Self::hash_map_buckets(self.blocks.capacity()))
            .saturating_add(
                self.order
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            )
    }

    /// Returns the exact total durable bytes currently tracked by this memo
    /// (`total_block_bytes + pending_bytes + collection_bytes()`).
    #[inline]
    fn total_charged_bytes(&self) -> usize {
        self.total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(self.collection_bytes())
    }

    /// Attempts to grow or shrink [`Self::reservation`] to `target_bytes`.
    fn try_sync_reservation(&mut self, target_bytes: usize) -> bool {
        let Some(res) = self.reservation.as_mut() else {
            return true;
        };
        let current = res.size();
        if target_bytes > current {
            res.try_grow(target_bytes - current).is_ok()
        } else {
            if current > target_bytes {
                res.shrink(current - target_bytes);
            }
            true
        }
    }

    /// Shrinks [`Self::reservation`] down to [`Self::total_charged_bytes`] when
    /// the current reservation exceeds actual retained + pending + collection
    /// bytes. Never ignores a growth failure.
    fn shrink_reservation_to_exact(&mut self) {
        let target = self.total_charged_bytes();
        if let Some(res) = self.reservation.as_mut() {
            let current = res.size();
            if current > target {
                res.shrink(current - target);
            }
        }
    }

    /// Looks up a previously decoded restart block by `block_idx`.
    #[inline]
    fn get(&self, block_idx: u32) -> Option<Arc<DecodedRestartBlock>> {
        self.blocks.get(&block_idx).map(Arc::clone)
    }

    /// Pre-reserves `block_bytes` (plus conservative next power-of-two
    /// `hashbrown` bucket-table and `VecDeque` capacity growth) in
    /// [`Self::reservation`] BEFORE allocating memoized block buffers, counting
    /// in-flight `pending_slots` and `pending_bytes` against
    /// [`MAX_MEMOIZED_RESTART_BLOCKS`] and
    /// [`MAX_MEMOIZED_RESTART_BLOCK_BYTES`] and evicting oldest FIFO entries
    /// (shrinking only evicted per-block bytes while keeping allocated
    /// collection capacity charged).
    fn try_reserve_for_insert(&mut self, block_idx: u32, block_bytes: usize) -> bool {
        if self.blocks.contains_key(&block_idx) || block_bytes > MAX_MEMOIZED_RESTART_BLOCK_BYTES {
            return false;
        }
        while self.blocks.len().saturating_add(self.pending_slots) >= MAX_MEMOIZED_RESTART_BLOCKS
            || self
                .total_block_bytes
                .saturating_add(self.pending_bytes)
                .saturating_add(block_bytes)
                > MAX_MEMOIZED_RESTART_BLOCK_BYTES
        {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.blocks.remove(&evict_key) {
                self.total_block_bytes = self.total_block_bytes.saturating_sub(evicted.block_bytes);
            }
        }
        if self.blocks.len().saturating_add(self.pending_slots) >= MAX_MEMOIZED_RESTART_BLOCKS
            || self
                .total_block_bytes
                .saturating_add(self.pending_bytes)
                .saturating_add(block_bytes)
                > MAX_MEMOIZED_RESTART_BLOCK_BYTES
        {
            self.shrink_reservation_to_exact();
            return false;
        }

        let needed_entries = self
            .blocks
            .len()
            .saturating_add(self.pending_slots)
            .saturating_add(1);
        let cur_buckets = Self::hash_map_buckets(self.blocks.capacity());
        let projected_buckets = if needed_entries > self.blocks.capacity() {
            cur_buckets
                .saturating_mul(2)
                .max(8)
                .max(Self::hash_map_buckets(needed_entries))
        } else {
            cur_buckets
        };
        let projected_fifo_cap = if needed_entries > self.order.capacity() {
            self.order
                .capacity()
                .saturating_mul(2)
                .max(4)
                .max(needed_entries.next_power_of_two())
        } else {
            self.order.capacity()
        };
        let projected_collection_bytes = Self::hash_map_bytes_for_buckets(projected_buckets)
            .saturating_add(projected_fifo_cap.saturating_mul(std::mem::size_of::<u32>()));
        let target_bytes = self
            .total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(block_bytes)
            .saturating_add(projected_collection_bytes);

        if !self.try_sync_reservation(target_bytes) {
            self.shrink_reservation_to_exact();
            return false;
        }
        let extra_map = needed_entries.saturating_sub(self.blocks.len());
        let extra_fifo = needed_entries.saturating_sub(self.order.len());
        if self.blocks.try_reserve(extra_map).is_err()
            || self.order.try_reserve(extra_fifo).is_err()
        {
            self.shrink_reservation_to_exact();
            return false;
        }
        let exact_after_reserve = self
            .total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(block_bytes)
            .saturating_add(self.collection_bytes());
        if !self.try_sync_reservation(exact_after_reserve) {
            self.shrink_reservation_to_exact();
            return false;
        }
        self.pending_slots = self.pending_slots.saturating_add(1);
        self.pending_bytes = self.pending_bytes.saturating_add(block_bytes);
        true
    }

    /// Releases `block_bytes` previously reserved via
    /// [`Self::try_reserve_for_insert`] when block reconstruction fails or is
    /// aborted before [`Self::commit_reserved`].
    fn release_uninserted(&mut self, block_bytes: usize) {
        self.pending_slots = self.pending_slots.saturating_sub(1);
        self.pending_bytes = self.pending_bytes.saturating_sub(block_bytes);
        self.shrink_reservation_to_exact();
    }

    /// Commits a block whose `block.block_bytes` were previously reserved via
    /// [`Self::try_reserve_for_insert`]. If another thread inserted `block_idx`
    /// concurrently, releases the duplicate block bytes while preserving exact
    /// collection capacity accounting.
    fn commit_reserved(&mut self, block_idx: u32, block: Arc<DecodedRestartBlock>) {
        self.pending_slots = self.pending_slots.saturating_sub(1);
        self.pending_bytes = self.pending_bytes.saturating_sub(block.block_bytes);
        if !self.blocks.contains_key(&block_idx)
            && self.blocks.len() < self.blocks.capacity()
            && self.order.len() < self.order.capacity()
        {
            self.total_block_bytes = self.total_block_bytes.saturating_add(block.block_bytes);
            self.blocks.insert(block_idx, block);
            self.order.push_back(block_idx);
        }
        self.shrink_reservation_to_exact();
    }
}

/// RAII guard for one in-flight [`RestartBlockMemo`] reservation, ensuring
/// `pending_slots`, `pending_bytes`, and [`MemoryReservation`] are always
/// released on early return or error if [`Self::commit`] is not called.
struct PendingRestartBlockGuard<'a> {
    /// Owning memo mutex.
    memo: &'a std::sync::Mutex<RestartBlockMemo>,
    /// Reserved per-block bytes for this in-flight miss.
    block_bytes: usize,
    /// Whether ownership was transferred via [`Self::commit`].
    committed: bool,
}

impl<'a> PendingRestartBlockGuard<'a> {
    /// Attempts to pre-reserve `block_bytes` for `block_idx` and returns a
    /// guard that commits or releases the reservation automatically.
    fn try_reserve(
        memo: &'a std::sync::Mutex<RestartBlockMemo>,
        block_idx: u32,
        block_bytes: usize,
    ) -> Option<Self> {
        let reserved = memo
            .lock()
            .is_ok_and(|mut guard| guard.try_reserve_for_insert(block_idx, block_bytes));
        reserved.then(|| Self {
            memo,
            block_bytes,
            committed: false,
        })
    }

    /// Returns the per-block bytes reserved by this guard.
    #[inline]
    fn block_bytes(&self) -> usize {
        self.block_bytes
    }

    /// Commits `block` under `block_idx` and disarms drop release.
    fn commit(mut self, block_idx: u32, block: Arc<DecodedRestartBlock>) {
        self.committed = true;
        if let Ok(mut guard) = self.memo.lock() {
            guard.commit_reserved(block_idx, block);
        }
    }
}

impl Drop for PendingRestartBlockGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut guard) = self.memo.lock()
        {
            guard.release_uninserted(self.block_bytes);
        }
    }
}

/// Retained compact front-coded dictionary fingerprint entry pairing an exact
/// 16-byte-per-code [`DictFingerprintTable`], the lightweight front-coded
/// source handle for deferred single-block exact-byte resolution, a bounded
/// restart-block memo for repeated/sibling compressed lookups, and the
/// query-execution [`MemoryReservation`] kept alive until the last borrower
/// drops.
#[derive(Debug)]
pub(crate) struct CachedFrontCodedFingerprintsEntry {
    /// Compact 16-byte-per-code 128-bit fingerprint table shared zero-copy
    /// across warm cross-query hits.
    pub(crate) table: Arc<DictFingerprintTable>,
    /// Original front-coded source array retained for O(1) single-block
    /// deferred exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is the empty string `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""` when a dictionary
    /// contains duplicate empty entries (`None` in all deduplicated dicts).
    extra_empty_codes: Option<Arc<[u32]>>,
    /// Bounded FIFO memo of decoded `<= 32`-entry restart blocks for compressed
    /// (`OnPair`/`Pco`) sources so repeated candidate and sibling lookups avoid
    /// re-decompressing the same restart block.
    block_memo: std::sync::Mutex<RestartBlockMemo>,
    /// Query-execution memory pool used to govern lazy restart-block decode and
    /// streamed entry-visit scratch buffers.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Query-execution memory reservation held for the exact lifetime of this
    /// retained entry (`16 B/code` table + validity + defined struct/map overhead).
    _reservation: Option<MemoryReservation>,
    /// Optional handle pinning the cross-query [`ResidentFrontCodedFingerprints`]
    /// entry (and its [`MetadataReservation`]) alive while any warm borrower
    /// still references `table` or `raw_encoded`, even after cache eviction.
    _resident: Option<Arc<ResidentFrontCodedFingerprints>>,
    /// Test-only counter of deferred restart-block decodes performed via
    /// [`Self::resolve_entry_bytes_into`].
    #[cfg(test)]
    resolve_block_calls: std::sync::atomic::AtomicUsize,
    /// Test-only cumulative count of compressed dictionary views materialized
    /// across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(test)]
    decoded_compressed_views: std::sync::atomic::AtomicUsize,
    /// Test-only high-water mark of compressed dictionary views materialized in
    /// any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(test)]
    max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize,
    /// Test-only counter of entries visited via [`Self::visit_entries_streamed`].
    #[cfg(test)]
    streamed_entries_visited: std::sync::atomic::AtomicUsize,
}

impl CachedFrontCodedFingerprintsEntry {
    /// Constructs an unreserved [`CachedFrontCodedFingerprintsEntry`] from a
    /// custom [`DictFingerprintTable`] and front-coded source array for
    /// collision-separation unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(
        table: DictFingerprintTable,
        raw_encoded: vortex::array::ArrayRef,
    ) -> Self {
        Self {
            table: Arc::new(table),
            raw_encoded,
            empty_code: None,
            extra_empty_codes: None,
            block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
            pool: None,
            _reservation: None,
            _resident: None,
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Attaches a [`MemoryPool`] to a test [`CachedFrontCodedFingerprintsEntry`]
    /// so lazy resolution and streamed traversal tests can assert memory-pool
    /// refusal before allocation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_pool_for_test(mut self, pool: Arc<dyn MemoryPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Returns the number of entries visited via [`Self::visit_entries_streamed`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn streamed_entries_visited(&self) -> usize {
        self.streamed_entries_visited
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns `true` when `code` is a valid empty-string (`""`) dictionary entry.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty_code(&self, code: u32) -> bool {
        if self.empty_code == Some(code) {
            return true;
        }
        self.extra_empty_codes
            .as_deref()
            .is_some_and(|extra| extra.contains(&code))
    }

    /// Returns the unique empty-string code when the dictionary contains
    /// strictly one empty entry, enabling O(1) register comparison on hot loops.
    #[inline]
    #[must_use]
    pub(crate) fn unique_empty_code(&self) -> Option<u32> {
        if self.extra_empty_codes.is_none() {
            self.empty_code
        } else {
            None
        }
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` using
    /// the shared Oracle [`VortexSession`] and invokes `f` with the resolved
    /// `Option<&[u8]>` while the scratch reservation remains live, decoding
    /// only the enclosing `<= 32`-entry restart block without expanding the
    /// full dictionary.
    ///
    /// Governs transient decode and scratch growth (using the exact `old + next`
    /// peak already computed by [`Self::resolve_entry_bytes_into`]) against
    /// `self.pool` when bound, and drops the scratch buffer BEFORE releasing
    /// its memory reservation.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the memory pool refuses scratch growth or if
    /// the front-coded restart block cannot be decoded.
    pub(crate) fn with_resolved_entry_bytes<R>(
        &self,
        code: u32,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> VortexResult<R> {
        use vortex::array::VortexSessionExecute as _;
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let mut scratch_res = self.pool.as_ref().map(|pool| {
            MemoryConsumer::new("bifrost-vortex-front-coded-lazy-resolve").register(pool)
        });
        let mut out = Vec::<u8>::new();
        let mut admit = |peak_bytes: usize| -> VortexResult<()> {
            if let Some(ref mut res) = scratch_res {
                if peak_bytes > res.size() {
                    res.try_grow(peak_bytes.saturating_sub(res.size())).map_err(|err| {
                        vortex::error::vortex_err!(
                            "query memory pool exhausted growing lazy front-coded resolve scratch: {err}"
                        )
                    })?;
                } else if peak_bytes < res.size() {
                    res.shrink(res.size().saturating_sub(peak_bytes));
                }
            }
            Ok(())
        };
        let valid = self.resolve_entry_bytes_into(code, &mut out, &mut exec_ctx, &mut admit)?;
        let result = f(valid.then_some(out.as_slice()));
        drop(out);
        drop(scratch_res);
        Ok(result)
    }

    /// Streams every entry `(code, Option<&[u8]>)` of this front-coded
    /// dictionary in a single pass using one `O(max_entry_len)` rolling buffer
    /// governed by `pool` (or `self.pool`), with full `old + next` reallocation
    /// overlap admission and zero full `FlatDict` expansion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
    /// [`DataFusionError::Execution`] on cooperative cancellation,
    /// [`DataFusionError::External`] on corrupt front-coded data, or propagates
    /// any error returned by `f`.
    pub(crate) fn visit_entries_streamed(
        &self,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: Option<&CancellationToken>,
        mut f: impl FnMut(u32, Option<&[u8]>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let active_pool = pool.or(self.pool.as_ref());
        let n = self.raw_encoded.len();
        let mut staging_res = active_pool
            .map(|p| MemoryConsumer::new("bifrost-vortex-front-coded-stream-staging").register(p));
        let source = if let Some(borrowed) =
            FrontCodedEncodedSource::try_borrow(&self.raw_encoded, &mut exec_ctx)
        {
            borrowed
        } else {
            let staging_est = usize::try_from(self.raw_encoded.nbytes())
                .unwrap_or(0)
                .max(n.saturating_mul(std::mem::size_of::<u128>()));
            if let Some(ref mut res) = staging_res {
                res.try_grow(staging_est)?;
            }
            let vbv = self
                .raw_encoded
                .clone()
                .execute::<VarBinViewArray>(&mut exec_ctx)
                .map_err(|err| DataFusionError::External(Box::new(err)))?;
            let buffers = vbv
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            FrontCodedEncodedSource::VarBinView { vbv, buffers }
        };

        let initial_cap = 128_usize;
        let mut rolling_res = active_pool
            .map(|p| MemoryConsumer::new("bifrost-vortex-front-coded-stream-rolling").register(p));
        if let Some(ref mut res) = rolling_res {
            res.try_grow(initial_cap)?;
        }
        let mut rolling_buf: Vec<u8> = Vec::new();
        if rolling_buf.try_reserve_exact(initial_cap).is_err() {
            return Err(DataFusionError::ResourcesExhausted(
                "allocator refused front-coded streamed rolling buffer".to_owned(),
            ));
        }
        let mut reserved_cap = rolling_buf.capacity();
        if let Some(ref mut res) = rolling_res
            && reserved_cap > res.size()
        {
            res.try_grow(reserved_cap - res.size())?;
        }
        let all_valid = self.table.validity.is_none();

        for idx in 0..n {
            if idx.trailing_zeros() >= 10 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let code = u32::try_from(idx).expect("dictionary code fits in u32");
            #[cfg(test)]
            {
                self.streamed_entries_visited
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if !all_valid && !self.table.is_valid(code) {
                rolling_buf.clear();
                f(code, None)?;
                continue;
            }
            let encoded = source.encoded_slice(idx).ok_or_else(|| {
                DataFusionError::External(Box::new(vortex::error::vortex_err!(
                    "corrupt front-coded dictionary entry at index {idx}"
                )))
            })?;
            let (shared, suffix) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                (0_usize, encoded)
            } else {
                parse_front_coded_prefix(encoded, idx, rolling_buf.len())
                    .map_err(|err| DataFusionError::External(Box::new(err)))?
            };
            let needed_len = shared.saturating_add(suffix.len());
            if needed_len > reserved_cap {
                let next_cap = needed_len.next_power_of_two();
                if let Some(ref mut res) = rolling_res {
                    res.try_grow(next_cap)?;
                }
                if rolling_buf
                    .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
                    .is_err()
                {
                    if let Some(ref mut res) = rolling_res {
                        res.shrink(next_cap.min(res.size()));
                    }
                    return Err(DataFusionError::ResourcesExhausted(
                        "allocator refused growing front-coded streamed rolling buffer".to_owned(),
                    ));
                }
                let old_cap = reserved_cap;
                reserved_cap = rolling_buf.capacity();
                if let Some(ref mut res) = rolling_res {
                    res.shrink(old_cap.min(res.size()));
                    let extra = reserved_cap.saturating_sub(next_cap);
                    if extra > 0 {
                        res.try_grow(extra)?;
                    }
                }
            }
            rolling_buf.truncate(shared);
            rolling_buf.extend_from_slice(suffix);
            f(code, Some(rolling_buf.as_slice()))?;
        }
        drop(rolling_buf);
        drop(rolling_res);
        drop(source);
        drop(staging_res);
        Ok(())
    }

    /// Returns the number of deferred restart-block decodes performed on this
    /// entry via [`Self::resolve_entry_bytes_into`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resolve_block_calls(&self) -> usize {
        self.resolve_block_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the cumulative number of compressed dictionary views
    /// materialized across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn decoded_compressed_views(&self) -> usize {
        self.decoded_compressed_views
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the maximum number of compressed dictionary views materialized
    /// in any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_decoded_compressed_views_per_call(&self) -> usize {
        self.max_decoded_compressed_views_per_call
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the durable bytes currently charged and retained in this entry's
    /// restart-block memo.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn memo_charged_bytes(&self) -> usize {
        self.block_memo
            .lock()
            .map_or(0, |memo| memo.total_charged_bytes())
    }

    /// Resets the deferred restart-block decode counters to zero for tests.
    #[cfg(test)]
    pub(crate) fn reset_resolve_block_calls(&self) {
        self.resolve_block_calls
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.decoded_compressed_views
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.max_decoded_compressed_views_per_call
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` into
    /// caller-owned reusable scratch buffer `out` by decoding ONLY its
    /// enclosing `<= 32`-entry front-coded restart block without expanding the
    /// full dictionary.
    ///
    /// For compressed (non-borrowed) encodings such as `OnPair` with `Pco`
    /// children, checks the bounded, durably governed per-entry restart-block
    /// memo first; on a miss, admits transient view storage through
    /// `admit_scratch` BEFORE decode allocation, slices `raw_encoded` to the
    /// full enclosing `<= 32`-entry restart block `[block_start..block_full_end)`
    /// BEFORE canonicalizing to `VarBinViewArray`, and pre-reserves durable
    /// memo bytes (payload, offsets, and map/FIFO overhead) in the entry's
    /// `MemoryReservation` BEFORE allocating memoized block buffers. Calls
    /// `admit_scratch(needed_len)` BEFORE growing `out` via `try_reserve_exact`.
    /// Returns `Ok(true)` if `code` is valid, or `Ok(false)` if `code` is NULL
    /// or out of bounds.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `admit_scratch` rejects transient decode or
    /// scratch growth, or if the front-coded restart block cannot be decoded.
    pub(crate) fn resolve_entry_bytes_into(
        &self,
        code: u32,
        out: &mut Vec<u8>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<bool> {
        use vortex::array::arrays::VarBinViewArray;
        use vortex::array::arrays::varbinview::BinaryView;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        out.clear();
        let Ok(target_idx) = usize::try_from(code) else {
            return Ok(false);
        };
        if !self.table.is_valid(code) || target_idx >= self.raw_encoded.len() {
            return Ok(false);
        }
        #[cfg(test)]
        {
            self.resolve_block_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let block_start = block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        let offset_in_block = target_idx - block_start;
        if let Ok(block_idx) = u32::try_from(block_idx_usize) {
            let cached_block = self
                .block_memo
                .lock()
                .ok()
                .and_then(|memo| memo.get(block_idx));
            if let Some(block) = cached_block {
                let Some(entry) = block.entry(offset_in_block) else {
                    return Ok(false);
                };
                if entry.len() > out.capacity() {
                    let peak_bytes = out.capacity().saturating_add(entry.len());
                    admit_scratch(peak_bytes)?;
                    out.try_reserve_exact(entry.len()).map_err(|err| {
                        vortex::error::vortex_err!(
                            "failed to reserve exact front-coded block scratch: {err}"
                        )
                    })?;
                }
                out.extend_from_slice(entry);
                return Ok(true);
            }
        }
        let block_end = target_idx + 1;
        let block_full_end = block_start
            .saturating_add(FRONT_CODE_BLOCK_SIZE)
            .min(self.raw_encoded.len());
        let mut transient_decode_bytes = 0_usize;
        let (source, slice_offset, decode_end, is_compressed) = if let Some(borrowed) =
            FrontCodedEncodedSource::try_borrow(&self.raw_encoded, exec_ctx)
        {
            (borrowed, 0_usize, block_end, false)
        } else {
            // Admit transient view-array storage BEFORE slicing/decompressing the
            // enclosing `<= 32`-entry restart block so a refused pool never runs
            // compressed decode allocations.
            let block_len = block_full_end - block_start;
            transient_decode_bytes = block_len.saturating_mul(std::mem::size_of::<BinaryView>());
            admit_scratch(out.capacity().saturating_add(transient_decode_bytes))?;
            let sliced = self.raw_encoded.slice(block_start..block_full_end)?;
            let vbv = sliced.execute::<VarBinViewArray>(exec_ctx)?;
            #[cfg(test)]
            {
                let view_count = vbv.len();
                self.decoded_compressed_views
                    .fetch_add(view_count, std::sync::atomic::Ordering::Relaxed);
                self.max_decoded_compressed_views_per_call
                    .fetch_max(view_count, std::sync::atomic::Ordering::Relaxed);
            }
            let buffers = vbv
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            (
                FrontCodedEncodedSource::VarBinView { vbv, buffers },
                block_start,
                block_full_end,
                true,
            )
        };
        let mut memo_block: Option<DecodedRestartBlock> = None;
        let mut pending_memo_guard: Option<PendingRestartBlockGuard<'_>> = None;
        let decode_result = (|| -> VortexResult<bool> {
            let mask = source.validity_mask(exec_ctx)?;
            let all_valid = mask.all_true();
            if !is_compressed {
                for idx in block_start..decode_end {
                    let local_idx = idx - slice_offset;
                    if !all_valid && !mask.value(local_idx) {
                        out.clear();
                        continue;
                    }
                    let encoded = source.encoded_slice(local_idx).ok_or_else(|| {
                        vortex::error::vortex_err!(
                            "corrupt front-coded dictionary entry at index {idx}"
                        )
                    })?;
                    if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        let needed_len = encoded.len();
                        out.clear();
                        if needed_len > out.capacity() {
                            let peak_bytes = out.capacity().saturating_add(needed_len);
                            admit_scratch(peak_bytes)?;
                            out.try_reserve_exact(needed_len).map_err(|err| {
                                vortex::error::vortex_err!(
                                    "failed to reserve exact front-coded block scratch: {err}"
                                )
                            })?;
                        }
                        out.extend_from_slice(encoded);
                    } else {
                        let (shared, suffix) = parse_front_coded_prefix(encoded, idx, out.len())?;
                        let needed_len = shared.saturating_add(suffix.len());
                        if needed_len > out.capacity() {
                            let peak_bytes = out.capacity().saturating_add(needed_len);
                            admit_scratch(peak_bytes)?;
                            out.try_reserve_exact(needed_len.saturating_sub(out.len()))
                                .map_err(|err| {
                                    vortex::error::vortex_err!(
                                        "failed to reserve exact front-coded block scratch: {err}"
                                    )
                                })?;
                        }
                        out.truncate(shared);
                        out.extend_from_slice(suffix);
                    }
                }
                return Ok(true);
            }

            // Compressed path: compute exact reconstructed payload size across
            // the `<= 32`-entry restart block and durably pre-reserve memo
            // storage (per-block payload + offsets + Arc header + collection
            // capacity) via a RAII pending guard BEFORE allocating memoized
            // block buffers.
            let block_len = decode_end - block_start;
            let mut exact_payload_bytes = 0_usize;
            let mut scan_prev_len = 0_usize;
            let mut can_memo = block_len <= 32 && u32::try_from(block_idx_usize).is_ok();
            if can_memo {
                for idx in block_start..decode_end {
                    let local_idx = idx - slice_offset;
                    if !all_valid && !mask.value(local_idx) {
                        scan_prev_len = 0;
                        continue;
                    }
                    let Some(encoded) = source.encoded_slice(local_idx) else {
                        can_memo = false;
                        break;
                    };
                    let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        encoded.len()
                    } else if let Ok((shared, suffix)) =
                        parse_front_coded_prefix(encoded, idx, scan_prev_len)
                    {
                        shared.saturating_add(suffix.len())
                    } else {
                        can_memo = false;
                        break;
                    };
                    exact_payload_bytes = exact_payload_bytes.saturating_add(cur_len);
                    scan_prev_len = cur_len;
                }
                if u32::try_from(exact_payload_bytes).is_err() {
                    can_memo = false;
                }
            }

            if can_memo && let Ok(block_idx) = u32::try_from(block_idx_usize) {
                let candidate_block_bytes =
                    DecodedRestartBlock::block_bytes_for(exact_payload_bytes, block_len);
                pending_memo_guard = PendingRestartBlockGuard::try_reserve(
                    &self.block_memo,
                    block_idx,
                    candidate_block_bytes,
                );
            }
            let memo_ok = pending_memo_guard.is_some();

            let mut block_bytes = if memo_ok {
                Vec::with_capacity(exact_payload_bytes)
            } else {
                Vec::new()
            };
            let mut block_offsets = if memo_ok {
                let mut v = Vec::with_capacity(block_len.saturating_add(1));
                v.push(0_u32);
                v
            } else {
                Vec::new()
            };
            let mut valid_mask = 0_u32;
            let mut prev_start = 0_usize;
            let mut prev_end = 0_usize;
            let mut target_valid = false;

            for idx in block_start..decode_end {
                let local_idx = idx - slice_offset;
                if idx > target_idx && !memo_ok {
                    break;
                }
                if !all_valid && !mask.value(local_idx) {
                    if idx <= target_idx {
                        out.clear();
                    }
                    if memo_ok {
                        let cur_end = block_bytes.len();
                        block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                        prev_start = cur_end;
                        prev_end = cur_end;
                    }
                    continue;
                }
                let encoded = source.encoded_slice(local_idx).ok_or_else(|| {
                    vortex::error::vortex_err!(
                        "corrupt front-coded dictionary entry at index {idx}"
                    )
                })?;

                if idx <= target_idx {
                    if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        let needed_len = encoded.len();
                        out.clear();
                        if needed_len > out.capacity() {
                            let peak_bytes = out
                                .capacity()
                                .saturating_add(needed_len)
                                .saturating_add(transient_decode_bytes);
                            admit_scratch(peak_bytes)?;
                            out.try_reserve_exact(needed_len).map_err(|err| {
                                vortex::error::vortex_err!(
                                    "failed to reserve exact front-coded block scratch: {err}"
                                )
                            })?;
                        }
                        out.extend_from_slice(encoded);
                    } else {
                        let (shared, suffix) = parse_front_coded_prefix(encoded, idx, out.len())?;
                        let needed_len = shared.saturating_add(suffix.len());
                        if needed_len > out.capacity() {
                            let peak_bytes = out
                                .capacity()
                                .saturating_add(needed_len)
                                .saturating_add(transient_decode_bytes);
                            admit_scratch(peak_bytes)?;
                            out.try_reserve_exact(needed_len.saturating_sub(out.len()))
                                .map_err(|err| {
                                    vortex::error::vortex_err!(
                                        "failed to reserve exact front-coded block scratch: {err}"
                                    )
                                })?;
                        }
                        out.truncate(shared);
                        out.extend_from_slice(suffix);
                    }
                    if idx == target_idx {
                        target_valid = true;
                    }
                    if memo_ok {
                        let cur_start = block_bytes.len();
                        block_bytes.extend_from_slice(out);
                        let cur_end = block_bytes.len();
                        block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                        valid_mask |= 1_u32 << local_idx;
                        prev_start = cur_start;
                        prev_end = cur_end;
                    }
                } else if memo_ok {
                    let cur_start = block_bytes.len();
                    let prev_len = prev_end.saturating_sub(prev_start);
                    let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)?;
                    block_bytes.extend_from_within(prev_start..prev_start + shared);
                    block_bytes.extend_from_slice(suffix);
                    let cur_end = block_bytes.len();
                    block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                    valid_mask |= 1_u32 << local_idx;
                    prev_start = cur_start;
                    prev_end = cur_end;
                }
            }

            if let Some(guard) = pending_memo_guard.as_ref()
                && block_offsets.len() == block_len + 1
            {
                memo_block = Some(DecodedRestartBlock {
                    bytes: block_bytes.into_boxed_slice(),
                    offsets: block_offsets.into_boxed_slice(),
                    valid_mask,
                    block_bytes: guard.block_bytes(),
                });
            }
            Ok(target_valid)
        })();
        drop(source);
        if transient_decode_bytes > 0 {
            let _ = admit_scratch(out.capacity());
        }
        if let (Ok(true), Some(block), Some(guard), Ok(block_idx)) = (
            &decode_result,
            memo_block,
            pending_memo_guard.take(),
            u32::try_from(block_idx_usize),
        ) {
            guard.commit(block_idx, Arc::new(block));
        }
        drop(pending_memo_guard);
        decode_result
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` by
    /// decoding ONLY its enclosing 32-entry front-coded restart block without
    /// expanding the full dictionary.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the front-coded block cannot be decoded.
    #[cfg(test)]
    pub(crate) fn resolve_entry_bytes(
        &self,
        code: u32,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        if self.resolve_entry_bytes_into(code, &mut buf, exec_ctx, &mut |_| Ok(()))? {
            Ok(Some(buf))
        } else {
            Ok(None)
        }
    }
}

/// Independent secondary 64-bit seed paired with
/// [`crate::oracle::fused::keys::strings::BYTE_HASHER_SEED`] to form 128-bit
/// dictionary fingerprints (`16 bytes/code`) whose `lo` word (`fp[0]`) matches
/// the canonical partition hash domain across `FlatDict`, `NullableFlatDict`,
/// `VarBinView`, and Arrow fallback dictionaries.
const DICT_FP128_SECONDARY_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Computes the canonical single-pass 128-bit fingerprint (`[lo, hi]`) for one
/// dictionary entry's UTF-8/binary bytes, where `lo` (`fp[0]`) is identical to
/// `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` so equal strings always land
/// in the same radix partition across all dictionary representations.
#[inline]
#[must_use]
pub(crate) fn fp128_bytes(bytes: &[u8]) -> [u64; 2] {
    let primary = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let secondary =
        datafusion::common::hash_utils::LocalByteHasher::with_seed(DICT_FP128_SECONDARY_SEED);
    [primary.hash_bytes(bytes), secondary.hash_bytes(bytes)]
}

/// Maximum number of entries tracked in [`FrontCodedDictCache::fingerprints_cache`]
/// before dead/oldest entries are pruned.
const MAX_FINGERPRINT_CACHE_ENTRIES: usize = 4_096;

/// Builds a governed [`CachedFrontCodedFingerprintsEntry`] directly from
/// front-coded dictionary `values` in a single pass using an `O(max_entry_len)`
/// rolling prefix buffer without expanding full string payloads into a
/// [`FlatDict`] or allocating dummy `VarBinView` views.
///
/// Pre-admits exact table storage (`n * 16` bytes plus optional validity
/// bitmask), cache map slot overhead, and rolling buffer growth against
/// `attempt`'s [`MemoryPool`] BEFORE allocating, and retains the
/// [`MemoryReservation`] on the returned entry for its full lifetime.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal, decompression
/// failure, or corrupt front-coded stream data.
fn build_front_coded_fingerprints_direct(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<CachedFrontCodedFingerprintsEntry, FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let n = values.len();
    let (source, _staging_res) =
        if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
            (borrowed, None)
        } else {
            let staging_est = usize::try_from(values.nbytes())
                .unwrap_or(0)
                .max(n.saturating_mul(std::mem::size_of::<u128>()));
            let staging_res = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-front-coded-fp-staging",
                staging_est,
                "staging compressed front-coded dictionary for fingerprints",
            )
            .map_err(FrontCodedDecodeErr::Vortex)?;
            immutable_file_cache.record_staged_varbinview_copy();
            let vbv = values
                .clone()
                .execute::<VarBinViewArray>(exec_ctx)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            let buffers = vbv
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            (
                FrontCodedEncodedSource::VarBinView { vbv, buffers },
                staging_res,
            )
        };

    let mask = source
        .validity_mask(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    let initial_rolling_cap = 128_usize;
    let map_slot_bytes =
        std::mem::size_of::<(FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>)>();
    let retained_bytes = std::mem::size_of::<CachedFrontCodedFingerprintsEntry>()
        .saturating_add(n.saturating_mul(std::mem::size_of::<[u64; 2]>()))
        .saturating_add(if all_valid { 0 } else { n.div_ceil(8) })
        .saturating_add(map_slot_bytes);
    let mut table_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fingerprints",
        retained_bytes.saturating_add(initial_rolling_cap),
        "building front-coded dictionary fingerprint table",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;

    let primary_hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let secondary_hasher =
        datafusion::common::hash_utils::LocalByteHasher::with_seed(DICT_FP128_SECONDARY_SEED);
    let mut fingerprints = Vec::with_capacity(n);
    let mut rolling_buf: Vec<u8> = Vec::with_capacity(initial_rolling_cap);
    let mut reserved_rolling_cap = rolling_buf.capacity();
    let mut empty_code: Option<u32> = None;
    let mut extra_empty_codes: Vec<u32> = Vec::new();

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            rolling_buf.clear();
            fingerprints.push([0_u64, 0_u64]);
            continue;
        }
        let encoded = source.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let (shared, suffix) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            (0_usize, encoded)
        } else {
            parse_front_coded_prefix(encoded, idx, rolling_buf.len())
                .map_err(FrontCodedDecodeErr::Vortex)?
        };
        let needed_len = shared.saturating_add(suffix.len());
        if needed_len > reserved_rolling_cap {
            let next_cap = needed_len.next_power_of_two();
            // Admit full `old + next` reallocation overlap BEFORE growing
            // `rolling_buf`, then release `old` once the buffer moves.
            if let Some(ref mut res) = table_res {
                res.try_grow(next_cap).map_err(|err| {
                    FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                        "query memory pool exhausted growing fingerprint rolling scratch: {err}"
                    ))
                })?;
            }
            if rolling_buf
                .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
                .is_err()
            {
                if let Some(ref mut res) = table_res {
                    res.shrink(next_cap.min(res.size()));
                }
                return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "allocator refused growing fingerprint rolling scratch"
                )));
            }
            let old_cap = reserved_rolling_cap;
            reserved_rolling_cap = rolling_buf.capacity();
            if let Some(ref mut res) = table_res {
                res.shrink(old_cap.min(res.size()));
                let extra = reserved_rolling_cap.saturating_sub(next_cap);
                if extra > 0 {
                    res.try_grow(extra).map_err(|err| {
                        FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                            "query memory pool exhausted reconciling fingerprint rolling scratch: {err}"
                        ))
                    })?;
                }
            }
        }
        rolling_buf.truncate(shared);
        rolling_buf.extend_from_slice(suffix);
        if rolling_buf.is_empty()
            && let Ok(code_u32) = u32::try_from(idx)
        {
            if empty_code.is_none() {
                empty_code = Some(code_u32);
            } else {
                if extra_empty_codes.len() == extra_empty_codes.capacity() {
                    let old_cap_bytes = extra_empty_codes
                        .capacity()
                        .saturating_mul(std::mem::size_of::<u32>());
                    let next_cap = extra_empty_codes.capacity().saturating_mul(2).max(4);
                    let next_cap_bytes = next_cap.saturating_mul(std::mem::size_of::<u32>());
                    // Admit full `old + next` reallocation overlap BEFORE growing.
                    if let Some(ref mut res) = table_res {
                        res.try_grow(next_cap_bytes).map_err(|err| {
                            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                                "query memory pool exhausted growing duplicate empty-code list: {err}"
                            ))
                        })?;
                    }
                    if extra_empty_codes
                        .try_reserve_exact(next_cap.saturating_sub(extra_empty_codes.len()))
                        .is_err()
                    {
                        if let Some(ref mut res) = table_res {
                            res.shrink(next_cap_bytes.min(res.size()));
                        }
                        return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                            "allocator refused growing duplicate empty-code list"
                        )));
                    }
                    if let Some(ref mut res) = table_res {
                        res.shrink(old_cap_bytes.min(res.size()));
                    }
                }
                extra_empty_codes.push(code_u32);
            }
        }
        fingerprints.push([
            primary_hasher.hash_bytes(&rolling_buf),
            secondary_hasher.hash_bytes(&rolling_buf),
        ]);
    }
    drop(rolling_buf);
    drop(source);

    let extra_empty_bytes = extra_empty_codes
        .len()
        .saturating_mul(std::mem::size_of::<u32>());
    // Admit transient `Vec -> Box<[u32]> -> Arc<[u32]>` conversion overlap BEFORE converting.
    if extra_empty_bytes > 0
        && let Some(ref mut res) = table_res
    {
        res.try_grow(extra_empty_bytes).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted finalizing duplicate empty-code metadata: {err}"
            ))
        })?;
    }
    let extra_empty_arc = (!extra_empty_codes.is_empty())
        .then(|| Arc::<[u32]>::from(extra_empty_codes.into_boxed_slice()));
    let final_retained_bytes = retained_bytes.saturating_add(extra_empty_bytes);
    if let Some(ref mut res) = table_res {
        if res.size() > final_retained_bytes {
            res.shrink(res.size() - final_retained_bytes);
        } else if final_retained_bytes > res.size() {
            res.try_grow(final_retained_bytes - res.size())
                .map_err(|err| {
                    FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                        "query memory pool exhausted reserving duplicate empty-code metadata: {err}"
                    ))
                })?;
        }
    }

    immutable_file_cache.record_fingerprint_only_build();

    let attempt_pool = attempt.memory_pool();
    let memo_res = attempt_pool
        .as_ref()
        .map(|pool| MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool));

    Ok(CachedFrontCodedFingerprintsEntry {
        table: Arc::new(DictFingerprintTable {
            fingerprints: fingerprints.into_boxed_slice(),
            validity: (!all_valid).then(|| mask.to_bit_buffer()),
        }),
        raw_encoded: values.clone(),
        empty_code,
        extra_empty_codes: extra_empty_arc,
        block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
        pool: attempt_pool,
        _reservation: table_res,
        _resident: None,
        #[cfg(test)]
        resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
    })
}

/// Decodes an all-valid front-coded dictionary into a contiguous [`FlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets or unexpectedly contains NULLs, or
/// `FrontCodedDecodeErr::Vortex` on corrupt front-coded stream data.
fn build_flat_dict_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<FlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_front_coded(
        values,
        exec_ctx,
        precomputed_payload_bytes,
        precomputed_validity,
        immutable_file_cache,
    )?;
    if validity.is_some() {
        return Err(FrontCodedDecodeErr::FallbackToDefault);
    }
    Ok(flat)
}

/// Decodes a nullable front-coded dictionary into a contiguous
/// [`NullableFlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
fn build_nullable_flat_dict_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<NullableFlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_front_coded(
        values,
        exec_ctx,
        precomputed_payload_bytes,
        precomputed_validity,
        immutable_file_cache,
    )?;
    Ok(NullableFlatDict { flat, validity })
}

/// Wraps an uncached [`NullableFlatDict`] with its pre-admitted (or reconciled)
/// execution [`MemoryReservation`] into a zero-copy `VarBinArray`.
///
/// # Errors
///
/// Returns an error if reconciling the execution [`MemoryReservation`] against
/// `dict.retained_bytes()` exceeds the query pool ceiling.
fn wrap_uncached_nullable_flat_dict(
    dict: NullableFlatDict,
    dtype: vortex::array::dtype::DType,
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    let actual = dict.retained_bytes();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual > reserved {
            res.try_grow(actual - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding front-coded dictionary: {err}"
                )
            })?;
        } else if actual < reserved {
            res.shrink(reserved - actual);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-front-coded-dict").register(&pool);
        res.try_grow(actual).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted decoding front-coded dictionary: {err}"
            )
        })?;
        reservation = Some(res);
    }
    Ok(varbin_array_from_retained_flat_dict(
        RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
            dict,
            reservation,
        })),
        dtype,
    ))
}

/// Converts a [`NullableFlatDict`] [`CacheAdmissionOutcome`] into a zero-copy
/// `VarBinArray`, pinning `ImmutableFileCache` for cached entries or admitting
/// execution memory **before** running `build_refused` when namespace admission
/// was refused.
///
/// # Errors
///
/// Returns an error if execution-pool admission rejects `estimated_bytes`
/// before expansion or if `build_refused` fails.
fn finish_nullable_front_coded_admission(
    outcome: CacheAdmissionOutcome<NullableFlatDict>,
    estimated_bytes: usize,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> Result<NullableFlatDict, FrontCodedDecodeErr>,
) -> Result<vortex::array::ArrayRef, FrontCodedDecodeErr> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => Ok(varbin_array_from_retained_flat_dict(
            RetainedFlatDict::CachedNullable(entry),
            dtype,
        )),
        CacheAdmissionOutcome::Uncached(dict) => {
            wrap_uncached_nullable_flat_dict(dict, dtype, None, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-front-coded-dict",
                estimated_bytes,
                "decoding front-coded dictionary",
            )
            .map_err(FrontCodedDecodeErr::Vortex)?;
            let dict = build_refused()?;
            wrap_uncached_nullable_flat_dict(dict, dtype, reservation, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
    }
}

/// Wraps an uncached [`FlatDict`] with its pre-admitted (or reconciled)
/// execution [`MemoryReservation`] into a zero-copy `VarBinArray`.
///
/// # Errors
///
/// Returns an error if reconciling the execution [`MemoryReservation`] against
/// `flat.retained_bytes()` exceeds the query pool ceiling.
fn wrap_uncached_flat_dict(
    flat: FlatDict,
    dtype: vortex::array::dtype::DType,
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    let actual = flat.retained_bytes();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual > reserved {
            res.try_grow(actual - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding front-coded dictionary: {err}"
                )
            })?;
        } else if actual < reserved {
            res.shrink(reserved - actual);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-front-coded-dict").register(&pool);
        res.try_grow(actual).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted decoding front-coded dictionary: {err}"
            )
        })?;
        reservation = Some(res);
    }
    Ok(varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation { flat, reservation })),
        dtype,
    ))
}

/// Converts a [`FlatDict`] [`CacheAdmissionOutcome`] into a zero-copy
/// `VarBinArray`, pinning `ImmutableFileCache` for cached entries or admitting
/// execution memory **before** running `build_refused` when namespace admission
/// was refused.
///
/// # Errors
///
/// Returns an error if execution-pool admission rejects `estimated_bytes`
/// before expansion or if `build_refused` fails.
fn finish_front_coded_admission(
    outcome: CacheAdmissionOutcome<FlatDict>,
    estimated_bytes: usize,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> Result<FlatDict, FrontCodedDecodeErr>,
) -> Result<vortex::array::ArrayRef, FrontCodedDecodeErr> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => Ok(varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(entry),
            dtype,
        )),
        CacheAdmissionOutcome::Uncached(flat) => {
            wrap_uncached_flat_dict(flat, dtype, None, attempt).map_err(FrontCodedDecodeErr::Vortex)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-front-coded-dict",
                estimated_bytes,
                "decoding front-coded dictionary",
            )
            .map_err(FrontCodedDecodeErr::Vortex)?;
            let flat = build_refused()?;
            wrap_uncached_flat_dict(flat, dtype, reservation, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
    }
}

/// Buffer owner keeping a fallback query-pool [`MemoryReservation`] alive for as
/// long as an uncached `VarBinView` fallback array retains its views buffer.
struct FallbackChargeOwner {
    /// Host views buffer backing the fallback array.
    bytes: ByteBuffer,
    /// Query-pool reservation dropped when all views references drop.
    _res: Arc<MemoryReservation>,
}

impl AsRef<[u8]> for FallbackChargeOwner {
    /// Exposes the underlying views buffer bytes to Vortex's `ByteBuffer` owner.
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Pre-charges `values`'s estimated fallback decode size against `attempt`'s
/// [`MemoryPool`] **before** running Vortex's default front-coded decoder, then
/// reconciles the reservation to `array.nbytes()` and keeps it alive for the
/// decoded `VarBinView`'s lifetime via [`FallbackChargeOwner`].
///
/// # Errors
///
/// Returns an error if pre-allocation or post-decode memory admission fails, or
/// if `decode_front_coded_utf8_default` fails.
fn decode_front_coded_default_charged(
    values: vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    use vortex::array::IntoArray as _;

    let n = values.len();
    let views_bytes = n.saturating_mul(std::mem::size_of::<u128>());
    let pre_est = usize::try_from(values.nbytes())
        .unwrap_or(0)
        .max(views_bytes)
        .max(1);
    let mut pre_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fallback",
        pre_est,
        "decoding fallback front-coded dictionary",
    )?;
    let array = vortex::layout::layouts::dict::decode_front_coded_utf8_default(values, exec_ctx)?;
    if let Some(ref mut res) = pre_res {
        let charge = usize::try_from(array.nbytes()).unwrap_or(0);
        let current = res.size();
        if charge > current {
            res.try_grow(charge - current).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding fallback front-coded dictionary: {err}"
                )
            })?;
        } else if charge < current {
            res.shrink(current - charge);
        }
        if charge > 0
            && let Some(vbv) = array.as_opt::<vortex::array::arrays::VarBinView>()
        {
            let vbv = vbv.into_owned();
            let owned_res = Arc::new(pre_res.take().expect("reservation present"));
            let views_buf = vbv.views_handle().to_host_sync();
            let align = views_buf.alignment();
            let tagged_views = ByteBuffer::from_external_owner(
                FallbackChargeOwner {
                    bytes: views_buf,
                    _res: owned_res,
                },
                align,
            );
            let data_buffers: Arc<[BufferHandle]> = Arc::from(vbv.data_buffers().to_vec());
            let dtype = vbv.dtype().clone();
            let validity = vbv.validity()?.clone();
            let rebuilt = vortex::array::arrays::VarBinViewArray::new_handle(
                BufferHandle::new_host(tagged_views),
                data_buffers,
                dtype,
                validity,
            );
            return Ok(rebuilt.into_array());
        }
    }
    Ok(array)
}

/// Test-only counter recording how many times demand-specific front-coded
/// length and emptiness decoding ran without expanding a full [`FlatDict`].
#[cfg(test)]
static FRONT_CODED_LENGTHS_DECODE_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Compact demand-specific length and emptiness metadata decoded directly from
/// a front-coded UTF-8/binary dictionary without reconstructing full string
/// payloads (`FlatDict`).
///
/// Byte lengths are computed in a single `O(N)` pass via `prefix_len + suffix_len`,
/// emptiness is detected from `byte_len == 0` on valid entries, and UTF-8
/// character lengths reuse `byte_lengths` zero-copy when every valid entry is
/// ASCII.
pub(crate) struct CachedFrontCodedLengths {
    /// Exact byte length of every dictionary entry (`0` for NULL entries).
    byte_lengths: Arc<[u32]>,
    /// Exact UTF-8 character lengths when at least one valid entry contains
    /// non-ASCII bytes; `None` when every valid entry is pure ASCII (in which
    /// case `char_len[i] == byte_lengths[i]`).
    char_lengths: Option<Arc<[u32]>>,
    /// Exact validity mask when the front-coded dictionary contains NULLs;
    /// `None` when every entry is valid.
    validity: Option<vortex::mask::Mask>,
    /// Dictionary code of the first valid empty string (`""`), if any.
    empty_code: Option<u32>,
    /// Total number of valid empty-string entries in the dictionary.
    empty_count: u32,
    /// Lazily materialized `PrimitiveArray` of `u64` byte lengths (one per
    /// dictionary entry), retaining its own query memory-pool reservation via
    /// [`ReservedLengthBufferOwner`].
    byte_lengths_u64: std::sync::OnceLock<vortex::array::ArrayRef>,
    /// Lazily materialized `PrimitiveArray` of `u64` UTF-8 character lengths
    /// when [`Self::char_lengths`] is `Some`; pure-ASCII dictionaries share
    /// [`Self::byte_lengths_u64`] zero-copy.
    char_lengths_u64: std::sync::OnceLock<vortex::array::ArrayRef>,
    /// Serializes cold-path fallible initialization of
    /// [`Self::byte_lengths_u64`] and [`Self::char_lengths_u64`] so concurrent
    /// readers never duplicate query-pool reservations on a tight pool.
    u64_init_lock: std::sync::Mutex<()>,
    /// Query execution memory reservation covering `byte_lengths`, optional
    /// `char_lengths`, optional `validity`, and the compact `VarBinView` views
    /// buffer retained alongside this entry.
    _reservation: Option<MemoryReservation>,
}

impl CachedFrontCodedLengths {
    /// Returns the number of entries in this dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.byte_lengths.len()
    }

    /// Returns the shared per-entry byte length slice (`0` for NULLs).
    #[inline]
    #[must_use]
    pub(crate) fn byte_lengths(&self) -> &Arc<[u32]> {
        &self.byte_lengths
    }

    /// Returns the shared per-entry UTF-8 character length slice (`0` for NULLs),
    /// reusing [`Self::byte_lengths`] zero-copy when the dictionary is pure ASCII.
    #[inline]
    #[must_use]
    pub(crate) fn char_lengths(&self) -> &Arc<[u32]> {
        self.char_lengths.as_ref().unwrap_or(&self.byte_lengths)
    }

    /// Returns the dictionary validity mask when NULL entries exist, or `None`
    /// when all entries are valid.
    #[inline]
    #[must_use]
    pub(crate) fn validity(&self) -> Option<&vortex::mask::Mask> {
        self.validity.as_ref()
    }

    /// Returns the code of the first valid empty string (`""`), if any.
    #[inline]
    #[must_use]
    pub(crate) fn empty_code(&self) -> Option<u32> {
        self.empty_code
    }

    /// Returns the count of valid empty-string entries in this dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn empty_count(&self) -> u32 {
        self.empty_count
    }

    /// Returns `true` when every valid entry is pure ASCII and character
    /// lengths share [`Self::byte_lengths`] zero-copy.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn is_ascii(&self) -> bool {
        self.char_lengths.is_none()
    }

    /// Returns a cached `PrimitiveArray` of `u64` dictionary lengths for `kind`
    /// matching `values_nullable`, materializing and pre-admitting it once per
    /// dictionary on first demand.
    ///
    /// Pure-ASCII dictionaries share the byte-length `u64` buffer zero-copy for
    /// character lengths. Subsequent segments reuse the cached `PrimitiveArray`
    /// in `O(1)` without allocating or gathering per row.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory-pool admission for the `u64`
    /// dictionary-length buffer fails.
    fn get_or_build_u64_values(
        &self,
        kind: DictLengthKind,
        values_nullable: bool,
        attempt: Option<&VortexAttemptContext>,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray};
        use vortex::array::dtype::Nullability;
        use vortex::array::validity::Validity;

        let (slot, src_u32) = match kind {
            DictLengthKind::Byte => (&self.byte_lengths_u64, self.byte_lengths.as_ref()),
            DictLengthKind::Char => {
                if let Some(ref chars) = self.char_lengths {
                    (&self.char_lengths_u64, chars.as_ref())
                } else {
                    (&self.byte_lengths_u64, self.byte_lengths.as_ref())
                }
            }
        };
        let reuse_cached = |cached: &vortex::array::ArrayRef| -> Option<vortex::array::ArrayRef> {
            if cached.dtype().is_nullable() == values_nullable {
                return Some(cached.clone());
            }
            if self.validity.is_none()
                && let Some(prim) = cached.as_opt::<Primitive>()
            {
                let validity = if values_nullable {
                    Validity::AllValid
                } else {
                    Validity::NonNullable
                };
                return Some(PrimitiveArray::new(prim.to_buffer::<u64>(), validity).into_array());
            }
            None
        };
        if let Some(cached) = slot.get()
            && let Some(reused) = reuse_cached(cached)
        {
            return Ok(reused);
        }

        let _init_guard = self
            .u64_init_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = slot.get()
            && let Some(reused) = reuse_cached(cached)
        {
            return Ok(reused);
        }

        let dict_len = src_u32.len();
        let out_bytes = dict_len.saturating_mul(std::mem::size_of::<u64>());
        let valid_bytes = if self.validity.is_some() {
            dict_len.div_ceil(8)
        } else {
            0
        };
        let reservation = if let Some(att) = attempt {
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-dict-length-values",
                out_bytes.saturating_add(valid_bytes),
                "allocating cached dictionary u64 length values",
            )?
        } else {
            None
        };
        let mut out = Vec::<u64>::with_capacity(dict_len);
        for &v in src_u32 {
            out.push(u64::from(v));
        }
        let validity = match &self.validity {
            Some(mask) => Validity::from_mask(mask.clone(), Nullability::Nullable),
            None if values_nullable => Validity::AllValid,
            None => Validity::NonNullable,
        };
        let built =
            PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array();
        let _ = slot.set(built.clone());
        Ok(built)
    }
}

/// Zero-copy external buffer owner attaching a
/// [`CachedFrontCodedFingerprintsEntry`] to the 1-byte `'x'` backing buffer of
/// an emptiness-preserving `VarBinViewArray` so Vortex pushed predicates
/// (`= ''`, `<> ''`, `IS [NOT] NULL`) evaluate natively while downstream
/// grouping operators extract the `16 B/code` fingerprint table in `O(1)`.
struct FrontCodedFingerprintsOwner {
    /// Retained `16 B/code` fingerprint entry kept alive for the lifetime of
    /// the returned `VarBinViewArray`.
    entry: Arc<CachedFrontCodedFingerprintsEntry>,
    /// Execution-pool reservation covering the compact `BinaryView` descriptor
    /// array (`len * 16` bytes) for the lifetime of the returned `VarBinViewArray`.
    _views_reservation: Option<MemoryReservation>,
}

impl AsRef<[u8]> for FrontCodedFingerprintsOwner {
    fn as_ref(&self) -> &[u8] {
        b"x"
    }
}

/// Extracts [`CachedFrontCodedFingerprintsEntry`] in `O(1)` when `array` is an
/// emptiness-preserving `VarBinViewArray` produced by
/// [`varbinview_from_front_coded_fingerprints_emptiness`].
#[must_use]
pub(crate) fn extract_front_coded_fingerprints(
    array: &vortex::array::ArrayRef,
) -> Option<Arc<CachedFrontCodedFingerprintsEntry>> {
    use vortex::array::arrays::VarBinView;
    let vbv = array.as_opt::<VarBinView>()?;
    let host = vbv.data_buffers().first()?.as_host_opt()?;
    let owner = host.external_owner::<FrontCodedFingerprintsOwner>()?;
    if vbv.len() != owner.entry.table.len() {
        return None;
    }
    Some(Arc::clone(&owner.entry))
}

/// Wraps a [`CachedFrontCodedFingerprintsEntry`] into a compact
/// emptiness-preserving `VarBinViewArray` (`""` for empty/NULL entries, inlined
/// `"x"` for non-empty entries, exact `Validity`, and exact `dtype`) so Vortex
/// pushed emptiness/nullability predicates evaluate natively without expanding
/// full front-coded string payloads.
///
/// # Errors
///
/// Returns a Vortex error if reserving the compact `BinaryView` descriptor
/// buffer against `attempt`'s memory pool fails.
fn varbinview_from_front_coded_fingerprints_emptiness(
    entry: &Arc<CachedFrontCodedFingerprintsEntry>,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::array::validity::Validity;

    let n = entry.table.len();
    let views_bytes = n.saturating_mul(std::mem::size_of::<BinaryView>());
    let views_reservation = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fp-emptiness-views",
        views_bytes,
        "allocating emptiness-preserving BinaryView descriptors for fingerprint-only dict",
    )?;
    let mut views = Vec::<BinaryView>::new();
    if views.try_reserve_exact(n).is_err() {
        return Err(vortex::error::vortex_err!(
            "allocator refused emptiness-preserving BinaryView descriptors"
        ));
    }
    let non_empty_view = BinaryView::make_view(b"x", 0, 0);
    for idx in 0..n {
        let code = u32::try_from(idx).unwrap_or(u32::MAX);
        if !entry.table.is_valid(code) || entry.is_empty_code(code) {
            views.push(BinaryView::empty_view());
        } else {
            views.push(non_empty_view);
        }
    }
    let (dtype, validity) = match &entry.table.validity {
        None => {
            let validity = Validity::from(dtype.nullability());
            (dtype, validity)
        }
        Some(bits) => (dtype.as_nullable(), Validity::from(bits.clone())),
    };
    let data_buf = ByteBuffer::from_external_owner(
        FrontCodedFingerprintsOwner {
            entry: Arc::clone(entry),
            _views_reservation: views_reservation,
        },
        Alignment::of::<u8>(),
    );
    let views_buf = vortex::buffer::Buffer::<BinaryView>::from(views).into_byte_buffer();
    let arr = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from([BufferHandle::new_host(data_buf)]),
        dtype,
        validity,
    );
    Ok(arr.into_array())
}

/// Zero-copy external buffer owner attaching [`CachedFrontCodedLengthsEntry`]
/// to the tiny shared ASCII `'x'` backing buffer of a length- and
/// emptiness-preserving `VarBinViewArray`.
struct FrontCodedLengthsOwner {
    /// Retained length/emptiness entry (shared `'x'` bytes, views, metadata,
    /// and execution-pool reservation), kept alive for the exact lifetime of
    /// the returned `VarBinViewArray`s so `FrontCodedDictCache::lengths_cache`
    /// can hold a `Weak` reference without pinning query-pool reservations
    /// after scan completion.
    entry: Arc<CachedFrontCodedLengthsEntry>,
}

impl AsRef<[u8]> for FrontCodedLengthsOwner {
    fn as_ref(&self) -> &[u8] {
        self.entry.backing_bytes.as_ref()
    }
}

/// Cached demand-specific front-coded lengths paired with the prebuilt compact
/// `BinaryView` buffer and tiny shared `'x'` backing buffer so concurrent or
/// repeated readers wrap in `O(1)`.
struct CachedFrontCodedLengthsEntry {
    /// Decoded length, emptiness, and validity metadata.
    cached: Arc<CachedFrontCodedLengths>,
    /// Shared ASCII `'x'` backing buffer (`max_view_len.max(1)` bytes).
    backing_bytes: Arc<[u8]>,
    /// Compact `BinaryView` descriptors encoding each entry's exact demanded
    /// length (`byte_len` or `char_len`) and emptiness (`0` vs `> 0`) for
    /// Vortex pushed-down projections and filters.
    views: vortex::buffer::Buffer<vortex::array::arrays::varbinview::BinaryView>,
}

/// Extracts [`CachedFrontCodedLengths`] in `O(1)` when `array` is an unsliced
/// compact `VarBinView` produced by demand-specific front-coded length decoding
/// with matching length and validity.
#[must_use]
pub(crate) fn extract_front_coded_lengths(
    array: &vortex::array::ArrayRef,
) -> Option<Arc<CachedFrontCodedLengths>> {
    use vortex::array::arrays::VarBinView;
    use vortex::array::validity::Validity;

    let vbv = array.as_opt::<VarBinView>()?;
    let host = vbv.data_buffers().first()?.as_host_opt()?;
    let owner = host.external_owner::<FrontCodedLengthsOwner>()?;
    let cached = &owner.entry.cached;
    if vbv.len() != cached.len() {
        return None;
    }
    let validity = vbv.validity().ok()?;
    let validity_ok = match cached.validity() {
        None => matches!(validity, Validity::NonNullable | Validity::AllValid),
        Some(mask) => {
            if mask.all_false() {
                matches!(validity, Validity::AllInvalid | Validity::Array(_))
            } else {
                matches!(validity, Validity::Array(_))
            }
        }
    };
    validity_ok.then(|| Arc::clone(cached))
}

/// Wraps a [`CachedFrontCodedLengthsEntry`] into a compact `VarBinViewArray`
/// preserving exact emptiness (`""` vs `"x"`), `NULL` validity, and `dtype`
/// without expanding full front-coded string payloads.
fn varbinview_from_front_coded_lengths(
    entry: &Arc<CachedFrontCodedLengthsEntry>,
    dtype: vortex::array::dtype::DType,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::dtype::Nullability;
    use vortex::array::validity::Validity;

    let (dtype, validity) = match entry.cached.validity() {
        None => {
            let validity = Validity::from(dtype.nullability());
            (dtype, validity)
        }
        Some(mask) => (
            dtype.as_nullable(),
            Validity::from_mask(mask.clone(), Nullability::Nullable),
        ),
    };
    let data_buf = ByteBuffer::from_external_owner(
        FrontCodedLengthsOwner {
            entry: Arc::clone(entry),
        },
        Alignment::of::<u8>(),
    );
    let views_buf = entry.views.clone().into_byte_buffer();
    let arr = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from([BufferHandle::new_host(data_buf)]),
        dtype,
        validity,
    );
    arr.into_array()
}

/// Counts UTF-8 scalar values (non-continuation bytes) in `bytes`.
#[inline]
fn utf8_lead_byte_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
}

/// Converts `lengths` into an `Arc<[u32]>` while pre-admitting the transient
/// copy buffer (`lengths.len() * size_of::<u32>()`) against `reservation` and
/// releasing it once the source vector drops.
///
/// # Errors
///
/// Returns a Vortex error if reserving the transient copy peak exceeds the
/// bound query execution memory pool.
fn into_arc_u32_with_peak(
    lengths: Vec<u32>,
    reservation: &mut Option<MemoryReservation>,
) -> VortexResult<Arc<[u32]>> {
    let copy_bytes = lengths.len().saturating_mul(std::mem::size_of::<u32>());
    if let Some(res) = reservation.as_mut() {
        res.try_grow(copy_bytes).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted finalizing front-coded dictionary lengths: {err}"
            )
        })?;
    }
    let arc: Arc<[u32]> = Arc::from(lengths.into_boxed_slice());
    if let Some(res) = reservation.as_mut() {
        res.shrink(copy_bytes.min(res.size()));
    }
    Ok(arc)
}

/// Builds one compact `BinaryView` descriptor of exact length `len` pointing
/// into the shared ASCII `'x'` backing buffer at buffer index `0`, offset `0`.
#[inline]
fn make_length_view(len: u32) -> vortex::array::arrays::varbinview::BinaryView {
    use vortex::array::arrays::varbinview::BinaryView;

    const INLINE_X: [u8; 12] = [b'x'; 12];
    if len == 0 {
        BinaryView::empty_view()
    } else if (len as usize) <= BinaryView::MAX_INLINED_SIZE {
        BinaryView::new_inlined(&INLINE_X[..len as usize])
    } else {
        BinaryView::new_ref(len, *b"xxxx", 0, 0)
    }
}

/// Decodes byte lengths, emptiness metadata, and UTF-8 character lengths
/// directly from a front-coded dictionary `values` array without expanding a
/// full [`FlatDict`] string buffer.
///
/// Pre-admits staging, length buffers, compact length/emptiness views, shared
/// ASCII `'x'` backing buffer (`max_view_len.max(1)` bytes), optional non-ASCII
/// rolling scratch, and transient `Arc<[u32]>` copy peaks against `attempt`'s
/// [`MemoryPool`] before allocating.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any entry overflows
/// `u32` byte length, or `FrontCodedDecodeErr::Vortex` on memory-pool refusal,
/// decompression failure, or corrupt front-coded stream data.
fn build_front_coded_lengths(
    values: &vortex::array::ArrayRef,
    dtype: &vortex::array::dtype::DType,
    demand: FrontCodedLengthDemand,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
) -> Result<CachedFrontCodedLengthsEntry, FrontCodedDecodeErr> {
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::array::arrays::{VarBinView, VarBinViewArray};
    use vortex::array::dtype::DType;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let n = values.len();
    let (vbv, _staging_res) = if let Some(existing) = values.as_opt::<VarBinView>() {
        (existing.into_owned(), None)
    } else {
        let staging_est = usize::try_from(values.nbytes())
            .unwrap_or(0)
            .max(n.saturating_mul(std::mem::size_of::<u128>()));
        let mut staging_res = reserve_execution_before_alloc(
            attempt,
            "bifrost-vortex-front-coded-lengths-staging",
            staging_est,
            "staging compressed front-coded dictionary for lengths",
        )
        .map_err(FrontCodedDecodeErr::Vortex)?;
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        let actual_staging = usize::try_from(vbv.nbytes()).unwrap_or(staging_est);
        if let Some(ref mut res) = staging_res {
            let current = res.size();
            if actual_staging > current {
                res.try_grow(actual_staging - current).map_err(|err| {
                    FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                        "query memory pool exhausted staging compressed front-coded dictionary for lengths: {err}"
                    ))
                })?;
            } else if actual_staging < current {
                res.shrink(current - actual_staging);
            }
        }
        (vbv, staging_res)
    };

    let len_bytes = n.saturating_mul(std::mem::size_of::<u32>());
    let views_bytes = n.saturating_mul(std::mem::size_of::<BinaryView>());
    let mask_bytes = n.div_ceil(8);
    let initial_bytes = std::mem::size_of::<CachedFrontCodedLengths>()
        .saturating_add(len_bytes)
        .saturating_add(views_bytes)
        .saturating_add(mask_bytes);
    let mut reservation = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-lengths",
        initial_bytes,
        "decoding front-coded dictionary lengths",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;

    let mask = vbv
        .validity()
        .map_err(FrontCodedDecodeErr::Vortex)?
        .execute_mask(n, exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    if all_valid && let Some(ref mut res) = reservation {
        res.shrink(mask_bytes.min(res.size()));
    }

    let src_views = vbv.views();
    let buffers: Vec<_> = vbv
        .data_buffers()
        .iter()
        .map(BufferHandle::as_host)
        .collect();

    let mut byte_lengths = Vec::with_capacity(n);

    let mut prev_len = 0_usize;
    let mut empty_code = None;
    let mut empty_count = 0_u32;
    let mut all_ascii = true;
    let mut max_entry_len = 0_usize;

    for (idx, view) in src_views.iter().enumerate() {
        if !all_valid && !mask.value(idx) {
            byte_lengths.push(0);
            prev_len = 0;
            continue;
        }
        let encoded: &[u8] = if view.is_inlined() {
            view.as_inlined().value()
        } else {
            let vref = view.as_view();
            &buffers[vref.buffer_index as usize][vref.as_range()]
        };
        let (cur_len, payload_for_ascii) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            (encoded.len(), encoded)
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            (shared.saturating_add(suffix.len()), suffix)
        };
        if all_ascii && !payload_for_ascii.is_ascii() {
            all_ascii = false;
        }
        let cur_len_u32 =
            u32::try_from(cur_len).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?;
        if cur_len_u32 == 0 {
            if empty_code.is_none() {
                empty_code = u32::try_from(idx).ok();
            }
            empty_count = empty_count.saturating_add(1);
        }
        max_entry_len = max_entry_len.max(cur_len);
        byte_lengths.push(cur_len_u32);
        prev_len = cur_len;
    }

    let arc_byte_lengths = into_arc_u32_with_peak(byte_lengths, &mut reservation)
        .map_err(FrontCodedDecodeErr::Vortex)?;

    let char_lengths = if !all_ascii && matches!(dtype, DType::Utf8(_)) {
        let char_alloc_bytes = len_bytes.saturating_add(max_entry_len);
        if let Some(ref mut res) = reservation {
            res.try_grow(char_alloc_bytes).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted decoding non-ASCII front-coded character lengths: {err}"
                ))
            })?;
        }
        let mut chars = Vec::with_capacity(n);
        let mut prev_buf = Vec::<u8>::with_capacity(max_entry_len);
        let mut prev_char_len = 0_usize;

        for (idx, view) in src_views.iter().enumerate() {
            if !all_valid && !mask.value(idx) {
                chars.push(0);
                prev_buf.clear();
                prev_char_len = 0;
                continue;
            }
            let encoded: &[u8] = if view.is_inlined() {
                view.as_inlined().value()
            } else {
                let vref = view.as_view();
                &buffers[vref.buffer_index as usize][vref.as_range()]
            };
            let cur_chars = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                prev_buf.clear();
                prev_buf.extend_from_slice(encoded);
                utf8_lead_byte_count(encoded)
            } else {
                let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_buf.len())
                    .map_err(FrontCodedDecodeErr::Vortex)?;
                let shared_chars = if shared <= prev_buf.len() / 2 {
                    utf8_lead_byte_count(&prev_buf[..shared])
                } else {
                    prev_char_len.saturating_sub(utf8_lead_byte_count(&prev_buf[shared..]))
                };
                let suffix_chars = utf8_lead_byte_count(suffix);
                prev_buf.truncate(shared);
                prev_buf.extend_from_slice(suffix);
                shared_chars.saturating_add(suffix_chars)
            };
            prev_char_len = cur_chars;
            chars.push(
                u32::try_from(cur_chars).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?,
            );
        }
        drop(prev_buf);
        if let Some(ref mut res) = reservation {
            res.shrink(max_entry_len.min(res.size()));
        }
        let arc_chars =
            into_arc_u32_with_peak(chars, &mut reservation).map_err(FrontCodedDecodeErr::Vortex)?;
        Some(arc_chars)
    } else {
        None
    };

    let view_lens: &[u32] = match demand {
        FrontCodedLengthDemand::ByteLengthsAndEmptiness => arc_byte_lengths.as_ref(),
        FrontCodedLengthDemand::CharLengthsAndEmptiness => {
            char_lengths.as_deref().unwrap_or(arc_byte_lengths.as_ref())
        }
    };
    let max_view_len = view_lens.iter().copied().max().unwrap_or(0) as usize;
    let backing_len = max_view_len.max(1);
    let backing_peak = backing_len.saturating_mul(2);
    if let Some(ref mut res) = reservation {
        res.try_grow(backing_peak).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted allocating front-coded lengths backing buffer: {err}"
            ))
        })?;
    }
    let backing_bytes: Arc<[u8]> = Arc::from(vec![b'x'; backing_len].into_boxed_slice());
    if let Some(ref mut res) = reservation {
        res.shrink(backing_len.min(res.size()));
    }

    let mut out_views = Vec::with_capacity(n);
    for (idx, &vlen) in view_lens.iter().enumerate() {
        if !all_valid && !mask.value(idx) {
            out_views.push(BinaryView::empty_view());
        } else {
            out_views.push(make_length_view(vlen));
        }
    }

    #[cfg(test)]
    FRONT_CODED_LENGTHS_DECODE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let cached = Arc::new(CachedFrontCodedLengths {
        byte_lengths: arc_byte_lengths,
        char_lengths,
        validity: (!all_valid).then_some(mask),
        empty_code,
        empty_count,
        byte_lengths_u64: std::sync::OnceLock::new(),
        char_lengths_u64: std::sync::OnceLock::new(),
        u64_init_lock: std::sync::Mutex::new(()),
        _reservation: reservation,
    });
    Ok(CachedFrontCodedLengthsEntry {
        cached,
        backing_bytes,
        views: vortex::buffer::Buffer::<BinaryView>::from(out_views),
    })
}

/// Result of attempting to claim single-flight leadership for demand-specific
/// front-coded length decoding.
enum LengthsFlightAcquire<'a> {
    /// A full [`RetainedFlatDict`] is already warm in `ImmutableFileCache`.
    CachedFlat(RetainedFlatDict),
    /// A [`CachedFrontCodedLengthsEntry`] is already warm on this session.
    CachedLengths(Arc<CachedFrontCodedLengthsEntry>),
    /// Caller is the sole leader responsible for decoding lengths for `key`.
    Leader(ColdFrontCodedLeaderGuard<'a>),
}

/// RAII guard releasing a [`FlatDictKey`] single-flight slot and waking all
/// waiting followers on leader completion, error, cancellation, or panic.
struct ColdFrontCodedLeaderGuard<'a> {
    /// Owning in-flight map on [`FrontCodedDictCache`].
    map: &'a std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Dictionary key owned by this leader.
    key: FlatDictKey,
    /// Shared slot waited on by followers.
    slot: Arc<crate::storage::SingleFlightGate>,
}

impl Drop for ColdFrontCodedLeaderGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = guard.get(&self.key)
                && Arc::ptr_eq(current, &self.slot)
            {
                guard.remove(&self.key);
            }
        }
        self.slot.complete();
    }
}

/// Result of attempting to claim cold-decode leadership for a [`FlatDictKey`].
enum ColdFlightAcquire<'a> {
    /// Entry was already resident or became resident while waiting on a leader.
    Cached(RetainedFlatDict),
    /// Caller is the sole leader responsible for estimating and building `key`.
    Leader(ColdFrontCodedLeaderGuard<'a>),
}

/// Session-scoped front-coded dictionary cache shared across V2 (`SharePlan`)
/// and V1 (`DictReader`) scans, admitting expanded offsets + payload bytes into
/// `ImmutableFileCache::flat_dicts` under real `(col_id, dict_slice_id)`
/// before decoding and exposing a zero-copy `VarBinArray`.
pub(crate) struct FrontCodedDictCache {
    /// Node-wide tenant-isolated Layer-1/dict cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
    /// Optional Oracle metadata memory root governing cross-query resident
    /// front-coded fingerprint tables.
    metadata_resources: Option<OracleMetadataResources>,
    /// Per-attempt cancellation and memory-pool context.
    attempt: Arc<VortexAttemptContext>,
    /// Mapping `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// populated on file validation.
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Single-flight gate coalescing concurrent cold misses BEFORE
    /// decompression and prefix-scanning inside [`Self::estimate_cold_miss`].
    cold_in_flight: std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Session-scoped weak cache of demand-specific front-coded lengths and
    /// emptiness views, keyed by `(FlatDictKey, FrontCodedLengthDemand)` so
    /// concurrent/repeated readers share one decode while dropping all query
    /// memory-pool reservations immediately when scan views drop.
    lengths_cache: std::sync::Mutex<
        HashMap<(FlatDictKey, FrontCodedLengthDemand), Weak<CachedFrontCodedLengthsEntry>>,
    >,
    /// Single-flight gate coalescing concurrent length-only decodes for the
    /// same [`FlatDictKey`].
    lengths_in_flight:
        std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Session-scoped bounded weak cache of compact
    /// [`CachedFrontCodedFingerprintsEntry`] values built directly from
    /// front-coded bytes without expanding full string payloads. Using `Weak`
    /// ensures query-execution [`MemoryReservation`]s drop immediately when
    /// active scan views complete.
    fingerprints_cache:
        std::sync::Mutex<HashMap<FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>>>,
    /// Single-flight gate coalescing concurrent fingerprint-only decodes for
    /// the same [`FlatDictKey`].
    fingerprints_in_flight:
        std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Governed set of [`FlatDictKey`]s that Vortex's `DictLayout` confirmed
    /// are front-coded (`decode_front_coded` / `decode_front_coded_async` ran
    /// on them while `hash_only_cols` contained their `col_id`), paired with
    /// its query-execution [`MemoryReservation`]. Cleared and freed completely
    /// when [`HashOnlyColsGuard`] drops so zero uncharged metadata is retained.
    hash_only_front_coded_keys: std::sync::Mutex<(
        std::collections::HashSet<FlatDictKey>,
        Option<MemoryReservation>,
    )>,
}

impl fmt::Debug for FrontCodedDictCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrontCodedDictCache")
            .field(
                "is_cancelled",
                &self.attempt.cancellation_token().is_cancelled(),
            )
            .finish_non_exhaustive()
    }
}

/// Outcome of cold-miss payload estimation for a front-coded dictionary.
enum FrontCodedEstimate {
    /// Ready to admit/build [`FlatDict`] or [`NullableFlatDict`] with exact
    /// pre-allocation `estimated_bytes` and canonicalized `canonical_values`.
    Ready {
        /// Exact struct + offsets + validity + expanded payload byte charge.
        estimated_bytes: usize,
        /// Exact expanded UTF-8/binary payload bytes.
        precomputed_payload_bytes: Option<usize>,
        /// Precomputed validity mask reused during flat-dict expansion.
        precomputed_validity: Option<vortex::mask::Mask>,
        /// Whether the dictionary contains at least one NULL entry.
        has_nulls: bool,
        /// Canonical `VarBinView` array ready for direct expansion without
        /// re-decompressing a compressed values leaf.
        canonical_values: vortex::array::ArrayRef,
        /// Temporary execution-pool reservation held while a newly
        /// canonicalized values leaf lives on the stack.
        staging_reservation: Option<MemoryReservation>,
    },
    /// Dictionary exceeds `u32::MAX` bytes; fall back directly to Vortex's
    /// default front-coded decoder.
    FallbackToDefault,
}

impl FrontCodedDictCache {
    /// Constructs a new session-scoped [`FrontCodedDictCache`].
    pub(crate) fn new(
        immutable_file_cache: Arc<ImmutableFileCache>,
        attempt: Arc<VortexAttemptContext>,
        dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    ) -> Self {
        Self {
            immutable_file_cache,
            metadata_resources: None,
            attempt,
            dict_slices,
            cold_in_flight: std::sync::Mutex::new(HashMap::new()),
            lengths_cache: std::sync::Mutex::new(HashMap::new()),
            lengths_in_flight: std::sync::Mutex::new(HashMap::new()),
            fingerprints_cache: std::sync::Mutex::new(HashMap::new()),
            fingerprints_in_flight: std::sync::Mutex::new(HashMap::new()),
            hash_only_front_coded_keys: std::sync::Mutex::new((
                std::collections::HashSet::new(),
                None,
            )),
        }
    }

    /// Attaches an [`OracleMetadataResources`] root so immutable
    /// 16-byte-per-code fingerprint tables can be admitted into the governed
    /// cross-query [`FrontCodedFingerprintsStore`] under the Oracle memory
    /// ledger.
    #[must_use]
    pub(crate) fn with_metadata_resources(
        mut self,
        metadata_resources: Option<OracleMetadataResources>,
    ) -> Self {
        self.metadata_resources = metadata_resources;
        self
    }

    /// Records `key` as a Vortex-confirmed front-coded dictionary deferred for
    /// fingerprint-only resolution on this session, pre-admitting set backing
    /// bytes against `self.attempt`'s memory pool BEFORE growing the set.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the query memory pool refuses backing growth.
    fn record_hash_only_front_coded_key(&self, key: FlatDictKey) -> VortexResult<()> {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (set, res_slot) = &mut *guard;
        if set.contains(&key) {
            return Ok(());
        }
        if set.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
            set.clear();
        }
        if set.len() >= set.capacity() {
            let next_cap = set.capacity().saturating_mul(2).max(16);
            let next_bytes = next_cap
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .saturating_mul(std::mem::size_of::<FlatDictKey>().saturating_add(1))
                .saturating_add(16);
            if let Some(res) = res_slot {
                // Pre-admit old + replacement hash table peak during reallocation,
                // then settle down to `next_bytes` after `set.reserve` completes.
                let cur = res.size();
                let peak_bytes = cur.saturating_add(next_bytes);
                res.try_grow(peak_bytes.saturating_sub(cur))
                    .map_err(|err| {
                        vortex::error::vortex_err!(
                            "query memory pool exhausted tracking hash-only front-coded keys: {err}"
                        )
                    })?;
                set.reserve(next_cap.saturating_sub(set.len()));
                let excess = res.size().saturating_sub(next_bytes);
                if excess > 0 {
                    res.shrink(excess);
                }
            } else {
                *res_slot = reserve_execution_before_alloc(
                    &self.attempt,
                    "bifrost-vortex-hash-only-fc-keys",
                    next_bytes,
                    "tracking hash-only front-coded dictionary keys",
                )?;
                set.reserve(next_cap.saturating_sub(set.len()));
            }
        }
        set.insert(key);
        Ok(())
    }

    /// Releases all backing memory and the [`MemoryReservation`] held by
    /// [`Self::hash_only_front_coded_keys`].
    pub(crate) fn clear_hash_only_front_coded_keys(&self) {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = std::collections::HashSet::new();
        guard.1 = None;
    }

    /// Returns whether `key` was confirmed front-coded by Vortex on this
    /// session via [`Self::record_hash_only_front_coded_key`].
    #[must_use]
    fn is_hash_only_front_coded_key(&self, key: &FlatDictKey) -> bool {
        self.hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .contains(key)
    }

    /// Synchronously claims single-flight leadership for fingerprint-only
    /// front-coded decoding on `key`, waiting on any active leader and
    /// returning a warm [`CachedFrontCodedFingerprintsEntry`] if it becomes
    /// resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_fingerprints_flight_sync(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<Result<Arc<CachedFrontCodedFingerprintsEntry>, ColdFrontCodedLeaderGuard<'_>>>
    {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary fingerprint preparation cancelled"
                ));
            }
            if let Some(cached) = self
                .fingerprints_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .and_then(Weak::upgrade)
            {
                return Ok(Ok(cached));
            }
            let wait_slot = {
                let mut flights = self
                    .fingerprints_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(cached) = self
                    .fingerprints_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&key)
                    .and_then(Weak::upgrade)
                {
                    return Ok(Ok(cached));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(Err(ColdFrontCodedLeaderGuard {
                        map: &self.fingerprints_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!(
                        "front-coded dictionary fingerprint preparation cancelled"
                    )
                })?;
            }
        }
    }

    /// Resolves `values` into a governed [`CachedFrontCodedFingerprintsEntry`]
    /// if and only if `values` is a mapped segment belonging to a column
    /// currently bound in [`VortexAttemptContext::hash_only_cols`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool refusal, or corrupt
    /// front-coded stream data.
    pub(crate) fn try_decode_hash_only_fingerprints_sync(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Arc<CachedFrontCodedFingerprintsEntry>>> {
        let Some(identity) = extract_segment_identity_from_array(values) else {
            return Ok(None);
        };
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if !is_mapped
            || !self.attempt.is_hash_only_col(key.col_id)
            || !self.is_hash_only_front_coded_key(&key)
        {
            return Ok(None);
        }
        self.decode_front_coded_fingerprints_sync(values, exec_ctx)
            .map(Some)
    }

    /// Synchronously retrieves or builds a governed
    /// [`CachedFrontCodedFingerprintsEntry`] directly from front-coded `values`
    /// without materializing an expanded [`FlatDict`] string payload buffer.
    ///
    /// Coalesces concurrent cold misses via single-flight leadership and
    /// returns a cached `Arc<CachedFrontCodedFingerprintsEntry>` on warm hits
    /// with zero rebuilds and zero string payload expansion, retaining its
    /// [`MemoryReservation`] until the last borrower drops.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool refusal, or corrupt
    /// front-coded stream data.
    pub(crate) fn decode_front_coded_fingerprints_sync(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Arc<CachedFrontCodedFingerprintsEntry>> {
        let cancel = self.attempt.cancellation_token();
        if cancel.is_cancelled() {
            return Err(vortex::error::vortex_err!(
                "front-coded dictionary fingerprint preparation cancelled"
            ));
        }
        let cache_key = extract_segment_identity_from_array(values)
            .map(|identity| self.resolve_key_mapped(identity).0);
        let _leader_guard = if let Some(key) = cache_key {
            match self.acquire_fingerprints_flight_sync(key, &cancel)? {
                Ok(cached) => return Ok(cached),
                Err(guard) => Some(guard),
            }
        } else {
            None
        };
        if let Some(key) = cache_key
            && let Some(resident) = self
                .immutable_file_cache
                .front_coded_fingerprints()
                .get(key)
        {
            let attempt_pool = self.attempt.memory_pool();
            let memo_res = attempt_pool.as_ref().map(|pool| {
                MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool)
            });
            let entry = Arc::new(CachedFrontCodedFingerprintsEntry {
                table: Arc::clone(&resident.table),
                raw_encoded: resident.raw_encoded.clone(),
                empty_code: resident.empty_code,
                extra_empty_codes: resident.extra_empty_codes.clone(),
                block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
                pool: attempt_pool,
                _reservation: None,
                _resident: Some(resident),
                #[cfg(test)]
                resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
            });
            let mut guard = self
                .fingerprints_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
                guard.retain(|_, weak| weak.strong_count() > 0);
                if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
                    guard.clear();
                }
            }
            if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
                return Ok(existing);
            }
            guard.insert(key, Arc::downgrade(&entry));
            return Ok(entry);
        }
        let entry = match build_front_coded_fingerprints_direct(
            values,
            exec_ctx,
            &self.attempt,
            &self.immutable_file_cache,
        ) {
            Ok(entry) => Arc::new(entry),
            Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary fingerprint build overflowed"
                ));
            }
        };
        if let Some(key) = cache_key {
            if let Some(resources) = self.metadata_resources.as_ref() {
                self.immutable_file_cache
                    .front_coded_fingerprints()
                    .insert_governed(
                        key,
                        Arc::clone(&entry.table),
                        entry.raw_encoded.clone(),
                        entry.empty_code,
                        entry.extra_empty_codes.clone(),
                        resources,
                    );
            }
            let mut guard = self
                .fingerprints_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
                guard.retain(|_, weak| weak.strong_count() > 0);
                if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
                    guard.clear();
                }
            }
            if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
                return Ok(existing);
            }
            guard.insert(key, Arc::downgrade(&entry));
        }
        Ok(entry)
    }

    /// Synchronously claims single-flight leadership for demand-specific
    /// front-coded length decoding on `key`, returning a warm [`RetainedFlatDict`]
    /// or [`CachedFrontCodedLengthsEntry`] when already resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_lengths_flight_sync(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        cancel: &CancellationToken,
    ) -> VortexResult<LengthsFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(LengthsFlightAcquire::CachedFlat(entry));
            }
            if let Some(entry) = self
                .lengths_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(key, demand))
                .and_then(Weak::upgrade)
            {
                return Ok(LengthsFlightAcquire::CachedLengths(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .lengths_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(LengthsFlightAcquire::CachedFlat(entry));
                }
                if let Some(entry) = self
                    .lengths_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&(key, demand))
                    .and_then(Weak::upgrade)
                {
                    return Ok(LengthsFlightAcquire::CachedLengths(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(LengthsFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.lengths_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Asynchronously claims single-flight leadership for demand-specific
    /// front-coded length decoding on `key`, awaiting any active leader
    /// without blocking a worker thread.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    async fn acquire_lengths_flight_async(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        cancel: &CancellationToken,
    ) -> VortexResult<LengthsFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(LengthsFlightAcquire::CachedFlat(entry));
            }
            if let Some(entry) = self
                .lengths_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(key, demand))
                .and_then(Weak::upgrade)
            {
                return Ok(LengthsFlightAcquire::CachedLengths(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .lengths_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(LengthsFlightAcquire::CachedFlat(entry));
                }
                if let Some(entry) = self
                    .lengths_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&(key, demand))
                    .and_then(Weak::upgrade)
                {
                    return Ok(LengthsFlightAcquire::CachedLengths(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(LengthsFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.lengths_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait_async(Some(cancel)).await.map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Synchronously decodes only byte lengths, UTF-8 character lengths, and
    /// emptiness views for `values`, caching the result per `(FlatDictKey, demand)`
    /// with single-flight coalescing and without expanding a full [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded_lengths_sync(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        values: vortex::array::ArrayRef,
        dtype: vortex::array::dtype::DType,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self.acquire_lengths_flight_sync(key, demand, &cancel)? {
            LengthsFlightAcquire::CachedFlat(retained) => {
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            LengthsFlightAcquire::CachedLengths(entry) => {
                return Ok(varbinview_from_front_coded_lengths(&entry, dtype));
            }
            LengthsFlightAcquire::Leader(guard) => guard,
        };
        let entry = Arc::new(
            match build_front_coded_lengths(&values, &dtype, demand, exec_ctx, &self.attempt) {
                Ok(entry) => entry,
                Err(FrontCodedDecodeErr::FallbackToDefault) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
                }
                Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
            },
        );
        self.lengths_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((key, demand), Arc::downgrade(&entry));
        Ok(varbinview_from_front_coded_lengths(&entry, dtype))
    }

    /// Asynchronously decodes only byte lengths, UTF-8 character lengths, and
    /// emptiness views for `values`, caching the result per `(FlatDictKey, demand)`
    /// with single-flight coalescing and without expanding a full [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    async fn decode_front_coded_lengths_async(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        values: vortex::array::ArrayRef,
        dtype: vortex::array::dtype::DType,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self
            .acquire_lengths_flight_async(key, demand, &cancel)
            .await?
        {
            LengthsFlightAcquire::CachedFlat(retained) => {
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            LengthsFlightAcquire::CachedLengths(entry) => {
                return Ok(varbinview_from_front_coded_lengths(&entry, dtype));
            }
            LengthsFlightAcquire::Leader(guard) => guard,
        };
        let mut exec_ctx = session.create_execution_ctx();
        let entry = Arc::new(
            match build_front_coded_lengths(&values, &dtype, demand, &mut exec_ctx, &self.attempt) {
                Ok(entry) => entry,
                Err(FrontCodedDecodeErr::FallbackToDefault) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    return decode_front_coded_default_charged(
                        values,
                        &mut exec_ctx,
                        &self.attempt,
                    );
                }
                Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
            },
        );
        self.lengths_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((key, demand), Arc::downgrade(&entry));
        Ok(varbinview_from_front_coded_lengths(&entry, dtype))
    }

    /// Synchronously claims single-flight leadership for a cold [`FlatDictKey`]
    /// before decompression or prefix-scanning, waiting on any active leader
    /// and returning [`ColdFlightAcquire::Cached`] if the entry becomes
    /// resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_cold_flight_sync(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<ColdFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(ColdFlightAcquire::Cached(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .cold_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(ColdFlightAcquire::Cached(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(ColdFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.cold_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Asynchronously claims single-flight leadership for a cold
    /// [`FlatDictKey`] before decompression or prefix-scanning, awaiting any
    /// active leader without blocking a worker thread.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    async fn acquire_cold_flight_async(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<ColdFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(ColdFlightAcquire::Cached(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .cold_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(ColdFlightAcquire::Cached(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(ColdFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.cold_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait_async(Some(cancel)).await.map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Resolves the canonical [`FlatDictKey`] for `identity` in O(1) without
    /// inspecting dictionary values, returning whether `(object, segment_id)`
    /// was explicitly mapped in `dict_slices`.
    fn resolve_key_mapped(&self, identity: SegmentIdentity) -> (FlatDictKey, bool) {
        let mapped = self
            .dict_slices
            .read()
            .ok()
            .and_then(|guard| guard.get(&(identity.object, identity.segment_id)).copied());
        let is_mapped = mapped.is_some();
        let (col_id, dict_slice_id) = mapped.unwrap_or((identity.segment_id, identity.segment_id));
        (
            FlatDictKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                col_id,
                dict_slice_id,
            },
            is_mapped,
        )
    }

    /// Computes exact pre-allocation expanded byte size `(offsets + payload)`
    /// once on a cold `flat_dicts` miss.
    ///
    /// When `values` is a compressed leaf (not already canonical `VarBinView`),
    /// reserves canonical staging against `self.attempt`'s [`MemoryPool`]
    /// **before** decompressing to `VarBinView`, then walks the front-coded
    /// prefix headers so the exact expanded payload + offsets are reserved
    /// before [`build_flat_dict_from_front_coded`] allocates its target buffer.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if canonical staging admission or decompression
    /// fails.
    fn estimate_cold_miss(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<FrontCodedEstimate> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;

        let n = values.len();
        let offsets_bytes = n
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<u32>());
        let (canonical_values, staging_reservation, borrowed_source) = if let Some(source) =
            FrontCodedEncodedSource::try_borrow(values, exec_ctx)
        {
            (values.clone(), None, Some(source))
        } else {
            // Compressed values leaf: reserve canonical staging bytes BEFORE
            // decompressing so long-prefix compressed dictionaries cannot
            // allocate canonical staging outside the execution memory pool.
            let staging_est = usize::try_from(values.nbytes())
                .unwrap_or(0)
                .max(n.saturating_mul(std::mem::size_of::<u128>()));
            let mut staging_res = reserve_execution_before_alloc(
                &self.attempt,
                "bifrost-vortex-front-coded-staging",
                staging_est,
                "staging compressed front-coded dictionary",
            )?;
            self.immutable_file_cache.record_staged_varbinview_copy();
            let vbv = values.clone().execute::<VarBinViewArray>(exec_ctx)?;
            let actual_staging = usize::try_from(vbv.nbytes()).unwrap_or(staging_est);
            if let Some(ref mut res) = staging_res {
                let current = res.size();
                if actual_staging > current {
                    res.try_grow(actual_staging - current).map_err(|err| {
                            vortex::error::vortex_err!(
                                "query memory pool exhausted staging compressed front-coded dictionary: {err}"
                            )
                        })?;
                } else if actual_staging < current {
                    res.shrink(current - actual_staging);
                }
            }
            let buffers = vbv
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            let arr = vbv.clone().into_array();
            (
                arr,
                staging_res,
                Some(FrontCodedEncodedSource::VarBinView { vbv, buffers }),
            )
        };

        let Some(source) = borrowed_source else {
            let fallback_est = usize::try_from(canonical_values.nbytes())
                .unwrap_or(0)
                .saturating_mul(2)
                .max(n.saturating_mul(16));
            let estimated_bytes = std::mem::size_of::<FlatDict>()
                .saturating_add(offsets_bytes)
                .saturating_add(fallback_est);
            return Ok(FrontCodedEstimate::Ready {
                estimated_bytes,
                precomputed_payload_bytes: None,
                precomputed_validity: None,
                has_nulls: false,
                canonical_values,
                staging_reservation,
            });
        };

        let (payload_bytes, precomputed_payload_bytes, precomputed_validity, has_nulls) =
            if let Ok(mask) = source.validity_mask(exec_ctx) {
                let has_nulls = !mask.all_true();
                self.immutable_file_cache.record_prefix_scan();
                if let Some(exact) = estimate_front_coded_expanded_payload_bytes(&source, &mask) {
                    if u32::try_from(exact).is_err() {
                        return Ok(FrontCodedEstimate::FallbackToDefault);
                    }
                    (exact, Some(exact), Some(mask), has_nulls)
                } else {
                    let fallback_est = usize::try_from(canonical_values.nbytes())
                        .unwrap_or(0)
                        .saturating_mul(2);
                    (fallback_est, None, Some(mask), has_nulls)
                }
            } else {
                let fallback_est = usize::try_from(canonical_values.nbytes())
                    .unwrap_or(0)
                    .saturating_mul(2);
                (fallback_est, None, None, false)
            };
        drop(source);
        let struct_bytes = if has_nulls {
            std::mem::size_of::<NullableFlatDict>()
        } else {
            std::mem::size_of::<FlatDict>()
        };
        let validity_bytes = if has_nulls { n.div_ceil(8) } else { 0 };
        let entry_hashes_bytes = if has_nulls {
            n.saturating_mul(std::mem::size_of::<u64>())
        } else {
            0
        };
        let estimated_bytes = struct_bytes
            .saturating_add(offsets_bytes)
            .saturating_add(validity_bytes)
            .saturating_add(entry_hashes_bytes)
            .saturating_add(payload_bytes);
        Ok(FrontCodedEstimate::Ready {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            has_nulls,
            canonical_values,
            staging_reservation,
        })
    }
}

impl vortex::layout::layouts::dict::FrontCodedDictCache for FrontCodedDictCache {
    /// Synchronously decodes a front-coded dictionary values array into a
    /// zero-copy `VarBinArray` backed by a cached or execution-pool-charged
    /// [`FlatDict`], reserving namespace or execution memory **before**
    /// allocating the expanded payload and offsets.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded(
        &self,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let dtype = values.dtype().clone();
        let Some(identity) = extract_segment_identity_from_array(&values) else {
            self.immutable_file_cache.record_legacy_dict_fallback();
            return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
        };
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if is_mapped && let Some(demand) = self.attempt.length_only_demand(key.col_id) {
            return self.decode_front_coded_lengths_sync(key, demand, values, dtype, exec_ctx);
        }
        if is_mapped && self.attempt.is_hash_only_col(key.col_id) {
            self.record_hash_only_front_coded_key(key)?;
            return Ok(values);
        }
        if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
            let entry = self.decode_front_coded_fingerprints_sync(&values, exec_ctx)?;
            return varbinview_from_front_coded_fingerprints_emptiness(
                &entry,
                dtype,
                &self.attempt,
            );
        }
        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self.acquire_cold_flight_sync(key, &cancel)? {
            ColdFlightAcquire::Cached(retained) => {
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            ColdFlightAcquire::Leader(guard) => guard,
        };
        let (
            estimated,
            precomputed_payload_bytes,
            precomputed_validity,
            has_nulls,
            canonical_values,
            staging_res,
        ) = match self.estimate_cold_miss(&values, exec_ctx)? {
            FrontCodedEstimate::Ready {
                estimated_bytes,
                precomputed_payload_bytes,
                precomputed_validity,
                has_nulls,
                canonical_values,
                staging_reservation,
            } => (
                estimated_bytes,
                precomputed_payload_bytes,
                precomputed_validity,
                has_nulls,
                canonical_values,
                staging_reservation,
            ),
            FrontCodedEstimate::FallbackToDefault => {
                self.immutable_file_cache.record_legacy_dict_fallback();
                return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
            }
        };
        if has_nulls {
            let outcome = match self
                .immutable_file_cache
                .try_get_or_insert_nullable_flat_dict_cancellable(
                    key,
                    estimated,
                    Some(&cancel),
                    || {
                        let nullable = build_nullable_flat_dict_from_front_coded(
                            &canonical_values,
                            exec_ctx,
                            precomputed_payload_bytes,
                            precomputed_validity.as_ref(),
                            &self.immutable_file_cache,
                        )?;
                        self.immutable_file_cache.record_flat_dict_build();
                        self.immutable_file_cache
                            .record_dictionary_build_for_key(key);
                        Ok(nullable)
                    },
                ) {
                Ok(outcome) => outcome,
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(vortex::error::vortex_err!(
                        "front-coded dictionary preparation cancelled"
                    ));
                }
                Err(CacheAdmissionError::Build(FrontCodedDecodeErr::FallbackToDefault)) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
                }
                Err(CacheAdmissionError::Build(FrontCodedDecodeErr::Vortex(err))) => {
                    return Err(err);
                }
            };
            let result = finish_nullable_front_coded_admission(
                outcome,
                estimated,
                dtype,
                &self.attempt,
                || {
                    let nullable = build_nullable_flat_dict_from_front_coded(
                        &canonical_values,
                        exec_ctx,
                        precomputed_payload_bytes,
                        precomputed_validity.as_ref(),
                        &self.immutable_file_cache,
                    )?;
                    self.immutable_file_cache.record_flat_dict_build();
                    self.immutable_file_cache
                        .record_dictionary_build_for_key(key);
                    Ok(nullable)
                },
            );
            drop(canonical_values);
            drop(staging_res);
            return match result {
                Ok(arr) => Ok(arr),
                Err(FrontCodedDecodeErr::FallbackToDefault) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    decode_front_coded_default_charged(values, exec_ctx, &self.attempt)
                }
                Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
            };
        }
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_flat_dict_cancellable(key, estimated, Some(&cancel), || {
                let flat = build_flat_dict_from_front_coded(
                    &canonical_values,
                    exec_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(flat)
            }) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            Err(CacheAdmissionError::Build(FrontCodedDecodeErr::FallbackToDefault)) => {
                self.immutable_file_cache.record_legacy_dict_fallback();
                return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
            }
            Err(CacheAdmissionError::Build(FrontCodedDecodeErr::Vortex(err))) => return Err(err),
        };
        let result = finish_front_coded_admission(outcome, estimated, dtype, &self.attempt, || {
            let flat = build_flat_dict_from_front_coded(
                &canonical_values,
                exec_ctx,
                precomputed_payload_bytes,
                precomputed_validity.as_ref(),
                &self.immutable_file_cache,
            )?;
            self.immutable_file_cache.record_flat_dict_build();
            self.immutable_file_cache
                .record_dictionary_build_for_key(key);
            Ok(flat)
        });
        drop(canonical_values);
        drop(staging_res);
        match result {
            Ok(arr) => Ok(arr),
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                self.immutable_file_cache.record_legacy_dict_fallback();
                decode_front_coded_default_charged(values, exec_ctx, &self.attempt)
            }
            Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
        }
    }

    /// Asynchronously decodes a front-coded dictionary values array using
    /// single-flight `ImmutableFileCache` admission with cancellation support
    /// and pre-allocation execution charging on namespace refusal.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded_async<'a>(
        &'a self,
        values: vortex::array::ArrayRef,
        session: &'a VortexSession,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = VortexResult<vortex::array::ArrayRef>> + Send + 'a>,
    > {
        use vortex::array::VortexSessionExecute as _;

        Box::pin(async move {
            let dtype = values.dtype().clone();
            let Some(identity) = extract_segment_identity_from_array(&values) else {
                self.immutable_file_cache.record_legacy_dict_fallback();
                let mut exec_ctx = session.create_execution_ctx();
                return decode_front_coded_default_charged(values, &mut exec_ctx, &self.attempt);
            };
            let (key, is_mapped) = self.resolve_key_mapped(identity);
            if is_mapped && let Some(demand) = self.attempt.length_only_demand(key.col_id) {
                return self
                    .decode_front_coded_lengths_async(key, demand, values, dtype, session)
                    .await;
            }
            if is_mapped && self.attempt.is_hash_only_col(key.col_id) {
                self.record_hash_only_front_coded_key(key)?;
                return Ok(values);
            }
            if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
                let mut exec_ctx = session.create_execution_ctx();
                let entry = self.decode_front_coded_fingerprints_sync(&values, &mut exec_ctx)?;
                return varbinview_from_front_coded_fingerprints_emptiness(
                    &entry,
                    dtype,
                    &self.attempt,
                );
            }
            let cancel = self.attempt.cancellation_token();
            let _leader_guard = match self.acquire_cold_flight_async(key, &cancel).await? {
                ColdFlightAcquire::Cached(retained) => {
                    return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
                }
                ColdFlightAcquire::Leader(guard) => guard,
            };
            let mut exec_ctx = session.create_execution_ctx();
            let (
                estimated,
                precomputed_payload_bytes,
                precomputed_validity,
                has_nulls,
                canonical_values,
                staging_res,
            ) = match self.estimate_cold_miss(&values, &mut exec_ctx)? {
                FrontCodedEstimate::Ready {
                    estimated_bytes,
                    precomputed_payload_bytes,
                    precomputed_validity,
                    has_nulls,
                    canonical_values,
                    staging_reservation,
                } => (
                    estimated_bytes,
                    precomputed_payload_bytes,
                    precomputed_validity,
                    has_nulls,
                    canonical_values,
                    staging_reservation,
                ),
                FrontCodedEstimate::FallbackToDefault => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    return decode_front_coded_default_charged(
                        values,
                        &mut exec_ctx,
                        &self.attempt,
                    );
                }
            };
            if has_nulls {
                let outcome = match self
                    .immutable_file_cache
                    .try_get_or_insert_nullable_flat_dict_async(
                        key,
                        estimated,
                        Some(&cancel),
                        || async {
                            let mut build_ctx = session.create_execution_ctx();
                            let nullable = build_nullable_flat_dict_from_front_coded(
                                &canonical_values,
                                &mut build_ctx,
                                precomputed_payload_bytes,
                                precomputed_validity.as_ref(),
                                &self.immutable_file_cache,
                            )?;
                            self.immutable_file_cache.record_flat_dict_build();
                            self.immutable_file_cache
                                .record_dictionary_build_for_key(key);
                            Ok(nullable)
                        },
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(CacheAdmissionError::Cancelled) => {
                        return Err(vortex::error::vortex_err!(
                            "front-coded dictionary preparation cancelled"
                        ));
                    }
                    Err(CacheAdmissionError::Build(FrontCodedDecodeErr::FallbackToDefault)) => {
                        self.immutable_file_cache.record_legacy_dict_fallback();
                        let mut fallback_ctx = session.create_execution_ctx();
                        return decode_front_coded_default_charged(
                            values,
                            &mut fallback_ctx,
                            &self.attempt,
                        );
                    }
                    Err(CacheAdmissionError::Build(FrontCodedDecodeErr::Vortex(err))) => {
                        return Err(err);
                    }
                };
                let mut refused_ctx = session.create_execution_ctx();
                let result = finish_nullable_front_coded_admission(
                    outcome,
                    estimated,
                    dtype,
                    &self.attempt,
                    || {
                        let nullable = build_nullable_flat_dict_from_front_coded(
                            &canonical_values,
                            &mut refused_ctx,
                            precomputed_payload_bytes,
                            precomputed_validity.as_ref(),
                            &self.immutable_file_cache,
                        )?;
                        self.immutable_file_cache.record_flat_dict_build();
                        self.immutable_file_cache
                            .record_dictionary_build_for_key(key);
                        Ok(nullable)
                    },
                );
                drop(canonical_values);
                drop(staging_res);
                return match result {
                    Ok(arr) => Ok(arr),
                    Err(FrontCodedDecodeErr::FallbackToDefault) => {
                        self.immutable_file_cache.record_legacy_dict_fallback();
                        let mut fallback_ctx = session.create_execution_ctx();
                        decode_front_coded_default_charged(values, &mut fallback_ctx, &self.attempt)
                    }
                    Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
                };
            }
            let outcome = match self
                .immutable_file_cache
                .try_get_or_insert_flat_dict_async(key, estimated, Some(&cancel), || async {
                    let mut build_ctx = session.create_execution_ctx();
                    let flat = build_flat_dict_from_front_coded(
                        &canonical_values,
                        &mut build_ctx,
                        precomputed_payload_bytes,
                        precomputed_validity.as_ref(),
                        &self.immutable_file_cache,
                    )?;
                    self.immutable_file_cache.record_flat_dict_build();
                    self.immutable_file_cache
                        .record_dictionary_build_for_key(key);
                    Ok(flat)
                })
                .await
            {
                Ok(outcome) => outcome,
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(vortex::error::vortex_err!(
                        "front-coded dictionary preparation cancelled"
                    ));
                }
                Err(CacheAdmissionError::Build(FrontCodedDecodeErr::FallbackToDefault)) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    let mut fallback_ctx = session.create_execution_ctx();
                    return decode_front_coded_default_charged(
                        values,
                        &mut fallback_ctx,
                        &self.attempt,
                    );
                }
                Err(CacheAdmissionError::Build(FrontCodedDecodeErr::Vortex(err))) => {
                    return Err(err);
                }
            };
            let mut refused_ctx = session.create_execution_ctx();
            let result =
                finish_front_coded_admission(outcome, estimated, dtype, &self.attempt, || {
                    let flat = build_flat_dict_from_front_coded(
                        &canonical_values,
                        &mut refused_ctx,
                        precomputed_payload_bytes,
                        precomputed_validity.as_ref(),
                        &self.immutable_file_cache,
                    )?;
                    self.immutable_file_cache.record_flat_dict_build();
                    self.immutable_file_cache
                        .record_dictionary_build_for_key(key);
                    Ok(flat)
                });
            drop(canonical_values);
            drop(staging_res);
            match result {
                Ok(arr) => Ok(arr),
                Err(FrontCodedDecodeErr::FallbackToDefault) => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    let mut fallback_ctx = session.create_execution_ctx();
                    decode_front_coded_default_charged(values, &mut fallback_ctx, &self.attempt)
                }
                Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
            }
        })
    }
}

#[async_trait::async_trait]
impl SegmentCache for CachedSegments {
    /// Returns segment `id` from [`ImmutableFileCache`] (Layer-1 post-wrapper
    /// segment cache, pinning its `ChargedEntry`) or falls back to
    /// [`RangeCache`], at the alignment it was stored at.
    ///
    /// # Errors
    ///
    /// Never fails; a segment not cached is `None`.
    async fn get(&self, id: SegmentId) -> VortexResult<Option<ByteBuffer>> {
        if let (Some(file_cache), Some(tenant_id)) = (&self.immutable_file_cache, self.tenant)
            && let Some(entry) = file_cache.get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id,
                object: self.object,
                segment_id: *id,
            })
        {
            return Ok(Some(pin_charged_unwrapped_segment(
                entry,
                tenant_id,
                self.object,
                *id,
            )));
        }
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        Ok(cache
            .get_segment_arc(&self.path, *id)
            .map(|(bytes, alignment, origin)| {
                let align = Alignment::new(alignment);
                if !bytes.is_empty()
                    && let Some((path_hash, file_offset)) = origin
                    && align.is_ptr_aligned(bytes.as_ptr())
                {
                    let base_ptr = bytes.as_ptr().addr();
                    let base_len = bytes.len();
                    let storage_origin = StorageOrigin {
                        path_hash,
                        file_offset,
                        base_ptr,
                        base_len,
                    };
                    let owner = match self.tenant {
                        Some(tenant_id) => SegmentExternalOwner::from_bytes_with_identity(
                            bytes,
                            storage_origin,
                            SegmentIdentity {
                                tenant_id,
                                object: self.object,
                                segment_id: *id,
                            },
                        ),
                        None => SegmentExternalOwner::from_bytes(bytes, storage_origin),
                    };
                    ByteBuffer::from_external_owner(owner, align)
                } else {
                    let raw = ByteBuffer::from(bytes).aligned(align);
                    match self.tenant {
                        Some(tenant_id) => SegmentExternalOwner::tag_buffer(
                            raw,
                            SegmentIdentity {
                                tenant_id,
                                object: self.object,
                                segment_id: *id,
                            },
                            path_hash_of(self.path.as_ref()),
                        ),
                        None => raw,
                    }
                }
            }))
    }

    /// Caches raw segment `id` in [`RangeCache`] when `cache_writes` is
    /// enabled. Post-wrapper Layer-1 segments are admitted exclusively after
    /// Zstd unwrap inside [`ImmutableSegmentUnwrapCache`].
    ///
    /// # Errors
    ///
    /// Never fails; a segment refused by the cache ceiling or Oracle memory
    /// root is left uncached.
    async fn put(&self, id: SegmentId, buffer: ByteBuffer) -> VortexResult<()> {
        if self.cache_writes
            && let Some(cache) = &self.cache
        {
            cache.put_segment_buffer_arc(&self.path, *id, buffer);
        }
        Ok(())
    }

    fn tag_segment(&self, id: SegmentId, buffer: ByteBuffer) -> ByteBuffer {
        let Some(tenant_id) = self.tenant else {
            return buffer;
        };
        SegmentExternalOwner::tag_buffer(
            buffer,
            SegmentIdentity {
                tenant_id,
                object: self.object,
                segment_id: *id,
            },
            path_hash_of(self.path.as_ref()),
        )
    }
}

/// A cache-only [`SegmentSource`] backed by [`ImmutableFileCache`] and
/// [`RangeCache::peek_segment_arc`].
///
/// Used during single-pass `ScanSizer` pruning so speculative zone-map and
/// `wyrd.bloom.v2` probes never trigger remote object-store IO or inflate
/// `RangeCache` hit/miss counters. A cache miss returns an error so the caller
/// fails open (keeps the file) for execution to fetch and cache the segment.
struct CacheOnlySegments {
    /// The node's byte cache.
    cache: Arc<RangeCache>,
    /// Optional unified [`ImmutableFileCache`] checked before `cache`.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Owning tenant scoping [`ImmutableFileCache`] lookups.
    tenant: Option<DataTenantId>,
    /// Immutable 32-byte object identity derived from `path`.
    object: ObjectIdentity,
    /// The object's normalized path in the cache.
    path: Arc<str>,
}

impl SegmentSource for CacheOnlySegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        if let (Some(file_cache), Some(tenant_id)) = (&self.immutable_file_cache, self.tenant)
            && let Some(entry) = file_cache.get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id,
                object: self.object,
                segment_id: *id,
            })
        {
            return std::future::ready(Ok(BufferHandle::new_host(pin_charged_unwrapped_segment(
                entry,
                tenant_id,
                self.object,
                *id,
            ))))
            .boxed();
        }
        let hit = self.cache.peek_segment_arc(&self.path, *id);
        let result = match hit {
            Some((bytes, alignment)) => {
                let raw = ByteBuffer::from(bytes).aligned(Alignment::new(alignment));
                let tagged = match self.tenant {
                    Some(tenant_id) => SegmentExternalOwner::tag_buffer(
                        raw,
                        SegmentIdentity {
                            tenant_id,
                            object: self.object,
                            segment_id: *id,
                        },
                        path_hash_of(self.path.as_ref()),
                    ),
                    None => raw,
                };
                Ok(BufferHandle::new_host(tagged))
            }
            None => Err(vortex::error::vortex_err!(
                "segment {} not cached in RangeCache",
                *id
            )),
        };
        std::future::ready(result).boxed()
    }
}

/// Byte ceiling for the process-level cross-query opened `VortexFile` /
/// `LayoutReader` cache (32 MiB, weighed by estimated retained bytes and
/// charged to [`OracleMetadataResources`]).
const OPENED_VORTEX_FILE_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// One validated, immutable warehouse [`VortexFile`] cached across queries for
/// a specific `(path, tenant)`.
///
/// Holds the opened `VortexFile`, its cached footer/seal metadata handle for
/// execution reuse via [`OpenedFileMetadataCache`], its cache-only sizing
/// `VortexFile` view, its verified sealed storage schema, and its Oracle
/// metadata memory reservation. Sizing `LayoutReader`s are built ephemerally
/// per query from `sizing_file` so lazily decoded zone maps are never retained
/// across queries without accounting.
pub(crate) struct CachedOpenedVortexFile {
    /// The opened `VortexFile`, backed by [`CacheOnlySegments`] when a
    /// [`RangeCache`] is attached so it never pins the initial tail-read
    /// buffer or issues object-store IO during `ScanSizer` pruning.
    file: Arc<VortexFile>,
    /// Pre-built execution-facing [`FileMetadata`] handle sharing this entry's
    /// [`MetadataReservation`] so `OpenedFileMetadataCache::get` serves hits
    /// with a single `Arc::clone` and zero heap allocation.
    file_metadata: Arc<dyn FileMetadata>,
    /// Sealed storage schema validated for the entry's [`DataTenantId`].
    storage_schema: SchemaRef,
    /// Precomputed per-column sizing and pruning metadata derived once from
    /// the validated footer.
    sizing_summary: crate::vortex::evidence::VortexFileSizingSummary,
    /// Precomputed `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// dictionary-slice coordinates collected once per immutable opened file
    /// so warm opens never re-walk the root layout tree.
    dict_slice_coords: Arc<[DictSliceCoordEntry]>,
    /// Object metadata recorded when this entry was validated.
    object_meta: ObjectMeta,
    /// Weak handle to the owning [`FileMetadataCache`] so distinct or dropped
    /// storage instances never alias cached entries.
    owner: Weak<FileMetadataCache>,
    /// Retained bytes charged to the Oracle metadata memory ledger.
    charged_bytes: usize,
    /// Prepared file and granule statistics index published once resolved via
    /// a live governed scan, shared with [`ChargedOpenedFileMetadata`].
    prepared_index: Arc<OnceLock<Arc<ChargedEntry<PreparedFileIndex>>>>,
    /// Shared memory ledger reservation held while any `Arc` owner (either
    /// this entry or a handed-out [`ChargedOpenedFileMetadata`]) retains it.
    _reservation: Option<Arc<MetadataReservation>>,
}

impl fmt::Debug for CachedOpenedVortexFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedOpenedVortexFile")
            .field("file_size", &self.object_meta.size)
            .field("charged_bytes", &self.charged_bytes)
            .finish_non_exhaustive()
    }
}

impl CachedOpenedVortexFile {
    /// Returns the cached [`VortexFile`].
    #[must_use]
    pub(crate) fn file(&self) -> &VortexFile {
        &self.file
    }

    /// Builds an ephemeral cache-only [`LayoutReaderRef`] for one `ScanSizer`
    /// pass from the cached footer.
    ///
    /// Building per query avoids retaining lazily decoded zone maps across
    /// queries outside the memory ledger while still reusing the parsed footer
    /// and [`RangeCache`] segments without object-store IO.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error if the layout reader cannot be constructed.
    #[cfg(test)]
    pub(crate) fn sizing_reader(&self) -> VortexResult<LayoutReaderRef> {
        self.file.layout_reader()
    }

    /// Returns the validated sealed storage schema.
    #[must_use]
    pub(crate) fn storage_schema(&self) -> &SchemaRef {
        &self.storage_schema
    }

    /// Returns the retained [`PreparedFileIndex`] resolved at file opening, if available.
    #[must_use]
    pub(crate) fn prepared_index(&self) -> Option<&Arc<ChargedEntry<PreparedFileIndex>>> {
        self.prepared_index.get()
    }

    /// Publishes `index` onto this shared opened-file entry and its
    /// [`ChargedOpenedFileMetadata`] handle when not already attached.
    pub(crate) fn attach_prepared_index(&self, index: Arc<ChargedEntry<PreparedFileIndex>>) {
        let _ = self.prepared_index.set(index);
    }

    /// Returns the precomputed per-column sizing and pruning summary.
    #[must_use]
    pub(crate) fn sizing_summary(&self) -> &crate::vortex::evidence::VortexFileSizingSummary {
        &self.sizing_summary
    }

    /// Returns the cached `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// coordinates collected once when this immutable file was first opened.
    #[must_use]
    pub(crate) fn dict_slice_coords(&self) -> &[DictSliceCoordEntry] {
        &self.dict_slice_coords
    }

    /// Returns the retained bytes charged to the Oracle metadata ledger.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }
}

/// Bounded, ledger-charged cross-query cache of validated [`VortexFile`]s and
/// their [`CachedVortexMetadata`] handles, keyed strictly by
/// `(normalized_path, DataTenantId)`.
struct OpenedVortexFileCache {
    /// Cached opened files weighed by `charged_bytes`.
    entries: mini_moka::sync::Cache<(String, DataTenantId), Arc<CachedOpenedVortexFile>>,
}

impl OpenedVortexFileCache {
    /// Creates an empty bounded cache up to [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    fn new() -> Self {
        let entries = mini_moka::sync::Cache::builder()
            .max_capacity(OPENED_VORTEX_FILE_CACHE_BYTES)
            .weigher(|_, entry: &Arc<CachedOpenedVortexFile>| {
                u32::try_from(entry.charged_bytes).unwrap_or(u32::MAX)
            })
            .build();
        Self { entries }
    }

    /// Returns the cached opened file for `(path, tenant)` if it belongs to
    /// `owner` and matches `size`.
    fn get(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &Path,
        tenant: DataTenantId,
        size: u64,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        self.get_by_str(owner, path.as_ref(), tenant, size)
    }

    /// Returns the cached opened file for normalized `(path, tenant)` if it
    /// belongs to `owner` and matches `size`.
    fn get_by_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
        size: u64,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.get_for_owner_str(owner, path, tenant)?;
        if entry.object_meta.size == size {
            metrics::counter!("bifrost_vortex_file_cache_hits_total").increment(1);
            Some(entry)
        } else {
            None
        }
    }

    /// Returns the cached opened file for `(path, tenant)` if it belongs to
    /// `owner`, leaving `ObjectMeta` validation to the caller.
    fn get_for_owner(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &Path,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        self.get_for_owner_str(owner, path.as_ref(), tenant)
    }

    /// Returns the cached opened file for normalized `(path, tenant)` if it
    /// belongs to `owner`, using a zero-atomic pointer comparison against the
    /// live `owner` `Arc`.
    fn get_for_owner_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.entries.get(&(path.to_owned(), tenant))?;
        // `owner` is a live `&Arc`, and `entry.owner` holds a `Weak` keeping its
        // `ArcInner` allocation address unique until dropped, so pointer equality
        // is exact without bumping `owner`'s weak refcount across cores.
        if std::ptr::eq(entry.owner.as_ptr(), Arc::as_ptr(owner)) {
            Some(entry)
        } else {
            None
        }
    }

    /// Inserts a validated `entry` for `(path, tenant)`.
    fn insert(&self, path: &Path, tenant: DataTenantId, entry: Arc<CachedOpenedVortexFile>) {
        self.entries
            .insert((path.as_ref().to_owned(), tenant), entry);
    }

    /// Evicts one `(path, tenant)` entry and flushes pending maintenance so
    /// tests can verify shared-owner reservation lifetime deterministically.
    #[cfg(test)]
    fn invalidate_and_sync(&self, path: &Path, tenant: DataTenantId) {
        use mini_moka::sync::ConcurrentCacheExt as _;

        self.entries.invalidate(&(path.as_ref().to_owned(), tenant));
        self.entries.sync();
    }
}

/// Immutable cross-query resident entry for one front-coded dictionary's
/// 16-byte-per-code fingerprint table and compressed source array, governed
/// strictly by [`OracleMetadataResources`].
///
/// Retains zero query-execution [`MemoryReservation`] handles so individual
/// query pools settle to `0` immediately upon completion while subsequent
/// queries reuse the fingerprint table with zero rebuilds and zero flat-dict
/// expansion. Its retained bytes are charged to the shared Oracle metadata
/// ledger via [`MetadataReservation`] and remain charged until both the cache
/// and all warm borrowers drop their `Arc` handles.
#[derive(Debug)]
pub(crate) struct ResidentFrontCodedFingerprints {
    /// Shared immutable 16-byte-per-code fingerprint table.
    table: Arc<DictFingerprintTable>,
    /// Original front-coded source array retained for O(1) deferred
    /// single-block exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""`, if duplicates exist.
    extra_empty_codes: Option<Arc<[u32]>>,
    /// Exact retained byte weight for this resident entry (table + compressed
    /// source + resident struct + `Arc` header + slot metadata).
    #[cfg(test)]
    charged_bytes: usize,
    /// Oracle metadata ledger reservation released when the cache and every
    /// warm borrower drop their `Arc<ResidentFrontCodedFingerprints>`.
    _reservation: MetadataReservation,
}

/// Internal LRU slot inside [`FrontCodedFingerprintsStore`].
struct ResidentFingerprintSlot {
    /// Resident fingerprint entry holding its [`MetadataReservation`].
    entry: Arc<ResidentFrontCodedFingerprints>,
    /// Monotonic access tick for LRU eviction when `OracleMetadataResources`
    /// refuses a new admission under memory pressure.
    last_access: u64,
}

/// Mutable state owned directly by an [`ImmutableFileCache`]'s
/// [`FrontCodedFingerprintsStore`].
struct FrontCodedFingerprintsStoreState {
    /// Resident entries keyed by [`FlatDictKey`].
    entries: HashMap<FlatDictKey, ResidentFingerprintSlot>,
    /// Oracle metadata ledger reservation covering `entries`'s backing
    /// `hashbrown` bucket and control-byte capacity.
    map_reservation: Option<MetadataReservation>,
    /// Currently reserved `entries` map capacity byte charge.
    map_reserved_bytes: usize,
    /// Monotonic access counter for LRU ordering.
    clock: u64,
}

/// Per-[`ImmutableFileCache`] ledger-governed cross-query store of immutable
/// 16-byte-per-code front-coded dictionary fingerprint tables.
///
/// Owned directly as a field on [`ImmutableFileCache`] (with zero global outer
/// map), so clearing or dropping an [`ImmutableFileCache`] deterministically
/// releases all resident entries, `HashMap` bucket capacity, and
/// [`MetadataReservation`]s without waiting for any subsequent cache operation.
/// Every resident entry and `HashMap` capacity growth holds an exact
/// [`MetadataReservation`] from [`OracleMetadataResources`]; under memory
/// pressure, least-recently-used entries are evicted and their reservations
/// dropped before retrying admission.
pub(crate) struct FrontCodedFingerprintsStore {
    /// Synchronized LRU table of governed resident entries.
    state: std::sync::Mutex<FrontCodedFingerprintsStoreState>,
}

impl FrontCodedFingerprintsStore {
    /// Creates an empty ledger-governed fingerprint store.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(FrontCodedFingerprintsStoreState {
                entries: HashMap::new(),
                map_reservation: None,
                map_reserved_bytes: 0,
                clock: 0,
            }),
        }
    }

    /// Returns the conservative `hashbrown` power-of-two bucket + control-byte
    /// allocation size for `cap` entries.
    const fn map_capacity_bytes(cap: usize) -> usize {
        if cap == 0 {
            return 0;
        }
        cap.saturating_mul(8)
            .div_ceil(7)
            .next_power_of_two()
            .saturating_mul(
                std::mem::size_of::<(FlatDictKey, ResidentFingerprintSlot)>().saturating_add(1),
            )
            .saturating_add(16)
    }

    /// Computes exact resident byte charge for one entry (fingerprint table +
    /// compressed source array + resident struct + `Arc` header + slot).
    const fn entry_charged_bytes(table_bytes: usize, raw_nbytes: usize) -> usize {
        table_bytes
            .saturating_add(raw_nbytes)
            .saturating_add(std::mem::size_of::<ResidentFrontCodedFingerprints>())
            .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<ResidentFingerprintSlot>())
    }

    /// Returns the resident fingerprint entry for `key`, updating its LRU tick.
    fn get(&self, key: FlatDictKey) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_tick = guard.clock.wrapping_add(1);
        guard.clock = next_tick;
        let slot = guard.entries.get_mut(&key)?;
        slot.last_access = next_tick;
        Some(Arc::clone(&slot.entry))
    }

    /// Evicts the least-recently-used resident entry, resetting `entries` and
    /// dropping `map_reservation` if the store becomes empty, and returns
    /// `true` if an entry was evicted.
    fn evict_one_lru(state: &mut FrontCodedFingerprintsStoreState) -> bool {
        let victim = state
            .entries
            .iter()
            .min_by_key(|(_, slot)| slot.last_access)
            .map(|(&k, _)| k);
        let Some(victim_key) = victim else {
            return false;
        };
        let evicted = state.entries.remove(&victim_key);
        drop(evicted);
        if state.entries.is_empty() {
            state.entries = HashMap::new();
            state.map_reservation = None;
            state.map_reserved_bytes = 0;
        }
        true
    }

    /// Admits `(table, raw_encoded)` under `resources`, charging both the entry
    /// and any `HashMap` capacity growth against
    /// [`OracleMetadataResources::try_reserve_metadata`].
    ///
    /// Evicts least-recently-used entries under memory pressure; if the ledger
    /// still refuses admission, skips cross-query caching cleanly so the active
    /// query proceeds with its query-pool entry.
    fn insert_governed(
        &self,
        key: FlatDictKey,
        table: Arc<DictFingerprintTable>,
        raw_encoded: vortex::array::ArrayRef,
        empty_code: Option<u32>,
        extra_empty_codes: Option<Arc<[u32]>>,
        resources: &OracleMetadataResources,
    ) {
        let extra_empty_bytes = extra_empty_codes
            .as_deref()
            .map_or(0, |s| s.len().saturating_mul(std::mem::size_of::<u32>()));
        let charged_bytes = Self::entry_charged_bytes(
            table.retained_bytes().saturating_add(extra_empty_bytes),
            usize::try_from(raw_encoded.nbytes()).unwrap_or(0),
        );
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.entries.contains_key(&key) {
            return;
        }

        // Reserve entry bytes first, evicting LRU entries if the ledger is full.
        let entry_reservation = loop {
            if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                break res;
            }
            if !Self::evict_one_lru(&mut guard) {
                return;
            }
        };

        // Ensure HashMap capacity growth is charged to `resources` BEFORE
        // growing the map.
        if guard.entries.len() >= guard.entries.capacity() {
            let next_cap = guard.entries.capacity().saturating_mul(2).max(8);
            let next_map_bytes = Self::map_capacity_bytes(next_cap);
            let new_map_res = loop {
                if let Ok(res) = resources.try_reserve_metadata(next_map_bytes) {
                    break res;
                }
                if !Self::evict_one_lru(&mut guard) {
                    drop(entry_reservation);
                    return;
                }
            };
            let needed = next_cap.saturating_sub(guard.entries.len());
            guard.entries.reserve(needed);
            guard.map_reservation = Some(new_map_res);
            guard.map_reserved_bytes = next_map_bytes;
        }

        let next_tick = guard.clock.wrapping_add(1);
        guard.clock = next_tick;
        guard.entries.insert(
            key,
            ResidentFingerprintSlot {
                entry: Arc::new(ResidentFrontCodedFingerprints {
                    table,
                    raw_encoded,
                    empty_code,
                    extra_empty_codes,
                    #[cfg(test)]
                    charged_bytes,
                    _reservation: entry_reservation,
                }),
                last_access: next_tick,
            },
        );
    }

    /// Clears every resident entry and releases the backing `HashMap` capacity
    /// and [`MetadataReservation`]s synchronously outside the lock.
    pub(crate) fn clear(&self) {
        let (drained_entries, drained_map_res) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entries = std::mem::take(&mut guard.entries);
            let map_res = guard.map_reservation.take();
            guard.map_reserved_bytes = 0;
            (entries, map_res)
        };
        drop(drained_entries);
        drop(drained_map_res);
    }

    /// Returns the total resident bytes (entries + `HashMap` capacity)
    /// currently charged by this store.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_bytes(&self) -> usize {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries_bytes: usize = guard
            .entries
            .values()
            .map(|slot| slot.entry.charged_bytes)
            .sum();
        entries_bytes.saturating_add(guard.map_reserved_bytes)
    }

    /// Returns the number of resident fingerprint entries currently cached.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }
}

/// Returns the process-level bounded cross-query [`OpenedVortexFileCache`].
fn opened_vortex_file_cache() -> &'static OpenedVortexFileCache {
    /// Process-wide singleton backing [`opened_vortex_file_cache`].
    static CACHE: OnceLock<OpenedVortexFileCache> = OnceLock::new();
    CACHE.get_or_init(OpenedVortexFileCache::new)
}

/// Test-only counter recording how many physical scan metadata lookups hit
/// [`OpenedVortexFileCache`] through [`OpenedFileMetadataCache`].
#[cfg(test)]
static EXEC_OPENED_FILE_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Estimates heap bytes retained by one Arrow [`Field`] and any nested
/// children.
fn estimate_field_bytes(field: &Field) -> usize {
    let mut bytes = std::mem::size_of::<Field>().saturating_add(field.name().len());
    for (k, v) in field.metadata() {
        bytes = bytes.saturating_add(k.len()).saturating_add(v.len());
    }
    match field.data_type() {
        DataType::Struct(fields) => {
            for child in fields {
                bytes = bytes.saturating_add(estimate_field_bytes(child));
            }
        }
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::FixedSizeList(child, _)
        | DataType::ListView(child)
        | DataType::LargeListView(child)
        | DataType::Map(child, _) => {
            bytes = bytes.saturating_add(estimate_field_bytes(child));
        }
        DataType::Union(fields, _) => {
            for (_, child) in fields.iter() {
                bytes = bytes.saturating_add(estimate_field_bytes(child));
            }
        }
        _ => {}
    }
    bytes
}

/// Estimates heap bytes retained by one sealed Arrow [`SchemaRef`].
fn estimate_schema_bytes(schema: &SchemaRef) -> usize {
    let mut bytes = std::mem::size_of::<arrow::datatypes::Schema>();
    for (k, v) in schema.metadata() {
        bytes = bytes.saturating_add(k.len()).saturating_add(v.len());
    }
    for field in schema.fields() {
        bytes = bytes.saturating_add(estimate_field_bytes(field));
    }
    bytes
}

/// Test-only counter recording how many times [`collect_dict_slice_coords`]
/// walked a Vortex file's root layout tree.
#[cfg(test)]
static COLLECT_DICT_SLICE_COORDS_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Estimates actual retained metadata bytes for one [`CachedOpenedVortexFile`].
///
/// Reuses [`CachedVortexMetadata::memory_size`] (footer + seal metadata
/// segments), adds the retained sealed Arrow schema allocation, the entry's
/// fixed inline struct size (which already includes `VortexFileSizingSummary`),
/// `sizing_summary`'s heap allocations, and the cached dictionary-slice
/// coordinate table.
fn estimate_opened_file_bytes(
    cached_metadata: &CachedVortexMetadata,
    storage_schema: &SchemaRef,
    sizing_summary: &crate::vortex::evidence::VortexFileSizingSummary,
    dict_slice_coords: &[DictSliceCoordEntry],
) -> usize {
    std::mem::size_of::<CachedOpenedVortexFile>()
        .saturating_add(FileMetadata::memory_size(cached_metadata))
        .saturating_add(estimate_schema_bytes(storage_schema))
        .saturating_add(sizing_summary.estimated_heap_bytes())
        .saturating_add(
            dict_slice_coords
                .len()
                .saturating_mul(std::mem::size_of::<DictSliceCoordEntry>()),
        )
}

/// Execution-facing [`FileMetadata`] wrapper that binds [`CachedVortexMetadata`]
/// to its shared [`MetadataReservation`] before handing it to `VortexOpener`.
///
/// Delegating [`FileMetadata::as_any`] to `cached_metadata` preserves
/// downstream `downcast_ref::<CachedVortexMetadata>()` while guaranteeing that
/// cache eviction cannot release the Oracle metadata ledger charge while an
/// active scan still holds the metadata.
struct ChargedOpenedFileMetadata {
    /// Cached footer and seal metadata segments.
    cached_metadata: Arc<CachedVortexMetadata>,
    /// Shared once-cell publishing the [`PreparedFileIndex`] to opener
    /// consumers as soon as a live governed scan prepares it.
    prepared_index: Arc<OnceLock<Arc<ChargedEntry<PreparedFileIndex>>>>,
    /// Shared memory ledger reservation kept alive until the last owner drops.
    _reservation: Option<Arc<MetadataReservation>>,
}

impl FileMetadata for ChargedOpenedFileMetadata {
    fn as_any(&self) -> &dyn std::any::Any {
        self.cached_metadata.as_any()
    }

    fn memory_size(&self) -> usize {
        self.cached_metadata.memory_size()
    }

    fn extra_info(&self) -> datafusion::common::HashMap<String, String> {
        let mut info = self.cached_metadata.extra_info();
        if let Some(idx) = self.prepared_index.get() {
            info.insert(
                "wyrd.prepared_index.columns".to_owned(),
                idx.value().columns.len().to_string(),
            );
        }
        info
    }
}

/// Execution-facing [`FileMetadataCache`] adapter that consults the validated
/// cross-query [`OpenedVortexFileCache`] for `tenant` before falling back to
/// the node's [`FileMetadataCache`].
///
/// Connecting this adapter to [`VortexSource::with_file_metadata_cache`] lets
/// physical scans reuse cached `Footer` and `MetadataSegments` directly from
/// [`OpenedVortexFileCache`] across queries (even after ordinary footer-cache
/// eviction) while keeping per-query metrics, `cache_writes`, and the
/// [`MetadataReservation`] lifetime intact.
struct OpenedFileMetadataCache {
    /// The node's underlying footer cache, also used as the ownership scope
    /// key for [`OpenedVortexFileCache`].
    inner: Arc<FileMetadataCache>,
    /// Authenticated tenant scoping every [`OpenedVortexFileCache`] lookup.
    tenant: DataTenantId,
}

impl Cache<Path, CachedFileMetadataEntry> for OpenedFileMetadataCache {
    /// Returns the cached entry from [`OpenedVortexFileCache`] for
    /// `(key, self.tenant)` if present, otherwise delegates to `self.inner`.
    fn get(&self, key: &Path) -> Option<CachedFileMetadataEntry> {
        if let Some(entry) = opened_vortex_file_cache().get_for_owner(&self.inner, key, self.tenant)
        {
            metrics::counter!("bifrost_vortex_file_cache_exec_hits_total").increment(1);
            #[cfg(test)]
            EXEC_OPENED_FILE_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::trace!(
                prepared_index_present = entry.prepared_index().is_some(),
                "reusing cached opened VortexFile metadata"
            );
            let object_meta = entry.object_meta.clone();
            return Some(CachedFileMetadataEntry::new(
                object_meta,
                Arc::clone(&entry.file_metadata),
            ));
        }
        self.inner.get(key)
    }

    /// Delegates footer insertion to `self.inner`.
    fn put(&self, key: &Path, value: CachedFileMetadataEntry) -> Option<CachedFileMetadataEntry> {
        self.inner.put(key, value)
    }

    /// Delegates entry removal to `self.inner`.
    fn remove(&self, key: &Path) -> Option<CachedFileMetadataEntry> {
        self.inner.remove(key)
    }

    /// Reports whether `key` is cached in [`OpenedVortexFileCache`] or
    /// `self.inner`.
    fn contains_key(&self, key: &Path) -> bool {
        opened_vortex_file_cache()
            .get_for_owner(&self.inner, key, self.tenant)
            .is_some()
            || self.inner.contains_key(key)
    }

    /// Delegates cached entry count to `self.inner`.
    fn len(&self) -> usize {
        self.inner.len()
    }

    /// Delegates cache clearing to `self.inner`.
    fn clear(&self) {
        self.inner.clear();
    }

    /// Names the adapter in `DataFusion` diagnostics.
    fn name(&self) -> String {
        "BifrostOpenedVortexMetadataCache".to_owned()
    }

    /// Delegates configured byte limit to `self.inner`.
    fn cache_limit(&self) -> usize {
        self.inner.cache_limit()
    }

    /// Delegates limit updates to `self.inner`.
    fn update_cache_limit(&self, limit: usize) {
        self.inner.update_cache_limit(limit);
    }

    /// Delegates cache TTL to `self.inner`.
    fn cache_ttl(&self) -> Option<Duration> {
        self.inner.cache_ttl()
    }

    /// Delegates TTL updates to `self.inner`.
    fn update_cache_ttl(&self, ttl: Option<Duration>) {
        self.inner.update_cache_ttl(ttl);
    }

    /// Delegates table entry invalidation to `self.inner`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `self.inner`.
    fn drop_table_entries(&self, table_ref: &TableReference) -> DataFusionResult<()> {
        self.inner.drop_table_entries(table_ref)
    }

    /// Delegates entry listing to `self.inner`.
    fn list_entries(&self) -> DfHashMap<Path, CacheEntryInfo<CachedFileMetadataEntry>> {
        self.inner.list_entries()
    }
}

/// Collects `(object, values_segment_id) -> (col_id, dict_slice_id)`
/// coordinates across `root_layout`'s top-level columns using stable Iceberg
/// `PARQUET:field_id`s when `sealed_schema` is present, unwrapping any
/// enclosing `Chunked` or `Zoned` root layouts so every column segment is
/// mapped to its true `(col_id, dict_slice_id)`.
fn collect_dict_slice_coords(
    root_layout: &vortex::layout::LayoutRef,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    object: ObjectIdentity,
) -> Vec<DictSliceCoordEntry> {
    /// Recursively walks a column layout tree and records `(object, segment_id)`
    /// coordinates for every leaf segment under each `Dict` values child.
    fn walk_col(
        layout: &vortex::layout::LayoutRef,
        col_id: u32,
        object: ObjectIdentity,
        slice_idx: &mut u32,
        out: &mut Vec<DictSliceCoordEntry>,
    ) {
        if layout.is::<DictLayoutTag>() {
            let current_slice = *slice_idx;
            *slice_idx = slice_idx.saturating_add(1);
            if let Ok(children) = layout.children()
                && let Some(values_layout) = children.first()
            {
                for leaf in values_layout.depth_first_traversal().flatten() {
                    for seg_id in leaf.segment_ids() {
                        out.push(((object, *seg_id), (col_id, current_slice)));
                    }
                }
            }
            return;
        }
        if let Ok(children) = layout.children() {
            for child in children {
                walk_col(&child, col_id, object, slice_idx, out);
            }
        }
    }

    /// Recursively unwraps enclosing `Chunked` or `Zoned` root wrappers until
    /// reaching a `Struct` (or top-level column container) and walks each
    /// column with persistent per-column slice indices.
    fn walk_root(
        layout: &vortex::layout::LayoutRef,
        sealed_schema: Option<&arrow::datatypes::Schema>,
        object: ObjectIdentity,
        col_slice_indices: &mut HashMap<u32, u32>,
        out: &mut Vec<DictSliceCoordEntry>,
    ) {
        if layout.is::<ChunkedLayoutTag>() {
            if let Ok(children) = layout.children() {
                for child in children {
                    walk_root(&child, sealed_schema, object, col_slice_indices, out);
                }
            }
            return;
        }
        if layout.is::<ZonedLayoutTag>() {
            if let Ok(children) = layout.children()
                && let Some(data_child) = children.first()
            {
                walk_root(data_child, sealed_schema, object, col_slice_indices, out);
            }
            return;
        }
        let Ok(cols) = layout.children() else {
            return;
        };
        if layout.is::<StructLayoutTag>() || !cols.is_empty() {
            for (idx, col_layout) in cols.iter().enumerate() {
                let col_id = sealed_schema
                    .and_then(|s| s.fields().get(idx))
                    .and_then(|f| f.metadata().get(crate::tables::fields::PARQUET_FIELD_ID))
                    .and_then(|raw| raw.parse::<u32>().ok())
                    .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX));
                let slice_idx = col_slice_indices.entry(col_id).or_insert(0);
                walk_col(col_layout, col_id, object, slice_idx, out);
            }
        }
    }

    #[cfg(test)]
    COLLECT_DICT_SLICE_COORDS_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut out = Vec::new();
    let mut col_slice_indices = HashMap::new();
    walk_root(
        root_layout,
        sealed_schema,
        object,
        &mut col_slice_indices,
        &mut out,
    );
    out
}

/// Opens a hot leaf's Vortex objects through one store and proves each
/// object's seal for the reading tenant.
struct TenantVortexReaderFactory {
    /// The store the leaf's objects live in.
    store: Arc<dyn ObjectStore>,
    /// The node's footer cache, used to scope cross-query opened-file cache
    /// lookups for warehouse objects; `None` for staged runs.
    metadata_cache: Option<Arc<FileMetadataCache>>,
    /// The node's byte cache, for warehouse objects only: a staged scratch
    /// path can be reused, so staged scans read uncached.
    ranges: Option<Arc<RangeCache>>,
    /// Unified tenant-isolated [`ImmutableFileCache`] for Layer-1 unwrapped
    /// segments and prepared footer/granule statistics indexes.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Optional legacy dictionary cache also indexing dictionary slice coordinates.
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Shared dictionary value segment -> `(col_id, dict_slice_id)` map.
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Per-attempt cancellation and execution-pool context.
    attempt: Arc<VortexAttemptContext>,
    /// Oracle metadata memory root for charging cached opened-file entries.
    metadata_resources: Option<OracleMetadataResources>,
    /// Whether newly read segments should be admitted into `ranges`.
    cache_writes: bool,
    /// Authenticated tenant every seal must name.
    tenant: DataTenantId,
}

impl TenantVortexReaderFactory {
    /// Registers precomputed `(object, segment_id) -> (col_id, dict_slice_id)`
    /// mappings into both the scan-local `dict_slices` map and the node-wide
    /// [`DecodedOnPairCache`], skipping write locks when the entries are
    /// already present while still re-registering cleanly after map eviction.
    fn register_dict_slice_entries(&self, entries: &[DictSliceCoordEntry]) {
        let Some(&(first_k, _)) = entries.first() else {
            return;
        };
        let &(last_k, _) = entries.last().unwrap_or(&(first_k, (0, 0)));

        let local_present = self
            .dict_slices
            .read()
            .is_ok_and(|guard| guard.contains_key(&first_k) && guard.contains_key(&last_k));
        if !local_present && let Ok(mut guard) = self.dict_slices.write() {
            if guard.len() > 65_536 {
                guard.clear();
            }
            for &(k, v) in entries {
                guard.insert(k, v);
            }
        }
        if let Some(onpair) = &self.decoded_onpair_cache {
            let onpair_present = onpair.lookup_dict_slice(first_k.0, first_k.1).is_some()
                && onpair.lookup_dict_slice(last_k.0, last_k.1).is_some();
            if !onpair_present {
                onpair.register_dict_slices(entries);
            }
        }
    }

    /// Ensures `path`'s [`PreparedFileIndex`] (populating real per-granule
    /// zoned auxiliary statistics, `sum_i128`/`sum_overflow`, `null_count`,
    /// `nan_count`, `dict_code_range`, and stable Iceberg field IDs) is
    /// populated in [`ImmutableFileCache`] for `self.tenant` via async
    /// single-flight admission, respecting the attempt cancellation token.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the query attempt is cancelled
    /// while awaiting index preparation.
    async fn ensure_prepared_index(
        &self,
        path: &str,
        vortex_file: &VortexFile,
        sealed_schema: Option<&arrow::datatypes::Schema>,
    ) -> DataFusionResult<Option<Arc<ChargedEntry<PreparedFileIndex>>>> {
        let Some(file_cache) = self.immutable_file_cache.as_ref() else {
            return Ok(None);
        };
        let key = PreparedIndexKey {
            tenant_id: self.tenant,
            object: ObjectIdentity::from_path(path, None),
        };
        if let Some(hit) = file_cache.get_prepared_index(&key) {
            return Ok(Some(hit));
        }
        let col_count = vortex_file
            .footer()
            .statistics()
            .map_or(0, |stats| stats.aggregates().len());
        let est_granules = usize::try_from(vortex_file.row_count().div_ceil(8_192)).unwrap_or(1);
        let estimated =
            std::mem::size_of::<PreparedFileIndex>().saturating_add(col_count.saturating_mul(
                std::mem::size_of::<PreparedColumnStats>().saturating_add(
                    est_granules.saturating_mul(std::mem::size_of::<GranuleStats>()),
                ),
            ));
        let session = oracle_vortex_session();
        let cancel = self.attempt.cancellation_token();
        let outcome = match file_cache
            .try_get_or_insert_prepared_index_async(key, estimated, Some(&cancel), || async {
                Ok::<_, ()>(
                    build_prepared_file_index_from_file(vortex_file, sealed_schema, &session).await,
                )
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(DataFusionError::Execution(
                    "prepared index preparation cancelled".to_owned(),
                ));
            }
            Err(CacheAdmissionError::Build(())) => return Ok(None),
        };
        match outcome {
            CacheAdmissionOutcome::Cached(entry) => Ok(Some(entry)),
            CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused => Ok(None),
        }
    }
}

impl fmt::Debug for TenantVortexReaderFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantVortexReaderFactory")
            .field("store", &self.store)
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl VortexReaderFactory for TenantVortexReaderFactory {
    /// Reads `file` from the leaf's store through the session allocator.
    ///
    /// # Errors
    ///
    /// Never fails; a missing object fails its first read as stale.
    fn create_reader(
        &self,
        file: &PartitionedFile,
        session: &VortexSession,
    ) -> DataFusionResult<Arc<dyn VortexReadAt>> {
        // Object-store segment reads may be admitted into the long-lived
        // node-wide `RangeCache`, so allocate them from the static/global
        // allocator rather than the per-query decode `RecyclingBufferAllocator`
        // (preventing cached segments from pinning a finished query's recycler).
        let inner = Arc::new(ObjectStoreReadAt::new_with_allocator(
            Arc::clone(&self.store),
            file.path().clone(),
            session.handle(),
            vortex::array::memory::BufferAllocatorRef::statically_allocated(),
        ));
        let path_hash = *blake3::hash(file.path().as_ref().as_bytes()).as_bytes();
        Ok(Arc::new(StaleMarkingReads {
            inner,
            ranges: self.ranges.clone(),
            cache_writes: self.cache_writes,
            path_hash,
        }))
    }

    /// The node's byte cache for `file`'s segments when the leaf reads
    /// warehouse objects; staged runs read every segment from disk.
    fn segment_cache(&self, file: &PartitionedFile) -> Option<Arc<dyn SegmentCache>> {
        if self.ranges.is_none() && self.immutable_file_cache.is_none() {
            return None;
        }
        let path_str = file.path().as_ref();
        Some(Arc::new(CachedSegments {
            cache: self.ranges.clone(),
            immutable_file_cache: self.immutable_file_cache.clone(),
            tenant: Some(self.tenant),
            object: ObjectIdentity::from_path(path_str, None),
            path: Arc::from(path_str),
            cache_writes: self.cache_writes,
        }))
    }

    /// Seals live in keyed metadata segments, so every open loads them.
    fn include_metadata(&self) -> bool {
        true
    }

    /// Proves `vortex_file`'s tenant, as a Parquet scan proves its footer
    /// tenant, and returns its sealed storage schema, so the scan adapts the
    /// file by its own field IDs.
    ///
    /// Immutable, snapshot-pinned warehouse objects skip `store.head()` on
    /// footer-cache hits, relying on `BifrostCatalog` cut validation and
    /// [`StaleMarkingReads`] on actual segment fetch. When the cross-query
    /// [`OpenedVortexFileCache`] already holds a validated entry for
    /// `(file.path(), self.tenant)`, its sealed storage schema is reused
    /// without re-parsing the seal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTenantInvariant`] in its catalog
    /// envelope when the file does not prove the reading tenant, and the
    /// [`SealRefusal`] when its schema segment is missing or malformed.
    async fn validate_file(
        &self,
        file: &PartitionedFile,
        vortex_file: &VortexFile,
        _from_cache: bool,
    ) -> DataFusionResult<Option<SchemaRef>> {
        if let Some(cache) = &self.metadata_cache
            && let Some(cached) = opened_vortex_file_cache().get(
                cache,
                file.path(),
                self.tenant,
                file.object_meta.size,
            )
        {
            self.register_dict_slice_entries(cached.dict_slice_coords());
            // Prepare using the live governed `vortex_file` (not the cache-only
            // `cached.file()` sizing handle) so uncached zoned statistics
            // segments are fetched and published onto the shared opened-file
            // metadata for all consumers.
            if cached.prepared_index().is_none()
                && let Some(prepared) = self
                    .ensure_prepared_index(
                        file.path().as_ref(),
                        vortex_file,
                        Some(cached.storage_schema().as_ref()),
                    )
                    .await?
            {
                cached.attach_prepared_index(prepared);
            }
            return Ok(Some(Arc::clone(cached.storage_schema())));
        }
        let schema =
            VortexSeal::read_schema(vortex_file, self.tenant).map_err(|refusal| match refusal {
                SealRefusal::Tenant(detail) => {
                    tracing::error!(
                        detail = %detail,
                        path = %file.path(),
                        "scanned Vortex object does not prove the authenticated tenant"
                    );
                    super::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
                }
                refusal @ SealRefusal::Invalid(_) => DataFusionError::External(Box::new(refusal)),
            })?;
        let storage_schema = storage_schema(&schema);
        let dict_slice_coords: Arc<[DictSliceCoordEntry]> = collect_dict_slice_coords(
            vortex_file.footer().layout(),
            Some(schema.as_ref()),
            ObjectIdentity::from_path(file.path().as_ref(), None),
        )
        .into();
        self.register_dict_slice_entries(&dict_slice_coords);
        let prepared_index = self
            .ensure_prepared_index(file.path().as_ref(), vortex_file, Some(schema.as_ref()))
            .await?;
        if let Some(cache) = &self.metadata_cache {
            // Rebind the cached sizing handle onto the process-wide
            // `oracle_vortex_session()` so `opened_vortex_file_cache()` never
            // pins a query's forked `VortexSession` (or its per-query
            // `RecyclingBufferAllocator` / `VortexAttemptContext`).
            let sizing_segment_source: Arc<dyn SegmentSource> = match &self.ranges {
                Some(ranges) => {
                    let path_str = file.path().as_ref();
                    Arc::new(CacheOnlySegments {
                        cache: Arc::clone(ranges),
                        immutable_file_cache: self.immutable_file_cache.clone(),
                        tenant: Some(self.tenant),
                        object: ObjectIdentity::from_path(path_str, None),
                        path: Arc::from(path_str),
                    })
                }
                None => vortex_file.segment_source(),
            };
            let sizing_file = VortexFile::new(
                vortex_file.footer().clone(),
                sizing_segment_source,
                oracle_vortex_session(),
            );
            let cached_metadata = Arc::new(CachedVortexMetadata::new(vortex_file));
            let sizing_summary =
                crate::vortex::evidence::VortexFileSizingSummary::from_footer(vortex_file.footer());
            let charged_bytes = estimate_opened_file_bytes(
                &cached_metadata,
                &storage_schema,
                &sizing_summary,
                &dict_slice_coords,
            );
            let reservation = match &self.metadata_resources {
                Some(resources) => {
                    if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                        Some(Arc::new(res))
                    } else {
                        metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                        return Ok(Some(storage_schema));
                    }
                }
                None => None,
            };
            let prepared_slot = Arc::new(OnceLock::new());
            if let Some(idx) = prepared_index {
                let _ = prepared_slot.set(idx);
            }
            let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
                cached_metadata,
                prepared_index: Arc::clone(&prepared_slot),
                _reservation: reservation.clone(),
            });
            opened_vortex_file_cache().insert(
                file.path(),
                self.tenant,
                Arc::new(CachedOpenedVortexFile {
                    file: Arc::new(sizing_file),
                    file_metadata,
                    storage_schema: Arc::clone(&storage_schema),
                    sizing_summary,
                    dict_slice_coords,
                    object_meta: file.object_meta.clone(),
                    owner: Arc::downgrade(cache),
                    charged_bytes,
                    prepared_index: prepared_slot,
                    _reservation: reservation,
                }),
            );
        }
        Ok(Some(storage_schema))
    }
}

#[cfg(test)]
static DICT_LENGTH_KERNEL_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Returns the cumulative number of times [`DictByteLengthKernel`] or
/// [`DictCharLengthKernel`] executed a pushed `byte_length` / `char_length`
/// directly over a dictionary without `VarBinView` expansion.
#[cfg(test)]
pub(crate) fn dict_length_kernel_hits() -> u64 {
    DICT_LENGTH_KERNEL_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// External owner retaining a query [`MemoryReservation`] for the exact
/// lifetime of a `u64` length output buffer returned by
/// [`DictByteLengthKernel`], [`DictCharLengthKernel`], or
/// [`VarBinByteLengthKernel`].
struct ReservedLengthBufferOwner {
    /// Backing aligned byte buffer of `u64` lengths.
    bytes: ByteBuffer,
    /// Query memory-pool reservation released when the last buffer handle drops.
    _reservation: MemoryReservation,
}

impl AsRef<[u8]> for ReservedLengthBufferOwner {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

/// Wraps `out` into a Vortex [`vortex::buffer::Buffer<u64>`], attaching
/// `reservation` (when `Some`) to its external buffer owner so the query memory
/// pool stays charged until the last reference to the output buffer drops.
fn wrap_reserved_u64_buffer(
    out: Vec<u64>,
    reservation: Option<MemoryReservation>,
) -> vortex::buffer::Buffer<u64> {
    let buf = vortex::buffer::Buffer::from(out);
    let Some(res) = reservation else {
        return buf;
    };
    let bytes = buf.into_byte_buffer();
    let align = bytes.alignment();
    let owned = ByteBuffer::from_external_owner(
        ReservedLengthBufferOwner {
            bytes,
            _reservation: res,
        },
        align,
    );
    vortex::buffer::Buffer::<u64>::from_byte_buffer(owned)
}

/// Extracts the active [`VortexAttemptContext`] bound to `ctx`'s session, if any.
fn attempt_context_from_exec_ctx(
    ctx: &vortex::array::ExecutionCtx,
) -> Option<Arc<VortexAttemptContext>> {
    use vortex::session::SessionExt as _;

    ctx.session()
        .get_opt::<VortexAttemptSession>()
        .map(|var| Arc::clone(&var.0))
}

/// Counts Unicode scalar values in valid UTF-8 `bytes` with an ASCII fast path.
#[inline]
fn count_utf8_chars_u64(bytes: &[u8]) -> u64 {
    if bytes.is_ascii() {
        bytes.len() as u64
    } else {
        bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count() as u64
    }
}

/// Metric evaluated by the dictionary length parent-execution kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DictLengthKind {
    /// UTF-8 / binary byte length (`vortex.byte_length`).
    Byte,
    /// UTF-8 Unicode scalar value count (`vortex.char_length`).
    Char,
}

/// Unwraps any outer `vortex.shared` wrappers from `array`.
fn unwrap_shared_array(mut array: vortex::array::ArrayRef) -> vortex::array::ArrayRef {
    use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};

    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Dictionary value backing recognized by [`eval_dict_length_kernel`] for
/// direct code-indexed length gathering without `VarBinView` row expansion.
enum DictLengthValues {
    /// Cached [`crate::storage::file_cache::RetainedFlatDict`] offsets/bytes.
    FlatDict {
        /// Retained flat dictionary owning contiguous offsets and UTF-8 bytes.
        retained: crate::storage::file_cache::RetainedFlatDict,
        /// Optional validity mask (`None` = all valid).
        validity: Option<vortex::mask::Mask>,
    },
    /// Direct `VarBinView` dictionary values.
    VarBinView {
        /// Canonical `VarBinView` values array.
        array: vortex::array::arrays::VarBinViewArray,
        /// Optional validity mask (`None` = all valid).
        validity: Option<vortex::mask::Mask>,
    },
}

impl DictLengthValues {
    /// Number of entries in the dictionary.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::FlatDict { retained, .. } => retained.flat().len(),
            Self::VarBinView { array, .. } => array.len(),
        }
    }

    /// Optional validity mask of dictionary entries (`None` means all valid).
    #[inline]
    fn validity(&self) -> Option<&vortex::mask::Mask> {
        match self {
            Self::FlatDict { validity, .. } | Self::VarBinView { validity, .. } => {
                validity.as_ref()
            }
        }
    }

    /// Reads the length of dictionary entry `code` for `kind`.
    #[inline]
    fn length_at(&self, code: usize, kind: DictLengthKind) -> Option<u64> {
        match self {
            Self::FlatDict { retained, .. } => {
                let flat = retained.flat();
                let start = *flat.offsets.get(code)? as usize;
                let end = *flat.offsets.get(code + 1)? as usize;
                let byte_len = end.checked_sub(start)?;
                match kind {
                    DictLengthKind::Byte => Some(byte_len as u64),
                    DictLengthKind::Char => {
                        let slice = flat.bytes.get(start..end)?;
                        Some(count_utf8_chars_u64(slice))
                    }
                }
            }
            Self::VarBinView { array, .. } => match kind {
                DictLengthKind::Byte => array.views().get(code).map(|v| u64::from(v.len())),
                DictLengthKind::Char => {
                    if code >= array.len() {
                        return None;
                    }
                    Some(count_utf8_chars_u64(array.bytes_at(code).as_slice()))
                }
            },
        }
    }
}

/// Builds a dictionary-sized `PrimitiveArray` of `u64` lengths for `dict_vals`
/// with exact query memory-pool admission via [`ReservedLengthBufferOwner`].
///
/// # Errors
///
/// Returns a Vortex error if query memory-pool admission fails.
fn build_dict_values_u64_prim(
    dict_vals: &DictLengthValues,
    kind: DictLengthKind,
    values_nullable: bool,
    attempt: Option<&VortexAttemptContext>,
) -> VortexResult<Option<vortex::array::ArrayRef>> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::Nullability;
    use vortex::array::validity::Validity;

    let dict_len = dict_vals.len();
    let values_mask = dict_vals.validity();
    let out_bytes = dict_len.saturating_mul(std::mem::size_of::<u64>());
    let valid_bytes = if values_mask.is_some() {
        dict_len.div_ceil(8)
    } else {
        0
    };
    let reservation = if let Some(att) = attempt {
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-values",
            out_bytes.saturating_add(valid_bytes),
            "allocating dictionary u64 length values",
        )?
    } else {
        None
    };

    let mut out = Vec::<u64>::with_capacity(dict_len);
    for code in 0..dict_len {
        if let Some(vm) = values_mask
            && !vm.value(code)
        {
            out.push(0);
            continue;
        }
        let Some(v) = dict_vals.length_at(code, kind) else {
            return Ok(None);
        };
        out.push(v);
    }
    let validity = match values_mask {
        Some(mask) => Validity::from_mask(mask.clone(), Nullability::Nullable),
        None if values_nullable => Validity::AllValid,
        None => Validity::NonNullable,
    };
    Ok(Some(
        PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array(),
    ))
}

/// Evaluates `vortex.byte_length` or `vortex.char_length` over a dictionary
/// array directly from dictionary length metadata or offsets without
/// `VarBinView` row expansion.
///
/// Returns a dictionary-encoded `DictArray(codes, Primitive(U64))` whenever the
/// dictionary values are backed by [`CachedFrontCodedLengths`] (reused in `O(1)`
/// across all segments of the dictionary) or when an uncached dictionary is not
/// more than 4x larger than `codes.len()`. Falls back to a compact `codes.len()`
/// gather only for tiny slices over much larger uncached dictionaries.
///
/// # Errors
///
/// Returns a Vortex error if query memory admission, validity execution,
/// FastLanes code unpacking, `DictArray` construction, or fallback code
/// canonicalization fails.
fn eval_dict_length_kernel(
    array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
    out_nullability: vortex::array::dtype::Nullability,
    kind: DictLengthKind,
    ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<Option<vortex::array::ArrayRef>> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::{DictArray, Primitive, PrimitiveArray, VarBinView};
    use vortex::array::dtype::{DType, PType};
    use vortex::array::validity::Validity;
    use vortex::buffer::{BitBufferMut, Buffer};
    use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};

    let dtype_ok = match kind {
        DictLengthKind::Byte => matches!(array.dtype(), DType::Utf8(_) | DType::Binary(_)),
        DictLengthKind::Char => matches!(array.dtype(), DType::Utf8(_)),
    };
    if !dtype_ok {
        return Ok(None);
    }

    let codes = array.codes();
    let len = codes.len();
    if len == 0 {
        let out_validity = if out_nullability.is_nullable() {
            Validity::AllValid
        } else {
            Validity::NonNullable
        };
        return Ok(Some(
            PrimitiveArray::new(Buffer::<u64>::empty(), out_validity).into_array(),
        ));
    }

    let attempt = attempt_context_from_exec_ctx(ctx);
    let values = unwrap_shared_array(array.values().clone());
    let values_nullable = values.dtype().is_nullable()
        || (out_nullability.is_nullable() && !codes.dtype().is_nullable());

    // O(1) cached dictionary-encoded `U64` return for front-coded length
    // dictionaries: builds `values_u64` once per dictionary and returns
    // `DictArray(codes, cached_values_u64)` with zero per-segment allocation,
    // zero code unpacking, and zero row gather.
    if let Some(fc_lens) = extract_front_coded_lengths(&values) {
        let values_u64 =
            fc_lens.get_or_build_u64_values(kind, values_nullable, attempt.as_deref())?;
        let dict_out = DictArray::try_new(codes.clone(), values_u64)?.into_array();
        #[cfg(test)]
        DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Ok(Some(dict_out));
    }

    let mask_scratch_res = if let Some(ref att) = attempt {
        let mask_bytes = if values.len() <= len.saturating_mul(4) {
            values.len().div_ceil(8)
        } else {
            len.div_ceil(8).saturating_add(values.len().div_ceil(8))
        };
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-mask-scratch",
            mask_bytes,
            "materializing dictionary length validity masks",
        )?
    } else {
        None
    };
    let dict_vals = if let Some(retained) =
        crate::storage::file_cache::extract_retained_flat_dict_any(&values)
    {
        let mask = values.validity()?.execute_mask(values.len(), ctx)?;
        let validity = (!mask.all_true()).then_some(mask);
        DictLengthValues::FlatDict { retained, validity }
    } else if let Some(vbv) = values.as_opt::<VarBinView>() {
        let mask = vbv.validity()?.execute_mask(vbv.len(), ctx)?;
        let validity = (!mask.all_true()).then_some(mask);
        DictLengthValues::VarBinView {
            array: vbv.into_owned(),
            validity,
        }
    } else {
        return Ok(None);
    };

    let dict_len = dict_vals.len();
    if dict_len <= len.saturating_mul(4) {
        let Some(values_u64) =
            build_dict_values_u64_prim(&dict_vals, kind, values_nullable, attempt.as_deref())?
        else {
            return Ok(None);
        };
        drop(dict_vals);
        drop(mask_scratch_res);
        let dict_out = DictArray::try_new(codes.clone(), values_u64)?.into_array();
        #[cfg(test)]
        DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Ok(Some(dict_out));
    }

    let codes_mask = codes.validity()?.execute_mask(len, ctx)?;
    let codes_all_valid = codes_mask.all_true();
    let values_all_valid = dict_vals.validity().is_none();
    let values_mask = dict_vals.validity();

    let out_bytes = len.saturating_mul(std::mem::size_of::<u64>());
    let valid_bytes = if codes_all_valid && values_all_valid {
        0
    } else {
        len.div_ceil(8)
    };
    let mut reservation = if let Some(ref att) = attempt {
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-kernel",
            out_bytes.saturating_add(valid_bytes),
            "allocating dictionary length kernel output",
        )?
    } else {
        None
    };

    let mut out = Vec::<u64>::with_capacity(len);
    let mut any_null = false;
    let mut valid_bits = if codes_all_valid && values_all_valid {
        None
    } else {
        Some(BitBufferMut::with_capacity(len))
    };
    let mut out_of_bounds = false;

    macro_rules! gather_slice {
        ($slice:expr, $row_base:expr, $to_usize:expr) => {{
            if codes_all_valid && values_all_valid {
                for &raw in $slice {
                    let Some(code) = ($to_usize)(raw) else {
                        out_of_bounds = true;
                        break;
                    };
                    if let Some(v) = dict_vals.length_at(code, kind) {
                        out.push(v);
                    } else {
                        out_of_bounds = true;
                        break;
                    }
                }
            } else if let Some(bits) = valid_bits.as_mut() {
                for (i, &raw) in $slice.iter().enumerate() {
                    let r = $row_base + i;
                    if !codes_all_valid && !codes_mask.value(r) {
                        out.push(0);
                        bits.append(false);
                        any_null = true;
                        continue;
                    }
                    let Some(code) = ($to_usize)(raw) else {
                        out_of_bounds = true;
                        break;
                    };
                    if code >= dict_len {
                        out_of_bounds = true;
                        break;
                    }
                    if let Some(vm) = values_mask
                        && !vm.value(code)
                    {
                        out.push(0);
                        bits.append(false);
                        any_null = true;
                        continue;
                    }
                    if let Some(v) = dict_vals.length_at(code, kind) {
                        out.push(v);
                        bits.append(true);
                    } else {
                        out_of_bounds = true;
                        break;
                    }
                }
            }
        }};
    }

    macro_rules! gather_prim {
        ($prim:expr) => {{
            match $prim.ptype() {
                PType::U8 => gather_slice!($prim.as_slice::<u8>(), 0, |v: u8| Some(usize::from(v))),
                PType::U16 => {
                    gather_slice!($prim.as_slice::<u16>(), 0, |v: u16| Some(usize::from(v)))
                }
                PType::U32 => {
                    gather_slice!($prim.as_slice::<u32>(), 0, |v: u32| usize::try_from(v).ok())
                }
                PType::U64 => {
                    gather_slice!($prim.as_slice::<u64>(), 0, |v: u64| usize::try_from(v).ok())
                }
                PType::I8 => {
                    gather_slice!($prim.as_slice::<i8>(), 0, |v: i8| usize::try_from(v).ok())
                }
                PType::I16 => {
                    gather_slice!($prim.as_slice::<i16>(), 0, |v: i16| usize::try_from(v).ok())
                }
                PType::I32 => {
                    gather_slice!($prim.as_slice::<i32>(), 0, |v: i32| usize::try_from(v).ok())
                }
                PType::I64 => {
                    gather_slice!($prim.as_slice::<i64>(), 0, |v: i64| usize::try_from(v).ok())
                }
                _ => return Ok(None),
            }
        }};
    }

    if let Some(prim) = codes.as_opt::<Primitive>() {
        gather_prim!(prim);
    } else {
        let unpack_scratch_res = if let Some(ref att) = attempt {
            let elem_bytes = match codes.dtype() {
                DType::Primitive(pt, _) => pt.byte_width(),
                _ => std::mem::size_of::<u64>(),
            };
            let unpack_scratch_bytes = len
                .saturating_mul(std::mem::size_of::<u64>().saturating_add(2 * elem_bytes))
                .saturating_add(FL_CHUNK_SIZE.saturating_mul(elem_bytes));
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-dict-length-unpack-scratch",
                unpack_scratch_bytes,
                "unpacking FastLanes dictionary codes for length kernel",
            )?
        } else {
            None
        };
        macro_rules! unpack_codes {
            ($ty:ty, $to_usize:expr) => {{
                let mut scratch = [<$ty>::default(); FL_CHUNK_SIZE];
                let mut row_base = 0usize;
                unpack_primitive_chunks(codes, &mut scratch, ctx, |chunk| {
                    if !out_of_bounds {
                        gather_slice!(chunk, row_base, $to_usize);
                    }
                    row_base += chunk.len();
                })?
            }};
        }
        let unpacked = match codes.dtype() {
            DType::Primitive(PType::U8, _) => unpack_codes!(u8, |v: u8| Some(usize::from(v))),
            DType::Primitive(PType::U16, _) => unpack_codes!(u16, |v: u16| Some(usize::from(v))),
            DType::Primitive(PType::U32, _) => {
                unpack_codes!(u32, |v: u32| usize::try_from(v).ok())
            }
            DType::Primitive(PType::U64, _) => {
                unpack_codes!(u64, |v: u64| usize::try_from(v).ok())
            }
            DType::Primitive(PType::I8, _) => unpack_codes!(i8, |v: i8| usize::try_from(v).ok()),
            DType::Primitive(PType::I16, _) => {
                unpack_codes!(i16, |v: i16| usize::try_from(v).ok())
            }
            DType::Primitive(PType::I32, _) => {
                unpack_codes!(i32, |v: i32| usize::try_from(v).ok())
            }
            DType::Primitive(PType::I64, _) => {
                unpack_codes!(i64, |v: i64| usize::try_from(v).ok())
            }
            _ => false,
        };
        drop(unpack_scratch_res);
        if !unpacked {
            out.clear();
            any_null = false;
            out_of_bounds = false;
            if let Some(bits) = valid_bits.as_mut() {
                *bits = BitBufferMut::with_capacity(len);
            }
            let codes_scratch_res = if let Some(ref att) = attempt {
                let elem_bytes = match codes.dtype() {
                    DType::Primitive(pt, _) => pt.byte_width(),
                    _ => std::mem::size_of::<u64>(),
                };
                reserve_execution_before_alloc(
                    att,
                    "bifrost-vortex-dict-length-codes-scratch",
                    len.saturating_mul(elem_bytes),
                    "canonicalizing dictionary codes for length kernel",
                )?
            } else {
                None
            };
            let prim = codes.clone().execute::<PrimitiveArray>(ctx)?;
            gather_prim!(prim);
            drop(prim);
            drop(codes_scratch_res);
        }
    }
    drop(codes_mask);
    drop(dict_vals);
    drop(mask_scratch_res);

    if out_of_bounds || out.len() != len {
        return Ok(None);
    }

    #[cfg(test)]
    DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    if !any_null
        && valid_bytes > 0
        && let Some(ref mut res) = reservation
    {
        res.shrink(valid_bytes.min(res.size()));
    }

    let out_validity = if any_null {
        let Some(bits) = valid_bits else {
            return Ok(None);
        };
        Validity::from(bits.freeze())
    } else if out_nullability.is_nullable() {
        Validity::AllValid
    } else {
        Validity::NonNullable
    };
    Ok(Some(
        PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), out_validity).into_array(),
    ))
}

/// Parent-execution kernel evaluating `vortex.byte_length` directly over
/// dictionary-encoded string/binary arrays without `VarBinView` row expansion.
#[derive(Default, Debug)]
struct DictByteLengthKernel;

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::Dict>
    for DictByteLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::byte_length::ByteLength>;

    /// Evaluates `vortex.byte_length` over a dictionary array directly from
    /// dictionary length metadata or offsets without expanding rows to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// execution fails, or dictionary code unpacking fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::byte_length::ByteLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        if child_idx != 0 {
            return Ok(None);
        }
        eval_dict_length_kernel(
            array,
            parent.dtype().nullability(),
            DictLengthKind::Byte,
            ctx,
        )
    }
}

/// Parent-execution kernel evaluating `vortex.char_length` directly over
/// dictionary-encoded UTF-8 arrays without `VarBinView` row expansion.
#[derive(Default, Debug)]
struct DictCharLengthKernel;

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::Dict>
    for DictCharLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::char_length::CharLength>;

    /// Evaluates `vortex.char_length` over a UTF-8 dictionary array directly
    /// from dictionary character-length metadata or UTF-8 bytes without
    /// expanding rows to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// execution fails, or dictionary code unpacking fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::char_length::CharLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        if child_idx != 0 {
            return Ok(None);
        }
        eval_dict_length_kernel(
            array,
            parent.dtype().nullability(),
            DictLengthKind::Char,
            ctx,
        )
    }
}

/// Parent-execution kernel evaluating `vortex.byte_length` directly from
/// [`vortex::array::arrays::VarBin`] offsets without converting to `VarBinView`.
#[derive(Default, Debug)]
struct VarBinByteLengthKernel;

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::VarBin>
    for VarBinByteLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::byte_length::ByteLength>;

    /// Evaluates `vortex.byte_length` directly from adjacent `VarBin` offsets
    /// without converting to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// extraction fails, or offset canonicalization fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::VarBin>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::byte_length::ByteLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray};
        use vortex::array::dtype::{DType, PType};
        use vortex::buffer::Buffer;

        if child_idx != 0 || !matches!(array.dtype(), DType::Utf8(_) | DType::Binary(_)) {
            return Ok(None);
        }
        let len = array.len();
        let validity = array
            .validity()?
            .union_nullability(parent.dtype().nullability());
        if len == 0 {
            return Ok(Some(
                PrimitiveArray::new(Buffer::<u64>::empty(), validity).into_array(),
            ));
        }
        let attempt = attempt_context_from_exec_ctx(ctx);
        let out_bytes = len.saturating_mul(std::mem::size_of::<u64>());
        let reservation = if let Some(ref att) = attempt {
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-varbin-length-kernel",
                out_bytes,
                "allocating VarBin byte_length kernel output",
            )?
        } else {
            None
        };
        let (offsets_prim, _offsets_scratch_res) =
            if let Some(prim) = array.offsets().as_opt::<Primitive>() {
                (prim.into_owned(), None)
            } else {
                let scratch_res = if let Some(ref att) = attempt {
                    let elem_bytes = match array.offsets().dtype() {
                        DType::Primitive(pt, _) => pt.byte_width(),
                        _ => std::mem::size_of::<u64>(),
                    };
                    reserve_execution_before_alloc(
                        att,
                        "bifrost-vortex-varbin-length-offsets-scratch",
                        len.saturating_add(1).saturating_mul(elem_bytes),
                        "canonicalizing VarBin offsets for byte_length kernel",
                    )?
                } else {
                    None
                };
                (
                    array.offsets().clone().execute::<PrimitiveArray>(ctx)?,
                    scratch_res,
                )
            };
        if offsets_prim.len() != len + 1 {
            return Ok(None);
        }
        let mut out = Vec::<u64>::with_capacity(len);
        let ok = match offsets_prim.ptype() {
            PType::U32 => {
                let s = offsets_prim.as_slice::<u32>();
                s.windows(2).all(|w| {
                    let Some(d) = w[1].checked_sub(w[0]) else {
                        return false;
                    };
                    out.push(u64::from(d));
                    true
                })
            }
            PType::U64 => {
                let s = offsets_prim.as_slice::<u64>();
                s.windows(2).all(|w| {
                    let Some(d) = w[1].checked_sub(w[0]) else {
                        return false;
                    };
                    out.push(d);
                    true
                })
            }
            PType::I32 => {
                let s = offsets_prim.as_slice::<i32>();
                s.windows(2).all(|w| {
                    let Some(d) = w[1].checked_sub(w[0]).and_then(|v| u64::try_from(v).ok()) else {
                        return false;
                    };
                    out.push(d);
                    true
                })
            }
            PType::I64 => {
                let s = offsets_prim.as_slice::<i64>();
                s.windows(2).all(|w| {
                    let Some(d) = w[1].checked_sub(w[0]).and_then(|v| u64::try_from(v).ok()) else {
                        return false;
                    };
                    out.push(d);
                    true
                })
            }
            _ => false,
        };
        if !ok {
            return Ok(None);
        }
        Ok(Some(
            PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array(),
        ))
    }
}

/// Registers zero-expansion `byte_length` and `char_length` parent-execution
/// kernels for `Dict` and `VarBin` arrays on `session`.
fn register_dict_length_kernels(session: &VortexSession) {
    use vortex::array::arrays::{Dict, VarBin};
    use vortex::array::optimizer::kernels::ArrayKernelsExt as _;
    use vortex::array::scalar_fn::ScalarFnVTable as _;
    use vortex::functions::byte_length::ByteLength;
    use vortex::functions::char_length::CharLength;

    let kernels = session.kernels();
    kernels.register_execute_parent_kernel(ByteLength.id(), Dict, DictByteLengthKernel);
    kernels.register_execute_parent_kernel(CharLength.id(), Dict, DictCharLengthKernel);
    kernels.register_execute_parent_kernel(ByteLength.id(), VarBin, VarBinByteLengthKernel);
}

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
pub(super) fn oracle_vortex_session() -> VortexSession {
    ORACLE_VORTEX_SESSION.clone()
}

/// Returns a cheap clone of the shared process-wide Oracle
/// [`vortex_datafusion::convert::ExpressionConverter`].
#[must_use]
pub(crate) fn oracle_expression_converter()
-> Arc<dyn vortex_datafusion::convert::ExpressionConverter> {
    Arc::clone(&ORACLE_EXPRESSION_CONVERTER)
}

/// The file source of a hot leaf over Vortex objects in `objects`, read as
/// `tenant` against table `schema`.
///
/// Plan it with [`super::exec::hot_file_scan`]. Warehouse objects are
/// immutable, so their footers are cached in the node's footer cache and
/// their segments in the node's byte cache; staged runs can be rewritten
/// and are opened uncached from local disk.
#[cfg(test)]
pub(super) fn vortex_source(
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
pub(super) fn vortex_source_with_options(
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
pub(super) fn vortex_stage_codec() -> VortexPhysicalCodec {
    VortexPhysicalCodec::new(oracle_vortex_session())
}

/// `source`, a Vortex scan a distributed stage decoded, bound to `tenant`'s
/// reads of this node's warehouse `storage`.
///
/// The wire carries the scan, never its process-local reads, as it carries a
/// Parquet scan without its reader factory; this installs the same reads
/// [`vortex_source_with_options`] composes. The decoded files, byte ranges, predicates,
/// projection and options are kept.
pub(super) fn bind_warehouse_source(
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
pub(super) fn bind_warehouse_vortex_source_fresh(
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
pub(super) fn source_cache_writes(source: &VortexSource) -> Option<bool> {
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
    let dict_slices = Arc::new(RwLock::new(HashMap::new()));
    let store_for_session = Arc::clone(&store);
    let decoded_onpair_for_session = decoded_onpair_cache.clone();
    let mut session = oracle_vortex_session()
        .fork()
        .with_some(VortexAttemptSession(Arc::clone(&attempt)))
        .with_some(VortexStoreSession(store_for_session));
    if let Some(depot) = decode_depot
        && depot.max_retained_bytes() > 0
    {
        session = attach_decode_buffer_depot(session, depot);
    }
    let factory = TenantVortexReaderFactory {
        store,
        metadata_cache: cache.clone(),
        ranges,
        immutable_file_cache: immutable_file_cache.clone(),
        decoded_onpair_cache,
        dict_slices: Arc::clone(&dict_slices),
        attempt: Arc::clone(&attempt),
        metadata_resources: metadata_resources.clone(),
        cache_writes,
        tenant,
    };
    if let Some(onpair_cache) = decoded_onpair_for_session {
        session = session.with_some(VortexDecodedOnPairCacheSession(onpair_cache));
    }
    if let Some(file_cache) = immutable_file_cache {
        let fc_cache = Arc::new(
            FrontCodedDictCache::new(Arc::clone(&file_cache), Arc::clone(&attempt), dict_slices)
                .with_metadata_resources(metadata_resources),
        );
        session = session
            .with_some(vortex::layout::layouts::flat::SegmentUnwrapSession::new(
                Arc::new(ImmutableSegmentUnwrapCache {
                    immutable_file_cache: file_cache,
                    attempt,
                }),
            ))
            .with_some(VortexFrontCodedCacheSession(Arc::clone(&fc_cache)))
            .with_some(vortex::layout::layouts::dict::FrontCodedDictSession::new(
                fc_cache,
            ));
    }
    let source = source
        .with_session(session)
        .with_expression_converter(oracle_expression_converter())
        .with_vortex_reader_factory(Arc::new(factory));
    Arc::new(match cache {
        Some(cache) => source.with_file_metadata_cache(Arc::new(OpenedFileMetadataCache {
            inner: cache,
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
/// Used by `OracleTableProvider::cache_footers` as a zero-overhead fast path
/// when every file in the scan is already warm in cache.
#[must_use]
pub(super) fn try_get_cached_vortex_file(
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
/// On a cache hit for `(path, tenant)`, returns the already-validated
/// `Arc<CachedOpenedVortexFile>` (including its pre-built cache-only sizing
/// `LayoutReader`) without touching `FileMetadataCache`, re-opening the file,
/// or re-verifying the seal. On a miss, opens through [`cache_footer`],
/// validates the tenant seal via [`VortexSeal::read_schema`], builds the
/// cache-only sizing `LayoutReader` (backed strictly by
/// [`RangeCache::peek_segment_arc`] so sizing never triggers remote IO), charges
/// [`OracleMetadataResources`], and caches the validated entry.
///
/// # Errors
///
/// Returns the Vortex open error (marked stale when missing),
/// [`BifrostError::QueryTenantInvariant`] when the seal does not prove
/// `tenant`, or [`SealRefusal`] when the seal is invalid.
pub(super) async fn open_cached_vortex_file(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    ranges: Option<&Arc<RangeCache>>,
    metadata_resources: Option<&OracleMetadataResources>,
    tenant: DataTenantId,
    path: String,
    size: u64,
) -> DataFusionResult<Arc<CachedOpenedVortexFile>> {
    let meta = PartitionedFile::new(path.clone(), size).object_meta;
    if let Some(hit) = opened_vortex_file_cache().get(cache, &meta.location, tenant, size) {
        return Ok(hit);
    }
    metrics::counter!("bifrost_vortex_file_cache_misses_total").increment(1);
    let vortex_file = cache_footer(store, cache, ranges, path, size).await?;
    let schema =
        VortexSeal::read_schema(&vortex_file, tenant).map_err(|refusal| match refusal {
            SealRefusal::Tenant(detail) => {
                tracing::error!(
                    detail = %detail,
                    path = %meta.location,
                    "cached Vortex object does not prove the authenticated tenant"
                );
                super::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
            }
            refusal @ SealRefusal::Invalid(_) => DataFusionError::External(Box::new(refusal)),
        })?;
    let storage_schema = storage_schema(&schema);
    let sizing_file = match ranges {
        Some(ranges) => {
            let path_str = meta.location.as_ref();
            vortex_file
                .clone()
                .with_segment_source(Arc::new(CacheOnlySegments {
                    cache: Arc::clone(ranges),
                    immutable_file_cache: None,
                    tenant: Some(tenant),
                    object: ObjectIdentity::from_path(path_str, None),
                    path: Arc::from(path_str),
                }))
        }
        None => vortex_file.clone(),
    };
    let cached_metadata = Arc::new(CachedVortexMetadata::new(&vortex_file));
    let sizing_summary =
        crate::vortex::evidence::VortexFileSizingSummary::from_footer(vortex_file.footer());
    let dict_slice_coords: Arc<[DictSliceCoordEntry]> = collect_dict_slice_coords(
        vortex_file.footer().layout(),
        Some(schema.as_ref()),
        ObjectIdentity::from_path(meta.location.as_ref(), None),
    )
    .into();
    let charged_bytes = estimate_opened_file_bytes(
        &cached_metadata,
        &storage_schema,
        &sizing_summary,
        &dict_slice_coords,
    );
    let (reservation, should_cache) = match metadata_resources {
        Some(resources) => {
            if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                (Some(Arc::new(res)), true)
            } else {
                metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                (None, false)
            }
        }
        None => (None, true),
    };
    let prepared_slot = Arc::new(OnceLock::new());
    let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
        cached_metadata,
        prepared_index: Arc::clone(&prepared_slot),
        _reservation: reservation.clone(),
    });
    let location = meta.location.clone();
    let entry = Arc::new(CachedOpenedVortexFile {
        file: Arc::new(sizing_file),
        file_metadata,
        storage_schema,
        sizing_summary,
        dict_slice_coords,
        object_meta: meta,
        owner: Arc::downgrade(cache),
        charged_bytes,
        prepared_index: prepared_slot,
        _reservation: reservation,
    });
    if should_cache {
        opened_vortex_file_cache().insert(&location, tenant, Arc::clone(&entry));
    }
    Ok(entry)
}

/// Loads one warehouse object's Vortex footer and metadata segments into the
/// node's footer cache, keyed and validated exactly as the scan's opener
/// keys them, and returns the file opened on that footer, reading its
/// segments through the node's byte cache `ranges` as the scan does; a
/// valid cached entry costs one lookup.
///
/// This is the Vortex counterpart of `DataFusion`'s `DFParquetMetadata`
/// fetch Oracle planning runs for Parquet footers: it loads, it does not
/// prove the tenant, because the scan's open proves it on every file.
///
/// # Errors
///
/// Returns the Vortex open error, marked stale when the object no longer
/// exists.
pub(super) async fn cache_footer(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    ranges: Option<&Arc<RangeCache>>,
    path: String,
    size: u64,
) -> DataFusionResult<VortexFile> {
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
    let path_hash = *blake3::hash(meta.location.as_ref().as_bytes()).as_bytes();
    let reads = Arc::new(StaleMarkingReads {
        inner: Arc::new(ObjectStoreReadAt::new(
            Arc::clone(store),
            meta.location.clone(),
            session.handle(),
        )),
        ranges: ranges.cloned(),
        cache_writes: true,
        path_hash,
    });
    let mut options = session.open_options().with_file_size(size);
    if let Some(ranges) = ranges {
        let path_str = meta.location.as_ref();
        options = options.with_segment_cache(Arc::new(CachedSegments {
            cache: Some(Arc::clone(ranges)),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path_str, None),
            path: Arc::from(path_str),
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
        return open(options.with_footer(footer).with_metadata(metadata)).await;
    }
    let file = open(options.include_metadata()).await?;
    let location = meta.location.clone();
    cache.put(
        &location,
        CachedFileMetadataEntry::new(meta, Arc::new(CachedVortexMetadata::new(&file))),
    );
    Ok(file)
}

/// Extracts a [`StatScalar`] bound from a Vortex [`vortex::array::scalar::Scalar`].
fn stat_scalar_from_vortex(scalar: &vortex::array::scalar::Scalar) -> Option<StatScalar> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        use vortex::dtype::PType;
        return match prim.ptype() {
            PType::I8 | PType::I16 | PType::I32 | PType::I64 => {
                prim.as_::<i64>().map(StatScalar::I64)
            }
            PType::U8 | PType::U16 | PType::U32 | PType::U64 => {
                prim.as_::<u64>().map(StatScalar::U64)
            }
            PType::F16 | PType::F32 | PType::F64 => prim.as_::<f64>().map(StatScalar::F64),
        };
    }
    if let Some(b) = scalar.as_bool_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bool(b));
    }
    if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
        return Some(StatScalar::Bytes(s.as_bytes().to_vec()));
    }
    if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bytes(b.to_vec()));
    }
    None
}

/// Extracts an exact signed 128-bit integer sum from a Vortex scalar
/// (supporting `i64`/`u64` primitives, `Decimal` `i128` values, and 16-byte
/// little-endian binary payloads).
fn extract_i128_from_scalar(scalar: &vortex::array::scalar::Scalar) -> Option<i128> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        if let Some(v) = prim.typed_value::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.typed_value::<u64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<u64>() {
            return Some(i128::from(v));
        }
    }
    if let Some(dec) = scalar.as_decimal_opt()
        && let Some(val) = dec.decimal_value()
    {
        return match val {
            vortex::array::scalar::DecimalValue::I8(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I16(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I32(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I64(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I128(v) => Some(v),
            vortex::array::scalar::DecimalValue::I256(_) => None,
        };
    }
    if let Some(bin) = scalar.as_binary_opt().and_then(|b| b.value())
        && bin.len() == 16
        && let Ok(arr) = <[u8; 16]>::try_from(bin.as_slice())
    {
        return Some(i128::from_le_bytes(arr));
    }
    None
}

/// Builds file-level [`PreparedFileIndex`] entries using optional Iceberg
/// `PARQUET:field_id` metadata from `sealed_schema` for stable `col_id` mapping.
fn build_prepared_file_index_with_schema(
    footer: &vortex::file::Footer,
    sealed_schema: Option<&arrow::datatypes::Schema>,
) -> PreparedFileIndex {
    let row_count = footer.row_count();
    let mut columns = Vec::new();
    let resolve_col_id = |idx: usize| -> u32 {
        sealed_schema
            .and_then(|schema| schema.fields().get(idx))
            .and_then(|field| {
                field
                    .metadata()
                    .get(crate::tables::fields::PARQUET_FIELD_ID)
            })
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX))
    };
    let field_is_float =
        |idx: usize, dtype_fallback: Option<&vortex::array::dtype::DType>| -> bool {
            if let Some(f) = sealed_schema.and_then(|s| s.fields().get(idx)) {
                return matches!(
                    f.data_type(),
                    DataType::Float16 | DataType::Float32 | DataType::Float64
                );
            }
            matches!(
                dtype_fallback,
                Some(vortex::array::dtype::DType::Primitive(
                    vortex::array::dtype::PType::F16
                        | vortex::array::dtype::PType::F32
                        | vortex::array::dtype::PType::F64,
                    _
                ))
            )
        };
    if let Some(file_stats) = footer.statistics() {
        let struct_dtypes = match footer.dtype() {
            vortex::array::dtype::DType::Struct(st, _) => Some(st),
            _ => None,
        };
        columns.reserve(file_stats.aggregates().len());
        for (idx, agg_stats) in file_stats.aggregates().iter().enumerate() {
            let mut min = None;
            let mut max = None;
            let mut null_count: Option<u64> = None;
            let mut nan_count: Option<u64> = None;
            let mut sum_i128 = None;
            let mut sum_overflow = false;
            let mut exact = true;
            let mut sum_priority = 0_u8;

            // Extracts `(truncated, unknown)` flags from a `BoundedMinV2` /
            // `BoundedMaxV2` aggregate partial struct when present, since
            // Vortex wraps the evaluated aggregate scalar in `Precision::Exact`
            // while keeping truncation metadata on `stat.partial()`.
            let partial_truncation_flags =
                |stat: &vortex::layout::layouts::file_stats::AggregateStat| -> (bool, bool) {
                    let Some(partial) = stat.partial() else {
                        return (false, false);
                    };
                    if partial.is_null() {
                        return (false, false);
                    }
                    let Some(st) = partial.as_struct_opt().filter(|s| !s.is_null()) else {
                        return (false, false);
                    };
                    let truncated = st
                        .field("truncated")
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    let unknown = st
                        .field("unknown")
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    (truncated, unknown)
                };

            for stat in agg_stats.iter() {
                let id = stat.aggregate_fn().id();
                match id.as_ref() {
                    "vortex.min" | "vortex.bounded_min" | "vortex.bounded_min_v2" => {
                        let (truncated, unknown) = partial_truncation_flags(stat);
                        if unknown {
                            exact = false;
                            continue;
                        }
                        if truncated {
                            exact = false;
                        }
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.max" | "vortex.bounded_max" | "vortex.bounded_max_v2" => {
                        let (truncated, unknown) = partial_truncation_flags(stat);
                        if unknown {
                            exact = false;
                            continue;
                        }
                        if truncated {
                            exact = false;
                        }
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.null_count" => match stat.value() {
                        vortex::array::stats::Precision::Exact(s) => {
                            if let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>()) {
                                null_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Inexact(s) => {
                            exact = false;
                            if null_count.is_none()
                                && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                            {
                                null_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Absent => {}
                    },
                    "vortex.nan_count" => match stat.value() {
                        vortex::array::stats::Precision::Exact(s) => {
                            if let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>()) {
                                nan_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Inexact(s) => {
                            exact = false;
                            if nan_count.is_none()
                                && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                            {
                                nan_count = Some(nc);
                            }
                        }
                        vortex::array::stats::Precision::Absent => {}
                    },
                    "vortex.sum_i128" | "vortex.sum_v2" | "vortex.sum" => {
                        let priority = match id.as_ref() {
                            "vortex.sum_i128" => 3,
                            "vortex.sum_v2" => 2,
                            _ => 1,
                        };
                        if priority < sum_priority {
                            continue;
                        }
                        if let Some(partial) = stat.partial()
                            && !partial.is_null()
                            && let Some(struct_scalar) =
                                partial.as_struct_opt().filter(|s| !s.is_null())
                        {
                            let overflow_flag = struct_scalar
                                .field_by_idx(1)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            let is_empty = struct_scalar
                                .field_by_idx(2)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            if overflow_flag {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                                continue;
                            }
                            if is_empty {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = None;
                                continue;
                            }
                            if let Some(sum_field) = struct_scalar.field_by_idx(0)
                                && let Some(v) = extract_i128_from_scalar(&sum_field)
                            {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                                continue;
                            }
                        }
                        if let vortex::array::stats::Precision::Exact(s) = stat.value() {
                            if let Some(v) = extract_i128_from_scalar(s) {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                            } else if s.is_null() && row_count > null_count.unwrap_or(0) {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let dtype_fb = struct_dtypes.and_then(|st| st.field_by_index(idx));
            if null_count.is_none()
                || (nan_count.is_none() && field_is_float(idx, dtype_fb.as_ref()))
            {
                exact = false;
            }
            if !field_is_float(idx, dtype_fb.as_ref()) && nan_count.is_none() {
                nan_count = Some(0);
            }
            let non_null = null_count
                .map(|nc| u32::try_from(row_count.saturating_sub(nc)).unwrap_or(u32::MAX));
            columns.push(PreparedColumnStats {
                col_id: resolve_col_id(idx),
                file_stats: GranuleStats {
                    row_range: (0, row_count),
                    min,
                    max,
                    non_null,
                    null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                    nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                    sum_i128,
                    sum_overflow,
                    dict_code_range: None,
                    exact,
                },
                granules: Vec::new(),
            });
        }
    } else {
        let col_count = match footer.dtype() {
            vortex::array::dtype::DType::Struct(st, _) => st.nfields(),
            _ => 1,
        };
        columns.reserve(col_count);
        for idx in 0..col_count {
            columns.push(PreparedColumnStats {
                col_id: resolve_col_id(idx),
                file_stats: GranuleStats {
                    row_range: (0, row_count),
                    min: None,
                    max: None,
                    non_null: None,
                    null_count: None,
                    nan_count: None,
                    sum_i128: None,
                    sum_overflow: false,
                    dict_code_range: None,
                    exact: false,
                },
                granules: Vec::new(),
            });
        }
    }
    PreparedFileIndex {
        row_count,
        granule_rows: 8_192,
        columns,
    }
}

/// Reads the per-granule stats `StructArray` from a `Zoned` layout's auxiliary
/// child layout (slot 1).
async fn read_zoned_stats_struct(
    file: &VortexFile,
    zoned_layout: &vortex::layout::LayoutRef,
    session: &VortexSession,
) -> Option<(usize, vortex::array::arrays::StructArray)> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::mask::Mask;

    let zoned = zoned_layout.as_opt::<Zoned>()?;
    let zone_len = zoned.zone_len();
    let nzones = zoned.nzones();
    if zone_len == 0 || nzones == 0 {
        return None;
    }
    let children = zoned_layout.children().ok()?;
    let stats_layout = children.get(1)?;
    let reader = stats_layout
        .new_reader(
            Arc::from("prepared_zones"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        )
        .ok()?;
    let expr = vortex::expr::root().bind(stats_layout.dtype()).ok()?;
    let arr = reader
        .projection_evaluation(
            &(0..nzones as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(nzones)),
        )
        .ok()?
        .await
        .ok()?;
    let mut exec = session.create_execution_ctx();
    let struct_arr = arr
        .execute::<vortex::array::arrays::StructArray>(&mut exec)
        .ok()?;
    Some((zone_len, struct_arr))
}

/// Maps per-granule `[min_code, max_code]` bounds onto parent `[start, end)`
/// row granules by walking `col_layout` with exact parent-row coordinates so
/// flat/fallback slices leave `None` and later dictionary slices attach strictly
/// to the parent granules they cover.
async fn map_dict_code_ranges_by_parent_rows(
    file: &VortexFile,
    col_layout: &vortex::layout::LayoutRef,
    zone_len: usize,
    nzones: usize,
    session: &VortexSession,
) -> Vec<Option<(u32, u32)>> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::layouts::chunked::Chunked;
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::mask::Mask;

    /// Row range and codes layout for one `Dict` slice within a column layout.
    struct DictSliceSpan {
        /// Inclusive starting row index of this dictionary slice.
        row_start: u64,
        /// Exclusive ending row index of this dictionary slice.
        row_end: u64,
        /// Codes child layout paired with this dictionary slice.
        codes_layout: vortex::layout::LayoutRef,
    }

    /// Recursively collects every [`DictSliceSpan`] in layout row order.
    fn collect_dict_slices(
        layout: &vortex::layout::LayoutRef,
        row_cursor: u64,
        out: &mut Vec<DictSliceSpan>,
    ) {
        let len = layout.row_count();
        if len == 0 {
            return;
        }
        if layout.is::<Dict>() {
            if let Ok(children) = layout.children()
                && let Some(codes) = children.get(1)
            {
                out.push(DictSliceSpan {
                    row_start: row_cursor,
                    row_end: row_cursor.saturating_add(len),
                    codes_layout: codes.clone(),
                });
            }
            return;
        }
        if layout.is::<Chunked>() {
            if let Ok(children) = layout.children() {
                let mut cur = row_cursor;
                for child in children {
                    let child_len = child.row_count();
                    collect_dict_slices(&child, cur, out);
                    cur = cur.saturating_add(child_len);
                }
            }
            return;
        }
        if layout.is::<Zoned>() {
            if let Ok(children) = layout.children()
                && let Some(data_child) = children.first()
            {
                collect_dict_slices(data_child, row_cursor, out);
            }
            return;
        }
        if let Ok(children) = layout.children() {
            for child in children {
                if child.row_count() == len {
                    collect_dict_slices(&child, row_cursor, out);
                    break;
                }
            }
        }
    }

    /// Per-granule dictionary code range ownership state.
    ///
    /// A parent granule carries an exact `[min_code, max_code]` bound only when
    /// one complete matching dictionary slice interval covers its exact
    /// `[g_start, g_end)` row range. Overlaps spanning multiple independent
    /// dictionaries (such as a mid-granule byte-cap rollover) or wider
    /// unaligned code zones stay [`Self::Unavailable`].
    #[derive(Clone, Copy)]
    enum GranuleDictRangeState {
        /// No dictionary slice has overlapped this granule yet.
        Empty,
        /// Exactly one dictionary slice interval matched this granule's exact
        /// row range with `[min_code, max_code]`.
        Exact(u32, u32),
        /// Multiple slices, partial coverage, or an unaligned wider code zone
        /// overlapped this granule; code range must remain unavailable (`None`).
        Unavailable,
    }

    let mut states = vec![GranuleDictRangeState::Empty; nzones];
    if zone_len == 0 || nzones == 0 {
        return vec![None; nzones];
    }
    let total_rows = col_layout.row_count();
    let mut slices = Vec::new();
    collect_dict_slices(col_layout, 0, &mut slices);
    if slices.is_empty() {
        return vec![None; nzones];
    }
    let zone_len_u64 = zone_len as u64;
    let granule_bounds = |g: usize| -> (u64, u64) {
        let g_start = (g as u64).saturating_mul(zone_len_u64);
        let g_end = g_start.saturating_add(zone_len_u64).min(total_rows);
        (g_start, g_end)
    };
    let mut exec = session.create_execution_ctx();

    for slice in slices {
        if slice.row_end <= slice.row_start {
            continue;
        }
        let first_g = usize::try_from(slice.row_start / zone_len_u64).unwrap_or(nzones);
        let last_g = usize::try_from((slice.row_end - 1) / zone_len_u64)
            .unwrap_or(nzones)
            .min(nzones.saturating_sub(1));

        // Any parent granule only partially covered by this dictionary slice
        // (e.g. a mid-granule byte-cap rollover) cannot safely carry a single
        // dictionary's code range.
        let mut any_full_granule = false;
        for (g, state) in states
            .iter_mut()
            .enumerate()
            .take(last_g.saturating_add(1))
            .skip(first_g)
        {
            let (g_start, g_end) = granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                *state = GranuleDictRangeState::Unavailable;
            } else {
                any_full_granule = true;
            }
        }
        if !any_full_granule {
            continue;
        }

        if slice.codes_layout.is::<Zoned>()
            && let Some((code_zone_len, stats)) =
                read_zoned_stats_struct(file, &slice.codes_layout, session).await
            && code_zone_len > 0
        {
            let fields = stats.names();
            let min_col = fields
                .iter()
                .position(|n| n.as_ref() == "min" || n.as_ref().starts_with("vortex.min"));
            let max_col = fields
                .iter()
                .position(|n| n.as_ref() == "max" || n.as_ref().starts_with("vortex.max"));
            if let (Some(min_idx), Some(max_idx)) = (min_col, max_col) {
                let min_vals = extract_u32_column(stats.unmasked_field(min_idx), &mut exec);
                let max_vals = extract_u32_column(stats.unmasked_field(max_idx), &mut exec);
                for z in 0..stats.len() {
                    let c_start = slice
                        .row_start
                        .saturating_add((z as u64).saturating_mul(code_zone_len as u64));
                    let c_end = c_start
                        .saturating_add(code_zone_len as u64)
                        .min(slice.row_end);
                    if c_end <= c_start {
                        continue;
                    }
                    let c_first_g = usize::try_from(c_start / zone_len_u64).unwrap_or(nzones);
                    let c_last_g = usize::try_from((c_end - 1) / zone_len_u64)
                        .unwrap_or(nzones)
                        .min(nzones.saturating_sub(1));
                    let bounds_opt = min_vals
                        .get(z)
                        .copied()
                        .flatten()
                        .zip(max_vals.get(z).copied().flatten());
                    for (g, state) in states
                        .iter_mut()
                        .enumerate()
                        .take(c_last_g.saturating_add(1))
                        .skip(c_first_g)
                    {
                        let (g_start, g_end) = granule_bounds(g);
                        if c_start == g_start
                            && c_end == g_end
                            && let Some((min_c, max_c)) = bounds_opt
                        {
                            *state = match *state {
                                GranuleDictRangeState::Empty => {
                                    GranuleDictRangeState::Exact(min_c, max_c)
                                }
                                GranuleDictRangeState::Exact(_, _)
                                | GranuleDictRangeState::Unavailable => {
                                    GranuleDictRangeState::Unavailable
                                }
                            };
                        } else {
                            *state = GranuleDictRangeState::Unavailable;
                        }
                    }
                }
                continue;
            }
        }

        // Fallback when `codes_layout` is a direct un-zoned `Flat` codes slice
        // (a small `<= zone_len` tail dictionary slice): evaluate codes directly
        // strictly for parent granules completely covered by this single slice.
        // Large un-zoned `codes_layout`s (e.g. multi-million-row `Chunked(Flat)`)
        // must never be decoded during index preparation; leave them `Unavailable`.
        let codes_len = usize::try_from(slice.codes_layout.row_count()).unwrap_or(0);
        if codes_len == 0 {
            continue;
        }
        if codes_len > zone_len {
            for state in states
                .iter_mut()
                .take(last_g.saturating_add(1))
                .skip(first_g)
            {
                *state = GranuleDictRangeState::Unavailable;
            }
            continue;
        }
        let Ok(reader) = slice.codes_layout.new_reader(
            Arc::from("prepared_dict_codes"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        ) else {
            continue;
        };
        let Ok(expr) = vortex::expr::root().bind(slice.codes_layout.dtype()) else {
            continue;
        };
        let Ok(eval_fut) = reader.projection_evaluation(
            &(0..codes_len as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(codes_len)),
        ) else {
            continue;
        };
        let Ok(codes_arr) = eval_fut.await else {
            continue;
        };
        let Ok(prim) = codes_arr.execute::<PrimitiveArray>(&mut exec) else {
            continue;
        };
        let Ok(mask) = prim
            .validity()
            .and_then(|v| v.execute_mask(prim.len(), &mut exec))
        else {
            continue;
        };
        let all_valid = matches!(mask, Mask::AllTrue(_));
        for (g, state) in states
            .iter_mut()
            .enumerate()
            .take(last_g.saturating_add(1))
            .skip(first_g)
        {
            if matches!(*state, GranuleDictRangeState::Unavailable) {
                continue;
            }
            let (g_start, g_end) = granule_bounds(g);
            if slice.row_start > g_start || slice.row_end < g_end {
                *state = GranuleDictRangeState::Unavailable;
                continue;
            }
            let local_start = usize::try_from(g_start - slice.row_start).unwrap_or(0);
            let local_end = usize::try_from(g_end - slice.row_start).unwrap_or(prim.len());
            let mut min_c = u32::MAX;
            let mut max_c = u32::MIN;
            let mut any = false;
            for i in local_start..local_end.min(prim.len()) {
                if !all_valid && !mask.value(i) {
                    continue;
                }
                let code_opt = match prim.ptype() {
                    vortex::array::dtype::PType::U32 => prim.as_slice::<u32>().get(i).copied(),
                    vortex::array::dtype::PType::U16 => {
                        prim.as_slice::<u16>().get(i).map(|&v| u32::from(v))
                    }
                    vortex::array::dtype::PType::U8 => {
                        prim.as_slice::<u8>().get(i).map(|&v| u32::from(v))
                    }
                    vortex::array::dtype::PType::U64 => prim
                        .as_slice::<u64>()
                        .get(i)
                        .and_then(|&v| u32::try_from(v).ok()),
                    _ => None,
                };
                if let Some(code) = code_opt {
                    min_c = min_c.min(code);
                    max_c = max_c.max(code);
                    any = true;
                }
            }
            if any {
                *state = match *state {
                    GranuleDictRangeState::Empty => GranuleDictRangeState::Exact(min_c, max_c),
                    GranuleDictRangeState::Exact(_, _) | GranuleDictRangeState::Unavailable => {
                        GranuleDictRangeState::Unavailable
                    }
                };
            }
        }
    }
    states
        .into_iter()
        .map(|s| match s {
            GranuleDictRangeState::Exact(lo, hi) => Some((lo, hi)),
            GranuleDictRangeState::Empty | GranuleDictRangeState::Unavailable => None,
        })
        .collect()
}

/// Bounded concurrency for fetching per-column zoned statistics during
/// [`build_prepared_file_index_from_file`].
const PREPARED_INDEX_COLUMN_CONCURRENCY: usize = 8;

/// Decoded per-zone integer sum state extracted once per stats column.
#[derive(Clone, Copy)]
enum ZoneSum {
    /// Exact non-overflowing `i128` sum.
    Value(i128),
    /// Sum overflowed `i128` (granule sum unavailable, `exact = false`).
    Overflow,
    /// All-null or absent sum (not an overflow).
    Empty,
    /// Null scalar in a non-struct sum column (overflow iff `zone_rows > null_count`).
    Null,
}

/// Canonicalizes a Vortex stats column into `Vec<Option<u32>>` in a single
/// vector execution pass instead of per-zone scalar dispatches.
fn extract_u32_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<u32>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u32::from(v)));
            }
        }
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u32::from(v)));
            }
        }
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I8 => {
            for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I16 => {
            for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u32::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        _ => out.resize(len, None),
    }
    out
}

/// Canonicalizes a Vortex stats column into `Vec<Option<u64>>` in a single
/// vector execution pass.
fn extract_u64_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<u64>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::I8 => {
            for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I16 => {
            for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(if all_valid || mask.value(i) {
                    u64::try_from(v).ok()
                } else {
                    None
                });
            }
        }
        _ => out.resize(len, None),
    }
    out
}

/// Canonicalizes a Vortex boolean stats column into `Vec<bool>` (`false` for
/// nulls) in a single vector execution pass.
fn extract_bool_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<bool> {
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::mask::Mask;

    let len = arr.len();
    let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
        return vec![false; len];
    };
    let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![false; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let bits = bool_arr.to_bit_buffer();
    (0..len)
        .map(|i| (all_valid || mask.value(i)) && bits.value(i))
        .collect()
}

/// Canonicalizes a Vortex `min`/`max` stats column into
/// `Vec<Option<StatScalar>>` in a single vector execution pass, preserving
/// exact [`stat_scalar_from_vortex`] type mapping.
fn extract_stat_scalar_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, PType};
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => {
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match prim.ptype() {
                PType::I8 => {
                    for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I16 => {
                    for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I32 => {
                    for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I64 => {
                    for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::I64(v)));
                    }
                }
                PType::U8 => {
                    for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U16 => {
                    for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U32 => {
                    for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::U64 => {
                    for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then(|| {
                                i64::try_from(v).map_or(StatScalar::U64(v), StatScalar::I64)
                            }),
                        );
                    }
                }
                PType::F16 => {
                    for (i, &v) in prim
                        .as_slice::<vortex::array::dtype::half::f16>()
                        .iter()
                        .enumerate()
                    {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F32 => {
                    for (i, &v) in prim.as_slice::<f32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F64 => {
                    for (i, &v) in prim.as_slice::<f64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::F64(v)));
                    }
                }
            }
            out
        }
        DType::Bool(_) => {
            let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let bits = bool_arr.to_bit_buffer();
            (0..len)
                .map(|i| (all_valid || mask.value(i)).then(|| StatScalar::Bool(bits.value(i))))
                .collect()
        }
        DType::Utf8(_) | DType::Binary(_) => {
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = vbv.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            (0..len)
                .map(|i| {
                    (all_valid || mask.value(i))
                        .then(|| StatScalar::Bytes(vbv.bytes_at(i).as_slice().to_vec()))
                })
                .collect()
        }
        _ => vec![None; len],
    }
}

/// Canonicalizes a Vortex integer/decimal/16-byte-binary sum value column into
/// `Vec<Option<i128>>` in a single vector execution pass.
fn extract_i128_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<Option<i128>> {
    use vortex::array::arrays::{DecimalArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, DecimalType, PType};
    use vortex::mask::Mask;

    let len = arr.len();
    match arr.dtype() {
        DType::Primitive(_, _) => {
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match prim.ptype() {
                PType::I8 => {
                    for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I16 => {
                    for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I32 => {
                    for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::I64 => {
                    for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U8 => {
                    for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U16 => {
                    for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U32 => {
                    for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::U64 => {
                    for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                PType::F16 | PType::F32 | PType::F64 => out.resize(len, None),
            }
            out
        }
        DType::Decimal(_, _) => {
            let Ok(dec) = arr.clone().execute::<DecimalArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = dec.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match dec.values_type() {
                DecimalType::I8 => {
                    let buf = dec.buffer::<i8>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I16 => {
                    let buf = dec.buffer::<i16>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I32 => {
                    let buf = dec.buffer::<i32>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I64 => {
                    let buf = dec.buffer::<i64>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(i128::from(v)));
                    }
                }
                DecimalType::I128 => {
                    let buf = dec.buffer::<i128>();
                    for (i, &v) in buf.as_slice().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(v));
                    }
                }
                DecimalType::I256 => out.resize(len, None),
            }
            out
        }
        DType::Binary(_) => {
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = vbv.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            (0..len)
                .map(|i| {
                    if !all_valid && !mask.value(i) {
                        return None;
                    }
                    let bytes = vbv.bytes_at(i);
                    let arr16 = <[u8; 16]>::try_from(bytes.as_slice()).ok()?;
                    Some(i128::from_le_bytes(arr16))
                })
                .collect()
        }
        _ => vec![None; len],
    }
}

/// Canonicalizes a Vortex `vortex.sum_i128` / `vortex.sum_v2` stats column
/// (either a partial struct `(sum, overflow, is_empty)` or a direct scalar
/// column) into `Vec<ZoneSum>` in a single vector execution pass.
fn extract_sum_column(
    arr: &vortex::array::ArrayRef,
    exec: &mut vortex::array::ExecutionCtx,
) -> Vec<ZoneSum> {
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::array::dtype::DType;
    use vortex::mask::Mask;

    let len = arr.len();
    if matches!(arr.dtype(), DType::Struct(..)) {
        let Ok(st) = arr.clone().execute::<StructArray>(exec) else {
            return vec![ZoneSum::Empty; len];
        };
        let Ok(mask) = st.validity().and_then(|v| v.execute_mask(len, exec)) else {
            return vec![ZoneSum::Empty; len];
        };
        let all_valid = matches!(mask, Mask::AllTrue(_));
        let nfields = st.names().len();
        let vals = if nfields > 0 {
            extract_i128_column(st.unmasked_field(0), exec)
        } else {
            vec![None; len]
        };
        let overflows = if nfields > 1 {
            extract_bool_column(st.unmasked_field(1), exec)
        } else {
            vec![false; len]
        };
        let empties = if nfields > 2 {
            extract_bool_column(st.unmasked_field(2), exec)
        } else {
            vec![false; len]
        };
        return (0..len)
            .map(|z| {
                if !all_valid && !mask.value(z) {
                    ZoneSum::Null
                } else if overflows.get(z).copied().unwrap_or(false) {
                    ZoneSum::Overflow
                } else if empties.get(z).copied().unwrap_or(false) {
                    ZoneSum::Empty
                } else if let Some(v) = vals.get(z).copied().flatten() {
                    ZoneSum::Value(v)
                } else {
                    ZoneSum::Empty
                }
            })
            .collect();
    }

    let Ok(mask) = arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![ZoneSum::Empty; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let vals = extract_i128_column(arr, exec);
    (0..len)
        .map(|z| {
            if !all_valid && !mask.value(z) {
                ZoneSum::Null
            } else if let Some(v) = vals.get(z).copied().flatten() {
                ZoneSum::Value(v)
            } else {
                ZoneSum::Empty
            }
        })
        .collect()
}

/// Builds a [`PreparedFileIndex`] from an opened [`VortexFile`], populating
/// both footer totals and real per-granule (`8,192`-parent-row) auxiliary
/// statistics (including partial final granules, `null_count`, `nan_count`,
/// `sum_i128`/`sum_overflow`, parent-row-mapped `dict_code_range`, unknown/inexact
/// legacy markers, and stable Iceberg field IDs).
///
/// Fetches per-column zoned statistics with bounded concurrency
/// ([`PREPARED_INDEX_COLUMN_CONCURRENCY`]) and canonicalizes each stats column
/// once per column to avoid per-zone scalar dispatch overhead.
pub(crate) async fn build_prepared_file_index_from_file(
    file: &VortexFile,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    session: &VortexSession,
) -> PreparedFileIndex {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::layouts::zoned::Zoned;

    let mut index = build_prepared_file_index_with_schema(file.footer(), sealed_schema);
    let row_count = file.row_count();
    let root_children = file.footer().layout().children().unwrap_or_default();
    let col_count = index.columns.len();

    let mut col_results: Vec<(usize, Option<u32>, Vec<GranuleStats>)> =
        futures_util::stream::iter(0..col_count)
            .map(|col_idx| {
                let col_layout = root_children.get(col_idx).cloned();
                async move {
                    let Some(col_layout) = col_layout else {
                        let granules = if row_count > 0 {
                            vec![GranuleStats {
                                row_range: (0, row_count),
                                min: None,
                                max: None,
                                non_null: None,
                                null_count: None,
                                nan_count: None,
                                sum_i128: None,
                                sum_overflow: false,
                                dict_code_range: None,
                                exact: false,
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
                    };
                    let is_float_col = matches!(
                        col_layout.dtype(),
                        vortex::array::dtype::DType::Primitive(
                            vortex::array::dtype::PType::F16
                                | vortex::array::dtype::PType::F32
                                | vortex::array::dtype::PType::F64,
                            _
                        )
                    );
                    // Locate the top-level `Zoned` layout for this column
                    // (skipping Bloom wrappers when present).
                    let zoned_layout = if col_layout.is::<Zoned>() {
                        Some(col_layout.clone())
                    } else {
                        col_layout
                            .children()
                            .ok()
                            .and_then(|ch| ch.into_iter().find(|c| c.is::<Zoned>()))
                    };
                    let Some(zoned_layout) = zoned_layout else {
                        let granules = if row_count > 0 {
                            let dict_ranges = map_dict_code_ranges_by_parent_rows(
                                file,
                                &col_layout,
                                usize::try_from(row_count).unwrap_or(8_192),
                                1,
                                session,
                            )
                            .await;
                            vec![GranuleStats {
                                row_range: (0, row_count),
                                min: None,
                                max: None,
                                non_null: None,
                                null_count: None,
                                nan_count: None,
                                sum_i128: None,
                                sum_overflow: false,
                                dict_code_range: dict_ranges.first().copied().flatten(),
                                exact: false,
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
                    };
                    let Some((zone_len, stats)) =
                        read_zoned_stats_struct(file, &zoned_layout, session).await
                    else {
                        let granules = if row_count > 0 {
                            vec![GranuleStats {
                                row_range: (0, row_count),
                                min: None,
                                max: None,
                                non_null: None,
                                null_count: None,
                                nan_count: None,
                                sum_i128: None,
                                sum_overflow: false,
                                dict_code_range: None,
                                exact: false,
                            }]
                        } else {
                            Vec::new()
                        };
                        return (col_idx, None, granules);
                    };
                    let granule_rows = Some(u32::try_from(zone_len).unwrap_or(8_192));
                    let nzones = stats.len();
                    let dict_ranges = map_dict_code_ranges_by_parent_rows(
                        file,
                        &zoned_layout,
                        zone_len,
                        nzones,
                        session,
                    )
                    .await;

                    let names = stats.names();
                    let find_col = |prefixes: &[&str]| -> Option<usize> {
                        names.iter().position(|n| {
                            let s = n.as_ref();
                            prefixes.iter().any(|p| s == *p || s.starts_with(p))
                        })
                    };
                    let min_idx = find_col(&["min", "vortex.min", "vortex.bounded_min"]);
                    let max_idx = find_col(&["max", "vortex.max", "vortex.bounded_max"]);
                    let min_trunc_idx = find_col(&["min_is_truncated"]);
                    let max_trunc_idx = find_col(&["max_is_truncated"]);
                    let null_idx = find_col(&["null_count", "vortex.null_count"]);
                    let nan_idx = find_col(&["nan_count", "vortex.nan_count"]);
                    let sum_col =
                        find_col(&["vortex.sum_i128"]).or_else(|| find_col(&["vortex.sum_v2"]));

                    let mut exec = session.create_execution_ctx();
                    let mins = min_idx
                        .map(|i| extract_stat_scalar_column(stats.unmasked_field(i), &mut exec));
                    let maxs = max_idx
                        .map(|i| extract_stat_scalar_column(stats.unmasked_field(i), &mut exec));
                    let min_truncs = min_trunc_idx
                        .map(|i| extract_bool_column(stats.unmasked_field(i), &mut exec));
                    let max_truncs = max_trunc_idx
                        .map(|i| extract_bool_column(stats.unmasked_field(i), &mut exec));
                    let nulls =
                        null_idx.map(|i| extract_u64_column(stats.unmasked_field(i), &mut exec));
                    let nans =
                        nan_idx.map(|i| extract_u64_column(stats.unmasked_field(i), &mut exec));
                    let sums =
                        sum_col.map(|i| extract_sum_column(stats.unmasked_field(i), &mut exec));

                    let mut granules = Vec::with_capacity(nzones);
                    let mut mins_iter = mins.map(IntoIterator::into_iter);
                    let mut maxs_iter = maxs.map(IntoIterator::into_iter);
                    for z in 0..nzones {
                        let start = (z as u64).saturating_mul(zone_len as u64);
                        let end = start.saturating_add(zone_len as u64).min(row_count);
                        let zone_rows = end.saturating_sub(start);

                        let mut exact = true;
                        let min = mins_iter.as_mut().and_then(Iterator::next).flatten();
                        let max = maxs_iter.as_mut().and_then(Iterator::next).flatten();
                        if min_truncs
                            .as_ref()
                            .and_then(|v| v.get(z).copied())
                            .unwrap_or(false)
                        {
                            exact = false;
                        }
                        if max_truncs
                            .as_ref()
                            .and_then(|v| v.get(z).copied())
                            .unwrap_or(false)
                        {
                            exact = false;
                        }
                        let null_count = nulls.as_ref().and_then(|v| v.get(z).copied().flatten());
                        if null_count.is_none() {
                            exact = false;
                        }
                        let mut nan_count = nans.as_ref().and_then(|v| v.get(z).copied().flatten());
                        if nan_count.is_none() {
                            if is_float_col {
                                exact = false;
                            } else {
                                nan_count = Some(0);
                            }
                        }

                        let mut sum_i128 = None;
                        let mut sum_overflow = false;
                        if let Some(zone_sum) = sums.as_ref().and_then(|v| v.get(z).copied()) {
                            match zone_sum {
                                ZoneSum::Value(v) => sum_i128 = Some(v),
                                ZoneSum::Overflow => {
                                    sum_overflow = true;
                                    exact = false;
                                }
                                ZoneSum::Null => {
                                    if zone_rows > null_count.unwrap_or(0) {
                                        sum_overflow = true;
                                        exact = false;
                                    }
                                }
                                ZoneSum::Empty => {}
                            }
                        }

                        let dict_code_range = dict_ranges.get(z).copied().flatten();
                        let non_null = null_count.map(|nc| {
                            u32::try_from(zone_rows.saturating_sub(nc)).unwrap_or(u32::MAX)
                        });
                        granules.push(GranuleStats {
                            row_range: (start, end),
                            min,
                            max,
                            non_null,
                            null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                            nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                            sum_i128,
                            sum_overflow,
                            dict_code_range,
                            exact,
                        });
                    }
                    (col_idx, granule_rows, granules)
                }
            })
            .buffer_unordered(PREPARED_INDEX_COLUMN_CONCURRENCY)
            .collect()
            .await;

    col_results.sort_unstable_by_key(|(col_idx, _, _)| *col_idx);
    for (col_idx, granule_rows, granules) in col_results {
        if let Some(gr) = granule_rows {
            index.granule_rows = gr;
        }
        index.columns[col_idx].granules = granules;
    }

    index
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::ops::Range;
    use std::sync::Mutex;

    use arrow::array::{Array, AsArray, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Int64Type, Schema};
    use async_trait::async_trait;
    use bytes::Bytes;
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use futures_util::stream::BoxStream;
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
    };
    use serde_json::{Value, json};
    use vortex::array::VortexSessionExecute as _;
    use vortex::arrow::{ArrowSessionExt as _, ExecuteArrowExt as _};
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::LayoutRef;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    use super::super::exec::is_tenant_invariant_error;
    use super::super::exec::tests::FIXTURE_TENANT;
    use super::super::nested_pushdown::tests::{
        HotTable, fixture_batch, json_rows, logical_schema, texts, variant_of, write_file,
    };
    use super::*;
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::storage::BifrostStorage;
    use crate::storage::file_cache::CacheOutcome;
    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::KEY_TENANT;
    use crate::vortex::tests::{open, write_sealed, write_with_segments};
    use wyrd_types::variant::variant_field;

    /// The ranged reads and `HEAD` requests a logged store served, in order.
    #[derive(Debug, Default)]
    pub(crate) struct ReadLog {
        ranges: Mutex<Vec<object_store::GetRange>>,
        heads: std::sync::atomic::AtomicUsize,
    }

    impl ReadLog {
        /// The byte ranges read so far from an object of `len` bytes.
        ///
        /// # Panics
        /// Panics when a logged range does not fit the object.
        pub(crate) fn ranges(&self, len: u64) -> Vec<Range<u64>> {
            self.ranges
                .lock()
                .expect("read log")
                .iter()
                .map(|range| range.as_range(len).expect("a logged range fits"))
                .collect()
        }

        /// Number of `HEAD` requests served so far.
        pub(crate) fn head_count(&self) -> usize {
            self.heads.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Logs `range`.
        fn push(&self, range: object_store::GetRange) {
            self.ranges.lock().expect("read log").push(range);
        }

        /// Logs one `HEAD` request.
        fn push_head(&self) {
            self.heads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A store that logs every ranged read before delegating it.
    #[derive(Debug)]
    pub(crate) struct LoggedStore {
        /// The store every call delegates to.
        pub(crate) inner: Arc<dyn ObjectStore>,
        /// Where ranged reads are logged.
        pub(crate) log: Arc<ReadLog>,
    }

    impl fmt::Display for LoggedStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "LoggedStore({})", self.inner)
        }
    }

    #[async_trait]
    impl ObjectStore for LoggedStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            if options.head {
                self.log.push_head();
            }
            if let Some(range) = &options.range {
                self.log.push(range.clone());
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            for range in ranges {
                self.log.push(range.clone().into());
            }
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&Path>,
            offset: &Path,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }

        async fn rename_opts(
            &self,
            from: &Path,
            to: &Path,
            options: RenameOptions,
        ) -> object_store::Result<()> {
            self.inner.rename_opts(from, to, options).await
        }
    }

    /// The fixture warehouse under `root`, its store logging ranged reads to
    /// `log`.
    ///
    /// # Panics
    /// Panics when the fixture storage is shared.
    pub(in crate::oracle) fn logged_warehouse(
        root: &std::path::Path,
        log: &Arc<ReadLog>,
    ) -> Arc<BifrostIcebergStorage> {
        let Ok(storage) = Arc::try_unwrap(BifrostStorage::for_test(root, true)) else {
            panic!("a fresh fixture storage is unshared");
        };
        let log = Arc::clone(log);
        let storage = storage.with_objects_for_test(|inner| Arc::new(LoggedStore { inner, log }));
        Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", root.display()),
        ))
    }

    /// The fixture rows as a sealed Vortex object for the fixture tenant.
    fn vortex_fixture(shredded: bool) -> Bytes {
        Bytes::from(write_sealed(&fixture_batch(shredded), &[], *FIXTURE_TENANT))
    }

    /// The byte ranges of every segment under the layout at `path` in
    /// `bytes`'s footer, each name a child of the layout before it, past
    /// any wrapping layout.
    ///
    /// # Panics
    /// Panics when a name is not a child on the path.
    pub(crate) fn segment_ranges(bytes: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
        let file = open(bytes.to_vec());
        let mut node: LayoutRef = Arc::clone(file.footer().layout());
        for name in path {
            let parent = node;
            node = parent
                .depth_first_traversal()
                .map(|layout| layout.expect("layout"))
                .find_map(|layout| {
                    layout
                        .child_names()
                        .zip(layout.children().expect("children"))
                        .find_map(|(child, layout)| (child.as_ref() == *name).then_some(layout))
                })
                .unwrap_or_else(|| panic!("no child {name} on {path:?}"));
        }
        let segments = file.footer().segment_map();
        node.depth_first_traversal()
            .flat_map(|layout| layout.expect("layout").segment_ids())
            .map(|id| {
                let spec = &segments[*id as usize];
                spec.offset..spec.offset + u64::from(spec.length)
            })
            .collect()
    }

    /// Whether any of `reads` overlaps any of `segments`.
    pub(crate) fn overlaps(reads: &[Range<u64>], segments: &[Range<u64>]) -> bool {
        reads.iter().any(|read| {
            segments
                .iter()
                .any(|segment| read.start < segment.end && segment.start < read.end)
        })
    }

    /// A Vortex hot leaf returns exactly what the Parquet hot leaf returns for
    /// the same rows, shredded or not: struct fields and a null struct,
    /// Variant keys across shredded, residual, mistyped and absent values,
    /// whole Variants, span-shaped lists of Variants, and a pushed Variant
    /// predicate.
    #[tokio::test]
    async fn vortex_hot_scan_reads_exactly_what_parquet_reads() {
        for shredded in [true, false] {
            let parquet = HotTable::new(&write_file(shredded), logical_schema());
            let vortex = HotTable::new_vortex(&vortex_fixture(shredded), logical_schema());
            for sql in [
                "SELECT s['a'] AS s_a, s['b'] AS s_b, v ->> 'a' AS v_a, v ->> 'b' AS v_b, \
                 v ->> 'c' AS v_c FROM t ORDER BY id",
                "SELECT id, s FROM t ORDER BY id",
                "SELECT id FROM t WHERE v ->> 'a' = '2' ORDER BY id",
            ] {
                let expected = parquet.sql(sql).await;
                let read = vortex.sql(sql).await;
                assert_eq!(
                    read.columns(),
                    expected.columns(),
                    "{sql}, shredded {shredded}"
                );
            }
            assert_eq!(
                json_rows(
                    vortex
                        .sql("SELECT v FROM t ORDER BY id")
                        .await
                        .column(0)
                        .as_ref()
                ),
                [
                    json!({"a": 1, "b": "x"}),
                    json!({"a": 2, "c": true}),
                    json!({"a": "str"}),
                    Value::Null,
                ],
                "shredded {shredded}"
            );
            let events = "SELECT id, events FROM t ORDER BY id";
            let (read, expected) = (vortex.sql(events).await, parquet.sql(events).await);
            assert_eq!(read.num_rows(), expected.num_rows());
            let attributes = |batch: &RecordBatch| {
                let lists = batch.column(1).as_list::<i32>();
                (0..lists.len())
                    .map(|row| {
                        (!lists.is_null(row)).then(|| {
                            let element = lists.value(row);
                            let element = element.as_struct();
                            (
                                texts(
                                    &RecordBatch::from(element.clone())
                                        .project(&[0])
                                        .expect("name"),
                                ),
                                json_rows(element.column(1).as_ref()),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                attributes(&read),
                attributes(&expected),
                "shredded {shredded}"
            );
        }
    }

    /// The bytes an open reads before it knows the file's layout: the
    /// footer read covers at most this many bytes at the object's tail.
    const FOOTER_WINDOW: u64 = 1 << 16;

    /// The ranges of the segments under `path` in `file` that lie wholly
    /// before its footer window, so only a payload read can fetch them.
    pub(crate) fn payload_ranges(file: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
        let window = file.len() as u64 - FOOTER_WINDOW;
        segment_ranges(file, path)
            .into_iter()
            .filter(|range| range.end <= window)
            .collect()
    }

    /// Reading one shredded Variant key fetches that key's typed leaf and
    /// never the bytes of its shredded sibling.
    #[tokio::test]
    async fn vortex_variant_key_read_skips_its_shredded_sibling() {
        let rows = 50_000_i64;
        let documents = (0..rows)
            .map(|row| {
                format!(
                    r#"{{"a":{row},"b":"{}"}}"#,
                    hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
                )
            })
            .collect::<Vec<_>>();
        let documents = documents
            .iter()
            .map(|doc| Some(doc.as_str()))
            .collect::<Vec<_>>();
        let variant = variant_of(
            &documents,
            Some([("a", DataType::Int64), ("b", DataType::Utf8)]),
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            variant_field("v", true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("v", variant.data_type().clone(), true)
                    .with_metadata(variant_field("v", true).metadata().clone()),
            ])),
            vec![Arc::new(Int64Array::from_iter_values(0..rows)), variant],
        )
        .expect("batch");
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let own = payload_ranges(&file, &["v", "typed_value", "a"]);
        let sibling = payload_ranges(&file, &["v", "typed_value", "b"]);
        assert!(
            !own.is_empty() && !sibling.is_empty(),
            "both leaves precede the footer"
        );

        let table = HotTable::new_vortex(&file, schema);
        let read = table.sql("SELECT v ->> 'a' FROM t WHERE id = 49999").await;
        assert_eq!(texts(&read), [vec![Some("49999".to_owned())]]);
        let reads = table.reads().ranges(file.len() as u64);
        assert!(overlaps(&reads, &own), "the key's own leaf is read");
        assert!(
            !overlaps(&reads, &sibling),
            "the sibling leaf is not read: {reads:?}, sibling {sibling:?}"
        );
    }

    /// A file too large for the opening footer read: `rows` ids and names.
    pub(in crate::oracle) fn large_batch(rows: i64) -> RecordBatch {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(Field::new("id", DataType::Int64, false), "1"),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(Int64Array::from_iter_values(0..rows)),
                Arc::new(StringArray::from_iter_values((0..rows).map(|row| {
                    hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
                }))),
            ],
        )
        .expect("batch")
    }

    /// A repeated hot scan of a warehouse object is served from the node's
    /// byte cache: the second query returns the same rows and reads no data
    /// segment from the store.
    #[tokio::test]
    async fn vortex_repeated_hot_scan_reads_segments_from_the_byte_cache() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&file, batch.schema());
        let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
        let first = table.sql(sql).await;
        assert_eq!(first.num_rows(), 10);
        let stored = table.reads().ranges(len).len();
        assert!(stored > 0, "the first scan reads the store");
        assert_eq!(table.sql(sql).await, first);
        assert_eq!(
            table.reads().ranges(len).len(),
            stored,
            "the repeated scan is served from the cache: {:?} of {len}",
            table.reads().ranges(len)
        );
    }

    /// A warehouse object that vanished after its footer and one column's
    /// segments were cached fails as stale via [`StaleMarkingReads`] when a
    /// subsequent scan fetches an uncached segment (Scenario 3.2).
    ///
    /// # Panics
    /// Panics when the second scan yields rows or fails without the stale marker.
    #[tokio::test]
    async fn vanished_vortex_object_fails_as_stale_on_uncached_segment() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());
        // Warm footer + `id` column segment; `name` remains uncached.
        assert_eq!(table.sql("SELECT id FROM t").await.num_rows(), 20_000);
        table.remove_vortex_object();
        // Querying the uncached `name` column must fail as stale via StaleMarkingReads.
        let plan = table.plan("SELECT name FROM t").await;
        let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
            .await
            .expect_err("a vanished object with an uncached segment must fail as stale");
        assert!(
            super::super::exec::is_stale_iceberg_object_error(&error),
            "{error}"
        );
    }

    /// Warm footer-cache hits on snapshot-pinned immutable warehouse objects
    /// issue zero `store.head()` calls (Scenario 3.1).
    #[tokio::test]
    async fn warm_footer_cache_issues_zero_head_calls() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());
        let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
        assert_eq!(table.sql(sql).await.num_rows(), 10);
        let heads_after_first = table.reads().head_count();
        assert_eq!(table.sql(sql).await.num_rows(), 10);
        assert_eq!(
            table.reads().head_count(),
            heads_after_first,
            "warm footer-cache hits must issue zero store.head() calls"
        );
    }

    /// Cross-query [`OpenedVortexFileCache`] reuses the validated `VortexFile`
    /// and `LayoutReader` for the same `(path, tenant)` and rejects a wrong
    /// tenant against the same cached path with `QueryTenantInvariant`
    /// (Scenario 3.2).
    #[tokio::test]
    async fn opened_vortex_file_cache_reuses_entry_and_isolates_tenants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let batch = large_batch(2_000);
        let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let size = bytes.len() as u64;
        let path = Path::from("tenant/cache_test.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let store = warehouse.storage().objects();
        let meta_cache = warehouse
            .storage()
            .metadata_cache()
            .expect("metadata cache");
        let data_cache = warehouse.storage().data_cache();
        let resources = warehouse.storage().metadata_resources();

        let first = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("first open");
        let second = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("second open hits cross-query cache");
        assert!(
            Arc::ptr_eq(&first, &second),
            "second open must reuse the exact cached CachedOpenedVortexFile"
        );

        let wrong_tenant = DataTenantId::new_v7();
        let err = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            wrong_tenant,
            path.to_string(),
            size,
        )
        .await
        .expect_err("wrong tenant against cached path must fail");
        assert!(
            is_tenant_invariant_error(&err),
            "expected QueryTenantInvariant, got: {err}"
        );
    }

    /// A cached segment lookup that Vortex polled once and then left waiting
    /// does not keep a lookup the scan demands from finishing: a lookup reads
    /// no store, so each is answered on its first poll.
    ///
    /// # Panics
    /// Panics when a lookup is not answered on its first poll, or the
    /// demanded lookup does not return its cached segment within the
    /// deadline.
    #[tokio::test]
    async fn cached_segment_lookups_finish_beside_unpolled_lookups() {
        use futures_util::FutureExt as _;

        let path = Path::from("object.vortex");
        let cache = Arc::new(RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        ));
        for id in 0..8 {
            cache.put_segment(&path, id, &[1; 8], 8);
        }
        let segments = CachedSegments {
            cache: Some(cache),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: true,
        };
        let mut waiting: Vec<_> = (0..7).map(|id| segments.get(SegmentId::from(id))).collect();
        for lookup in &mut waiting {
            assert!(
                lookup.now_or_never().is_some(),
                "a cached lookup is answered on its first poll"
            );
        }
        let demanded = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            segments.get(SegmentId::from(7)),
        )
        .await
        .expect("the demanded lookup finishes")
        .expect("the object exists");
        assert_eq!(demanded.as_deref(), Some(&[1_u8; 8][..]));
    }

    /// `trace_id = <16-byte literal>` over a `FixedSizeBinary(16)` Bloom
    /// column runs natively in the Vortex scan, keeps exactly its row, and
    /// for an absent value reads no data segment: every Bloom zone rules it
    /// out.
    #[tokio::test]
    async fn vortex_trace_id_equality_is_native_and_bloom_pruned() {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let rows = 4 * 8192_u32;
        let trace = |row: u32| {
            let mut trace = [0_u8; 16];
            trace.copy_from_slice(&blake3::hash(&row.to_le_bytes()).as_bytes()[..16]);
            trace
        };
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(
                    Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                    "1",
                ),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter((0..rows).map(trace))
                        .expect("trace ids"),
                ),
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|row| format!("span-{row}")),
                )),
            ],
        )
        .expect("batch");
        let file = Bytes::from(write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT));
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&file, batch.schema());
        let query = |trace: [u8; 16]| {
            format!(
                "SELECT name FROM t WHERE trace_id = X'{}'",
                hex::encode(trace)
            )
        };

        let plan = table.plan(&query(trace(20_000))).await;
        let names = table.run(Arc::clone(&plan)).await;
        assert_eq!(
            names
                .iter()
                .flat_map(|batch| batch.column(0).as_string::<i32>().iter())
                .collect::<Vec<_>>(),
            [Some("span-20000")]
        );
        assert!(
            crate::vortex::tests::filter_in_vortex_scan(plan.as_ref()),
            "the equality runs natively in the Vortex scan: {plan:?}"
        );

        let before = table.reads().ranges(len).len();
        let plan = table.plan(&query([0xAB; 16])).await;
        assert!(
            table
                .run(Arc::clone(&plan))
                .await
                .iter()
                .all(|batch| batch.num_rows() == 0)
        );
        let data = [
            segment_ranges(&file, &["trace_id"]),
            segment_ranges(&file, &["name"]),
        ]
        .concat()
        .into_iter()
        .filter(|range| range.end <= len - FOOTER_WINDOW)
        .collect::<Vec<_>>();
        let reads = table.reads().ranges(len).split_off(before);
        assert!(!data.is_empty(), "the data segments precede the footer");
        assert!(
            !overlaps(&reads, &data),
            "an absent trace reads no data segment: {reads:?}"
        );
    }

    /// An object with a foreign or missing tenant, or no schema segment, is
    /// refused when it is opened: the scan fails with the tenant invariant
    /// for a tenant failure and the seal refusal otherwise, emits no rows,
    /// and reads only the object's tail, while a sealed object reads its
    /// payload.
    #[tokio::test]
    async fn vortex_hot_scan_refuses_unproven_objects_before_their_payload() {
        let batch = large_batch(100_000);
        let schema = batch.schema();
        let no_schema = vec![
            (
                KEY_TENANT,
                vortex::buffer::ByteBuffer::copy_from(FIXTURE_TENANT.to_string().as_bytes()),
            ),
            (
                crate::vortex::KEY_IDENTITY,
                vortex::buffer::ByteBuffer::copy_from(b"{}"),
            ),
        ];
        for (file, tenant_refusal) in [
            (write_sealed(&batch, &[], DataTenantId::new_v7()), true),
            (write_with_segments(&batch, Vec::new()), true),
            (write_with_segments(&batch, no_schema), false),
        ] {
            let len = file.len() as u64;
            assert!(
                len > 4 * FOOTER_WINDOW,
                "the payload lies before the footer window"
            );
            let table = HotTable::new_vortex(&Bytes::from(file), Arc::clone(&schema));
            let plan = table.plan("SELECT name FROM t").await;
            let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
                .await
                .expect_err("an unproven object is refused");
            assert_eq!(is_tenant_invariant_error(&error), tenant_refusal, "{error}");
            let reads = table.reads().ranges(len);
            assert!(
                reads.iter().all(|read| read.start >= len - FOOTER_WINDOW),
                "a refused object is read only in its footer window: {reads:?}"
            );
        }

        let file = write_sealed(&batch, &[], *FIXTURE_TENANT);
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&Bytes::from(file), schema);
        assert_eq!(table.sql("SELECT name FROM t").await.num_rows(), 100_000);
        assert!(
            table
                .reads()
                .ranges(len)
                .iter()
                .any(|read| read.start < len - FOOTER_WINDOW),
            "a sealed object reads its payload"
        );
    }

    /// A table that renamed a column and added a nullable one reads a Vortex
    /// object by field ID exactly as it reads the Parquet object: the renamed
    /// column keeps its values and the added one reads null.
    #[tokio::test]
    async fn vortex_hot_scan_resolves_renames_and_additions_by_field_id() {
        let with_id = |field: &Field, name: &str, id: &str| {
            Field::new(name, field.data_type().clone(), field.is_nullable()).with_metadata(
                HashMap::from([(PARQUET_FIELD_ID.to_owned(), id.to_owned())]),
            )
        };
        let logical = logical_schema();
        let evolved = Arc::new(Schema::new(vec![
            with_id(logical.field(0), "ident", "1"),
            with_id(&Field::new("added", DataType::Utf8, true), "added", "99"),
        ]));
        let sql = "SELECT ident, added FROM t ORDER BY ident";
        let read = HotTable::new_vortex(&vortex_fixture(true), Arc::clone(&evolved))
            .sql(sql)
            .await;
        let expected = HotTable::new(&write_file(true), evolved).sql(sql).await;
        assert_eq!(read.columns(), expected.columns());
        assert_eq!(
            read.column(0).as_primitive::<Int64Type>().values().to_vec(),
            [1, 2, 3, 4]
        );
        assert_eq!(read.column(1).null_count(), 4);
    }

    /// A span-shaped `FixedSizeBinary` Bloom column is written as a
    /// `wyrd.bloom.v1` filter recorded in the seal with its field ID and the
    /// shared FPP, reads back at its declared width, and an equality
    /// predicate on it keeps exactly its row for every inserted value.
    #[tokio::test]
    async fn vortex_bloom_column_keeps_every_inserted_value() {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let traces = 1_u8..=40;
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(
                    Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                    "1",
                ),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter(
                        traces.clone().map(|trace| [trace; 16]),
                    )
                    .expect("trace ids"),
                ),
                Arc::new(StringArray::from_iter_values(
                    traces.clone().map(|trace| format!("span-{trace}")),
                )),
            ],
        )
        .expect("batch");
        let file = write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT);
        assert_eq!(
            Vec::from_iter(crate::vortex::evidence::bloom_columns(
                open(file.clone()).footer()
            )),
            ["trace_id"]
        );
        let table = HotTable::new_vortex(&Bytes::from(file), batch.schema());
        assert_eq!(
            table
                .sql("SELECT trace_id FROM t ORDER BY name")
                .await
                .column(0)
                .data_type(),
            &DataType::FixedSizeBinary(16)
        );
        for trace in traces {
            let names = table
                .sql(&format!(
                    "SELECT name FROM t WHERE trace_id = X'{}'",
                    hex::encode([trace; 16])
                ))
                .await;
            assert_eq!(texts(&names), [vec![Some(format!("span-{trace}"))]]);
        }
    }

    /// A bulk scan with `cache_writes = false` must still read hot segments
    /// from [`RangeCache`] while refusing to insert new segments or evict hot
    /// entries.
    #[tokio::test]
    async fn cached_segments_scan_resistance_preserves_hot_segments() {
        let cache = Arc::new(RangeCache::new(
            1_024,
            crate::resources::OracleResources::for_test().metadata(),
        ));
        let path = Path::from("tenant/spans/hot.vortex");
        let hot_writer = CachedSegments {
            cache: Some(Arc::clone(&cache)),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: true,
        };
        hot_writer
            .put(SegmentId::from(1), ByteBuffer::copy_from(vec![7_u8; 512]))
            .await
            .expect("hot segment put");

        let bulk_reader = CachedSegments {
            cache: Some(Arc::clone(&cache)),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: false,
        };
        // Bulk scan still benefits from hot cached segment 1.
        let hit = bulk_reader
            .get(SegmentId::from(1))
            .await
            .expect("hot get")
            .expect("hot segment must hit");
        assert_eq!(hit.as_slice(), &[7_u8; 512]);

        // Bulk scan writes many segments exceeding cache limit; none are admitted.
        for seg in 2..10_u32 {
            bulk_reader
                .put(SegmentId::from(seg), ByteBuffer::copy_from(vec![9_u8; 512]))
                .await
                .expect("bulk put");
        }
        assert!(
            cache.peek_segment(&path, 2).is_none(),
            "bulk scan with cache_writes=false must not insert into RangeCache"
        );
        assert!(
            cache.peek_segment(&path, 1).is_some(),
            "bulk scan with cache_writes=false must not evict hot segments"
        );
    }

    /// Scenario 5.1: `VortexSource` enables `scan_v2 = true` (preserved through
    /// `VortexPhysicalCodec`), accepts `DynamicFilterPhysicalExpr` for TopK
    /// (`ORDER BY ... LIMIT N`), returns exact rows, and reports non-zero
    /// `bytes_scanned` metrics.
    ///
    /// # Panics
    /// Panics if `scan_v2` is not enabled, codec round-trip drops `scan_v2`,
    /// TopK dynamic filter pushdown is absent, rows differ, or `bytes_scanned`
    /// is zero.
    #[tokio::test]
    async fn vortex_v2_topk_dynamic_filter_and_codec_roundtrip() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());

        let plan = table
            .plan("SELECT id, name FROM t ORDER BY id DESC LIMIT 10")
            .await;
        // Re-run DataFusion's FilterPushdown after HotTable swaps in VortexSource so
        // SortExec::TopK pushes its DynamicFilterPhysicalExpr into VortexSource.
        let plan = datafusion::physical_optimizer::PhysicalOptimizerRule::optimize(
            &datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new_post_optimization(
            ),
            plan,
            table.context().state().config_options(),
        )
        .expect("FilterPushdown optimize");
        let display = datafusion::physical_plan::displayable(plan.as_ref())
            .indent(true)
            .to_string();
        assert!(
            display.contains("DynamicFilter"),
            "TopK plan must push DynamicFilter into VortexSource (scan_v2=true):\n{display}"
        );

        // Verify VortexPhysicalCodec preserves scan_v2 = true on DataSourceExec.
        let mut found_vortex = false;
        let codec = vortex_stage_codec();
        datafusion::common::tree_node::TreeNode::apply(&plan, |node| {
            if let Some(exec) = (node.as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
                )
                && let Some(src) = (config.file_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<VortexSource>()
            {
                assert!(src.options().scan_v2, "VortexSource must enable scan_v2");
                let encoded = datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec(
                    Arc::clone(node),
                    &codec,
                )
                .expect("encode DataSourceExec");
                let decoded =
                    datafusion_proto::bytes::physical_plan_from_bytes_with_extension_codec(
                        &encoded,
                        &table.context().task_ctx(),
                        &codec,
                    )
                    .expect("decode DataSourceExec");
                let decoded_exec = (decoded.as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                    .expect("decoded DataSourceExec");
                let decoded_cfg = (decoded_exec.data_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>()
                    .expect("decoded FileScanConfig");
                let decoded_src = (decoded_cfg.file_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<VortexSource>()
                    .expect("decoded VortexSource");
                assert!(
                    decoded_src.options().scan_v2,
                    "VortexPhysicalCodec must preserve scan_v2 = true"
                );
                found_vortex = true;
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk plan");
        assert!(found_vortex, "plan must contain a VortexSource");

        let batches =
            datafusion::physical_plan::collect(Arc::clone(&plan), table.context().task_ctx())
                .await
                .expect("collect TopK");
        let ids: Vec<i64> = batches
            .iter()
            .flat_map(|b| {
                b.column(0)
                    .as_primitive::<Int64Type>()
                    .values()
                    .iter()
                    .copied()
            })
            .collect();
        let expected: Vec<i64> = (19_990..20_000).rev().collect();
        assert_eq!(ids, expected, "TopK must return exact top 10 rows");

        let mut total_bytes_scanned = 0_usize;
        datafusion::common::tree_node::TreeNode::apply(&plan, |node| {
            if let Some(metrics) = node.metrics()
                && let Some(bytes) = metrics.sum_by_name("bytes_scanned")
            {
                total_bytes_scanned += bytes.as_usize();
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk metrics");
        assert!(
            total_bytes_scanned > 0,
            "V2 TopK scan must report non-zero bytes_scanned"
        );
    }

    /// Scenario 5.1: Hash join and selective filter on Vortex V2 return exact
    /// rows and report truthful `bytes_scanned` and zone-pruning metrics.
    ///
    /// # Panics
    /// Panics if results are wrong or V2 scan metrics are missing.
    #[tokio::test]
    async fn vortex_v2_hash_join_and_selective_filter_report_truthful_metrics() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());

        // Hash join with dynamic filter pushdown between two Vortex scans.
        let join_rows = table
            .sql(
                "SELECT a.id, a.name FROM t AS a \
                 JOIN t AS b ON a.id = b.id \
                 WHERE b.id IN (10, 15000, 19999) \
                 ORDER BY a.id",
            )
            .await;
        let join_ids: Vec<i64> = join_rows
            .column(0)
            .as_primitive::<Int64Type>()
            .values()
            .to_vec();
        assert_eq!(join_ids, vec![10, 15_000, 19_999]);

        // Selective filter triggering V2 zone pruning.
        let filter_plan = table.plan("SELECT id, name FROM t WHERE id >= 19500").await;
        let batches = datafusion::physical_plan::collect(
            Arc::clone(&filter_plan),
            table.context().task_ctx(),
        )
        .await
        .expect("collect selective filter");
        let row_count: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(row_count, 500);

        let mut bytes_scanned = 0_usize;
        let mut page_rows_pruned = 0_usize;
        let mut rg_pruned = 0_usize;
        datafusion::common::tree_node::TreeNode::apply(&filter_plan, |node| {
            if let Some(metrics) = node.metrics() {
                for metric in metrics.iter() {
                    match metric.value() {
                        datafusion::physical_plan::metrics::MetricValue::Count { name, count }
                            if name.as_ref() == "bytes_scanned" =>
                        {
                            bytes_scanned += count.value();
                        }
                        datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                            name,
                            pruning_metrics,
                        } if name.as_ref() == "page_index_rows_pruned" => {
                            page_rows_pruned += pruning_metrics.pruned();
                        }
                        datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                            name,
                            pruning_metrics,
                        } if name.as_ref() == "row_groups_pruned_statistics" => {
                            rg_pruned += pruning_metrics.pruned();
                        }
                        _ => {}
                    }
                }
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk metrics");
        assert!(
            bytes_scanned > 0,
            "V2 selective scan must report bytes_scanned"
        );
        assert!(
            page_rows_pruned > 0 || rg_pruned > 0,
            "V2 selective scan must report non-zero pruning metrics (page_rows_pruned={page_rows_pruned}, rg_pruned={rg_pruned})"
        );
    }

    /// Scenario 5.1: 1-lane execution (`scan_concurrency = Some(1)`) and
    /// mid-scan stream cancellation over a multi-batch Variant + Bloom Vortex
    /// file complete cleanly without deadlocking or leaking lanes.
    ///
    /// # Panics
    ///
    /// Panics if 1-lane execution deadlocks, does not produce multiple batches,
    /// or fails to settle after mid-scan cancellation.
    #[tokio::test]
    async fn vortex_v2_one_lane_and_mid_scan_cancellation_complete_cleanly() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::physical_plan::ExecutionPlan;

        const TOTAL_ROWS: usize = 20_000;
        let ids: Vec<i64> = (0..i64::try_from(TOTAL_ROWS).expect("rows fit i64")).collect();
        let names: Vec<String> = (0..TOTAL_ROWS).map(|i| format!("row-{i:06}")).collect();
        let regions: Vec<String> = (0..TOTAL_ROWS)
            .map(|i| format!(r#"{{"region":"r{}"}}"#, i % 16))
            .collect();
        let variants = variant_of(
            &regions.iter().map(|s| Some(s.as_str())).collect::<Vec<_>>(),
            None,
        );
        let mut v_meta = variant_field("v", true).metadata().clone();
        v_meta.insert(PARQUET_FIELD_ID.to_owned(), "3".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
            Field::new("name", DataType::Utf8, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "2".to_owned(),
            )])),
            Field::new("v", variants.data_type().clone(), true).with_metadata(v_meta),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(names)),
                variants,
            ],
        )
        .expect("multi-batch Variant fixture");
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = file.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/one_lane_cancel.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file.into())
            .await
            .expect("put vortex file");

        let make_one_lane_exec = || -> Arc<dyn ExecutionPlan> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                *FIXTURE_TENANT,
                &schema,
                true,
                Some(1),
            )
            .with_batch_size(8_192);
            let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .build();
            DataSourceExec::from_data_source(config)
        };

        let ctx = datafusion::prelude::SessionContext::new();
        let plan = make_one_lane_exec();
        let mut stream = plan
            .execute(0, ctx.task_ctx())
            .expect("execute 1-lane partition 0");
        // Pull first batch from a >2-batch fixture and drop stream mid-scan.
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
            .await
            .expect("1-lane V2 Variant scan must not deadlock")
            .expect("at least one batch")
            .expect("first batch ok");
        assert!(
            first.num_rows() > 0 && first.num_rows() < TOTAL_ROWS,
            "fixture must span multiple batches for true mid-scan cancellation (got {} of {TOTAL_ROWS})",
            first.num_rows()
        );
        drop(stream);
        tokio::task::yield_now().await;

        // Follow-up 1-lane full scan must complete cleanly without stuck lanes.
        let followup = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            datafusion::physical_plan::collect(make_one_lane_exec(), ctx.task_ctx()),
        )
        .await
        .expect("follow-up 1-lane scan must not deadlock")
        .expect("follow-up 1-lane scan succeeds");
        let total: usize = followup.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total, TOTAL_ROWS);
    }

    /// `OpenedVortexFileCache` charges actual retained footer,
    /// seal metadata, and schema bytes, refuses caching when the ledger cannot
    /// cover an entry, holds its charge independently after ordinary
    /// `FileMetadataCache` eviction, and releases only when the final `Arc`
    /// owner drops.
    ///
    /// # Panics
    ///
    /// Panics if accounting undercharges, eviction drops the reservation early,
    /// final-owner drop leaks bytes, or over-budget entries are cached.
    #[tokio::test]
    async fn opened_vortex_file_cache_charges_retained_memory_refuses_and_releases_on_final_owner()
    {
        // Build a wide (24-column) multi-zone file so footer + schema materially
        // exceed the old flat `4096 + 32 * segment_count` estimate.
        const ROWS: usize = 16_384;
        const COLS: usize = 24;
        let fields: Vec<Field> = (0..COLS)
            .map(|c| {
                let mut f =
                    Field::new(format!("wide_metric_column_{c:02}"), DataType::Int64, false);
                f.set_metadata(HashMap::from([(
                    PARQUET_FIELD_ID.to_owned(),
                    (c + 1).to_string(),
                )]));
                f
            })
            .collect();
        let schema = Arc::new(Schema::new(fields));
        let arrays: Vec<arrow::array::ArrayRef> = (0..COLS)
            .map(|c| {
                let col_factor = i64::try_from(c + 1).expect("col fits i64");
                let row_end = i64::try_from(ROWS).expect("rows fit i64");
                Arc::new(Int64Array::from(
                    (0..row_end).map(|r| r * col_factor).collect::<Vec<_>>(),
                )) as arrow::array::ArrayRef
            })
            .collect();
        let batch = RecordBatch::try_new(schema, arrays).expect("wide batch");
        let bytes = Bytes::from(write_sealed(
            &batch,
            &["wide_metric_column_00"],
            *FIXTURE_TENANT,
        ));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let managed_bytes = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy = crate::storage::BifrostStoragePolicy::resolve(
            crate::storage::BifrostStorageConfig::default(),
            managed_bytes,
            true,
        )
        .expect("storage policy");
        let storage = Arc::new(
            BifrostStorage::new(
                &wyrd_storage::BackendConfig::Local {
                    root: dir.path().to_path_buf(),
                },
                policy,
            )
            .expect("storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("oracle caches"),
        );
        let path = Path::from("tenant/wide_accounting.vortex");
        storage
            .objects()
            .put(&path, bytes.clone().into())
            .await
            .expect("put wide file");

        let meta_cache = storage.metadata_cache().expect("metadata cache");
        let data_cache = storage.data_cache();
        let resources = storage.metadata_resources();
        let idle = used();

        let entry = open_cached_vortex_file(
            storage.objects(),
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("open wide file");
        // Exercise ephemeral sizing_reader and drop it; entry must not retain
        // unbounded decoded zone maps across queries.
        let reader = entry.sizing_reader().expect("ephemeral sizing reader");
        drop(reader);

        let expected_charge = estimate_opened_file_bytes(
            &CachedVortexMetadata::new(entry.file()),
            entry.storage_schema(),
            entry.sizing_summary(),
            entry.dict_slice_coords(),
        );
        assert_eq!(entry.charged_bytes(), expected_charge);
        assert!(
            entry.charged_bytes() > 4_096 + entry.file().footer().segment_map().len() * 32,
            "wide file charge ({}) must exceed flat heuristic",
            entry.charged_bytes()
        );

        // Evict ordinary FileMetadataCache and RangeCache entries;
        // OpenedVortexFileCache must retain its own ledger charge for the wide file.
        meta_cache.clear();
        if let Some(dc) = data_cache {
            dc.clear_for_test();
        }
        assert_eq!(
            used(),
            idle + expected_charge,
            "OpenedVortexFileCache must hold its own ledger charge after FooterCache eviction"
        );

        // Obtain an execution-facing CachedFileMetadataEntry through
        // OpenedFileMetadataCache before evicting the cache and dropping `entry`.
        let exec_cache = OpenedFileMetadataCache {
            inner: Arc::clone(meta_cache),
            tenant: *FIXTURE_TENANT,
        };
        let exec_meta = exec_cache
            .get(&path)
            .expect("execution metadata cache must hit OpenedVortexFileCache");
        assert!(
            exec_meta
                .file_metadata
                .as_any()
                .downcast_ref::<CachedVortexMetadata>()
                .is_some(),
            "ChargedOpenedFileMetadata must expose CachedVortexMetadata via as_any()"
        );

        // Evict from OpenedVortexFileCache and drop `entry` while execution
        // still retains `exec_meta`: the ledger charge must remain held.
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        drop(entry);
        assert_eq!(
            used(),
            idle + expected_charge,
            "reservation must stay alive while execution retains CachedFileMetadataEntry"
        );
        drop(exec_meta);
        assert_eq!(
            used(),
            idle,
            "dropping final execution metadata owner must release the full reservation"
        );

        // Refusal under budget: leave fewer bytes than `expected_charge` and
        // verify open_cached_vortex_file still succeeds without caching.
        let path2 = Path::from("tenant/wide_refused.vortex");
        storage
            .objects()
            .put(&path2, bytes.into())
            .await
            .expect("put second wide file");
        let cap = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle).saturating_sub(expected_charge / 2))
            .expect("fill ledger below required charge");
        let before_refusal = used();
        let uncached = open_cached_vortex_file(
            storage.objects(),
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path2.to_string(),
            size,
        )
        .await
        .expect("over-budget open must still succeed uncached");
        assert!(
            opened_vortex_file_cache()
                .get(meta_cache, &path2, *FIXTURE_TENANT, size)
                .is_none(),
            "over-budget entry must not be admitted to OpenedVortexFileCache"
        );
        drop(uncached);
        meta_cache.clear();
        if let Some(dc) = data_cache {
            dc.clear_for_test();
        }
        assert_eq!(used(), before_refusal);
        drop(fill);
        assert_eq!(used(), idle);
    }

    /// Physical execution (`VortexSource` / `VortexOpener`) reuses
    /// the validated `OpenedVortexFileCache` across two separate scans even
    /// after ordinary `FileMetadataCache` eviction, while preserving per-query
    /// `bytes_scanned`, `cache_writes = false`, and tenant isolation.
    ///
    /// # Panics
    ///
    /// Panics if the second physical scan re-reads the footer, fails to record
    /// an execution cache hit, reports zero `bytes_scanned`, admits segments
    /// when `cache_writes = false`, or leaks entries across tenants.
    #[tokio::test]
    async fn vortex_execution_reuses_opened_file_cache_across_two_physical_scans() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::physical_plan::ExecutionPlan;

        let batch = large_batch(2_000);
        let bytes = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/exec_reuse.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let run_scan = |tenant: DataTenantId, cache_writes: bool| -> Arc<dyn ExecutionPlan> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                tenant,
                &batch.schema(),
                cache_writes,
                Some(1),
            );
            let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .build();
            DataSourceExec::from_data_source(config)
        };

        let ctx = datafusion::prelude::SessionContext::new();
        // Scan 1 (cold): populates OpenedVortexFileCache and RangeCache.
        let plan1 = run_scan(*FIXTURE_TENANT, true);
        let batches1 = datafusion::physical_plan::collect(Arc::clone(&plan1), ctx.task_ctx())
            .await
            .expect("scan 1");
        assert_eq!(
            batches1.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );

        // Evict ordinary FooterCache so Scan 2 can only avoid store footer IO
        // by hitting OpenedVortexFileCache directly in execution!
        warehouse
            .storage()
            .metadata_cache()
            .expect("metadata cache")
            .clear();
        let heads_before = log.head_count();
        let ranges_before = log.ranges(size).len();
        let hits_before = EXEC_OPENED_FILE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);

        // Scan 2 (warm, fresh VortexSource, cache_writes=false): must hit
        // OpenedVortexFileCache in execution with zero store IO and report its
        // own per-query bytes_scanned.
        let plan2 = run_scan(*FIXTURE_TENANT, false);
        let batches2 = datafusion::physical_plan::collect(Arc::clone(&plan2), ctx.task_ctx())
            .await
            .expect("scan 2");
        assert_eq!(
            batches2.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );
        let hits_after = EXEC_OPENED_FILE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            hits_after > hits_before,
            "Scan 2 must hit OpenedVortexFileCache in execution (before={hits_before}, after={hits_after})"
        );
        assert_eq!(
            log.head_count(),
            heads_before,
            "Scan 2 must issue zero store.head() calls"
        );
        assert_eq!(
            log.ranges(size).len(),
            ranges_before,
            "Scan 2 must issue zero footer or segment reads after FooterCache clear: {:?}",
            log.ranges(size)
        );
        let bytes_scanned = plan2
            .metrics()
            .and_then(|m| m.sum_by_name("bytes_scanned"))
            .map_or(0, |v| v.as_usize());
        assert!(
            bytes_scanned > 0,
            "Scan 2 must still report per-query bytes_scanned"
        );

        // Clear RangeCache and run with cache_writes=false: segments must NOT
        // be admitted back into RangeCache while OpenedVortexFileCache still
        // serves the footer.
        let data_cache = warehouse.storage().data_cache().expect("data cache");
        data_cache.clear_for_test();
        let plan3 = run_scan(*FIXTURE_TENANT, false);
        let batches3 = datafusion::physical_plan::collect(plan3, ctx.task_ctx())
            .await
            .expect("scan 3 with cache_writes=false");
        assert_eq!(
            batches3.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );
        assert!(
            data_cache.peek_segment(&path, 0).is_none(),
            "cache_writes=false must not admit newly read segments"
        );

        // Tenant isolation: another tenant scanning the same cached path must
        // NOT hit FIXTURE_TENANT's OpenedVortexFileCache entry and must fail
        // with QueryTenantInvariant.
        let wrong_tenant = DataTenantId::new_v7();
        let plan_wrong = run_scan(wrong_tenant, true);
        let err = datafusion::physical_plan::collect(plan_wrong, ctx.task_ctx())
            .await
            .expect_err("wrong tenant scan must fail");
        assert!(
            is_tenant_invariant_error(&err),
            "expected QueryTenantInvariant, got: {err}"
        );
    }

    /// A real cold segment read through the production
    /// `StaleMarkingReads` + `SegmentCacheSourceAdapter` + `CachedSegments`
    /// stack achieves true zero-copy pointer identity and shares one ledger
    /// reservation across eviction until the final owner drops.
    ///
    /// # Panics
    ///
    /// Panics if the cold segment read copies, double-charges, releases its
    /// charge on eviction while the scan holds the buffer, or leaks on drop.
    #[tokio::test]
    async fn production_cold_segment_read_is_zero_copy_and_shares_charge_lifetime() {
        use object_store::memory::InMemory;
        use vortex::layout::segments::SegmentCacheSourceAdapter;

        /// Minimal `SegmentSource` performing a single aligned read via `reads`.
        struct SingleReadSegmentSource {
            /// Underlying reader queried from offset `0` on every segment request.
            reads: Arc<dyn VortexReadAt>,
            /// Byte length requested by each aligned segment read.
            length: usize,
        }
        impl SegmentSource for SingleReadSegmentSource {
            fn request(&self, _id: SegmentId) -> SegmentFuture {
                self.reads.read_at(0, self.length, Alignment::new(64))
            }
        }

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = Arc::new(RangeCache::new(1 << 20, oracle.metadata()));
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("tenant/cold_zero_copy.vortex");
        let payload = vec![0x5A_u8; 4_096];
        store
            .put(&path, Bytes::from(payload.clone()).into())
            .await
            .expect("put segment object");

        let session = bifrost_session(laned_vortex_runtime());
        let reads: Arc<dyn VortexReadAt> = Arc::new(StaleMarkingReads {
            inner: Arc::new(ObjectStoreReadAt::new_with_allocator(
                Arc::clone(&store),
                path.clone(),
                session.handle(),
                session.allocator(),
            )),
            ranges: Some(Arc::clone(&cache)),
            cache_writes: true,
            path_hash: *blake3::hash(path.as_ref().as_bytes()).as_bytes(),
        });

        let adapter = SegmentCacheSourceAdapter::new(
            Arc::new(CachedSegments {
                cache: Some(Arc::clone(&cache)),
                immutable_file_cache: None,
                tenant: None,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                path: Arc::from(path.as_ref()),
                cache_writes: true,
            }),
            Arc::new(SingleReadSegmentSource {
                reads,
                length: payload.len(),
            }),
        );

        let returned = adapter
            .request(SegmentId::from(0))
            .await
            .expect("cold segment read succeeds");
        let host_buf = returned
            .as_host_opt()
            .expect("segment read returns host buffer");
        assert_eq!(host_buf.as_slice(), payload.as_slice());

        let (cached_bytes, alignment) = cache
            .peek_segment(&path, 0)
            .expect("cold read admitted segment to RangeCache");
        assert_eq!(
            cached_bytes.as_ptr(),
            host_buf.as_ptr(),
            "production cold segment read must be zero-copy (exact pointer identity)"
        );
        assert_eq!(alignment, 64);

        let charged_after_read = used();
        assert!(
            charged_after_read >= idle + payload.len(),
            "ledger must charge at least the segment payload ({charged_after_read} vs {})",
            idle + payload.len()
        );
        assert!(
            charged_after_read <= idle + payload.len() * 2,
            "segment must be charged once, never double-charged ({charged_after_read} vs {})",
            idle + payload.len()
        );

        // Evict from RangeCache while the scan still holds `returned`.
        drop(cached_bytes);
        cache.clear_for_test();
        assert_eq!(
            used(),
            charged_after_read,
            "eviction must keep the shared reservation alive while the scan holds the buffer"
        );
        drop(returned);
        assert_eq!(
            used(),
            idle,
            "dropping the final scan handle must release the shared reservation"
        );
    }

    /// `oracle_vortex_session()` returns cheap clones of one process-wide
    /// session with `PartitionSession` pre-warmed, runs concurrent scans
    /// cleanly without shared mutable query state, and preserves tenant
    /// isolation across concurrent callers.
    ///
    /// # Panics
    ///
    /// Panics if `PartitionSession` is not pre-warmed, if clones do not share
    /// the same `PartitionSession` instance, or if concurrent scans fail or
    /// leak across tenants.
    #[tokio::test]
    async fn oracle_vortex_session_reuses_prewarmed_session_across_concurrent_scans() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use vortex::scan::plan::partition::PartitionSession;
        use vortex::session::SessionExt as _;

        let first = oracle_vortex_session();
        let second = oracle_vortex_session();
        let first_rules = first
            .get_opt::<PartitionSession>()
            .expect("PartitionSession must be pre-warmed on oracle_vortex_session");
        let second_rules = second
            .get_opt::<PartitionSession>()
            .expect("second clone must observe the same pre-warmed PartitionSession");
        assert!(
            std::ptr::eq(&raw const *first_rules, &raw const *second_rules),
            "oracle_vortex_session must share one PartitionSession instance across calls"
        );

        let batch = large_batch(1_000);
        let bytes = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/shared_session_concurrent.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let other_tenant = DataTenantId::new_v7();
        assert_ne!(other_tenant, *FIXTURE_TENANT);

        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..10 {
            let warehouse = Arc::clone(&warehouse);
            let schema = batch.schema();
            let path = path.to_string();
            let tenant = if i < 8 { *FIXTURE_TENANT } else { other_tenant };
            let expect_ok = i < 8;
            tasks.spawn(async move {
                let source = vortex_source_with_options(
                    &HotObjects::Warehouse(warehouse),
                    tenant,
                    &schema,
                    true,
                    Some(1),
                );
                let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                    .with_file_group(FileGroup::new(vec![PartitionedFile::new(path, size)]))
                    .build();
                let plan = DataSourceExec::from_data_source(config);
                let ctx = datafusion::prelude::SessionContext::new();
                let result = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await;
                (expect_ok, result)
            });
        }

        while let Some(joined) = tasks.join_next().await {
            let (expect_ok, result) = joined.expect("scan task did not panic");
            if expect_ok {
                let batches = result.expect("owning tenant concurrent scan succeeds");
                assert_eq!(
                    batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
                    1_000
                );
            } else {
                let err = result.expect_err("foreign tenant concurrent scan must fail");
                assert!(
                    is_tenant_invariant_error(&err),
                    "foreign tenant scan must fail as tenant invariant, got: {err}"
                );
            }
        }
    }

    /// S3 proof: post-wrapper Layer-1 cache unwraps once across repeated scans,
    /// pins its `MetadataReservation` across LRU eviction while a borrower
    /// holds the `ByteBuffer`, isolates tenants with identical object labels,
    /// and executes uncached cleanly on namespace refusal.
    #[tokio::test]
    async fn s3_post_wrapper_layer1_cache_pins_charge_across_eviction_and_isolates_tenants() {
        let oracle = crate::resources::OracleResources::for_test();
        let metadata = oracle.metadata();
        let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, Some(metadata.clone())));
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let object = ObjectIdentity::from_path("warehouse/same-label.vortex", None);

        // Insert a Layer-1 segment for tenant A and borrow it via `pin_charged_unwrapped_segment`.
        let payload = ByteBuffer::from(vec![0x5Au8; 64 * 1024]);
        let key_a = UnwrappedSegmentKey {
            tenant_id: tenant_a,
            object,
            segment_id: 7,
        };
        let outcome = file_cache
            .get_or_insert_unwrapped_segment(key_a, payload.len(), || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: payload.clone(),
                })
            })
            .expect("admit segment");
        let CacheOutcome::Cached(entry) = outcome else {
            panic!("expected cached admission");
        };
        let borrowed = pin_charged_unwrapped_segment(entry, tenant_a, object, 7);
        let borrowed_clone = borrowed.clone();
        assert_eq!(borrowed.len(), 64 * 1024);

        // Tenant B with the exact same object path/segment_id must NOT see tenant A's entry.
        assert!(
            file_cache
                .get_unwrapped_segment(&UnwrappedSegmentKey {
                    tenant_id: tenant_b,
                    object,
                    segment_id: 7,
                })
                .is_none(),
            "tenant B must be isolated from tenant A's unwrapped segment"
        );

        // Evict all entries from the cache; `borrowed` + `borrowed_clone` must
        // keep the reservation alive until the final borrower drops.
        let oracle_mem = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let reserved_before_evict = oracle_mem();
        assert!(reserved_before_evict >= 64 * 1024);
        file_cache.clear();
        assert!(
            oracle_mem() >= 64 * 1024,
            "eviction with live borrower must keep its MetadataReservation alive (got {})",
            oracle_mem()
        );
        drop(borrowed);
        assert!(
            oracle_mem() >= 64 * 1024,
            "dropping first clone must keep reservation alive for second clone"
        );
        drop(borrowed_clone);
        assert_eq!(
            oracle_mem(),
            0,
            "dropping final borrower must release reservation to 0"
        );

        // Zero-ceiling namespace refusal executes uncached without error or leak.
        let zero_cache = Arc::new(ImmutableFileCache::new(0, Some(metadata)));
        let refused = zero_cache
            .get_or_insert_unwrapped_segment(key_a, payload.len(), || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: payload.clone(),
                })
            })
            .expect("zero-ceiling refusal must not error");
        assert!(matches!(refused, CacheOutcome::Uncached(_)));
        assert_eq!(oracle_mem(), 0);
    }

    /// S4 proof: cancelling a follower waiting at `get_or_insert_prepared_index_async`
    /// exits promptly with `CacheAdmissionError::Cancelled` without starting
    /// uncached work, while the held leader still delivers the cached result to
    /// an active sibling follower.
    #[tokio::test]
    async fn s4_cancelled_follower_exits_while_leader_serves_sibling_follower() {
        use tokio::sync::Notify;

        let oracle = crate::resources::OracleResources::for_test();
        let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, Some(oracle.metadata())));
        let key = PreparedIndexKey {
            tenant_id: DataTenantId::new_v7(),
            object: ObjectIdentity::from_path("warehouse/s4-cancel.vortex", None),
        };
        let leader_entered = Arc::new(Notify::new());
        let leader_release = Arc::new(Notify::new());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let leader = {
            let cache = Arc::clone(&file_cache);
            let entered = Arc::clone(&leader_entered);
            let release = Arc::clone(&leader_release);
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, None, || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 100,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };
        leader_entered.notified().await;

        // Spawn a follower that gets cancelled while the leader is still held.
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let cancelled_follower = {
            let cache = Arc::clone(&file_cache);
            let token = cancel_token.clone();
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, Some(&token), || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 999,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };

        // Spawn an active sibling follower that must receive the leader's result.
        let active_follower = {
            let cache = Arc::clone(&file_cache);
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, None, || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 999,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };

        tokio::task::yield_now().await;
        cancel_token.cancel();
        let cancelled_res =
            tokio::time::timeout(std::time::Duration::from_secs(2), cancelled_follower)
                .await
                .expect("cancelled follower must exit promptly while leader is held")
                .expect("task joined");
        assert!(
            matches!(cancelled_res, Err(CacheAdmissionError::Cancelled)),
            "expected Cancelled, got {cancelled_res:?}"
        );

        // Release the leader; both leader and active follower must observe row_count == 100
        // and only 1 build must have executed.
        leader_release.notify_one();
        let leader_res = leader.await.expect("leader joins").expect("leader ok");
        let active_res = active_follower
            .await
            .expect("follower joins")
            .expect("follower ok");
        assert_eq!(leader_res.value().row_count, 100);
        assert_eq!(active_res.value().row_count, 100);
        assert_eq!(
            builds.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "single-flight must run build exactly once"
        );
    }

    /// S5 proof: `build_prepared_file_index_from_file` reads real per-granule
    /// zoned auxiliary statistics (including partial final granule, exact i128
    /// sums > i64::MAX, null/NaN counts, dict code bounds, and stable Iceberg
    /// `PARQUET:field_id` mapping).
    #[tokio::test]
    async fn s5_prepared_file_index_populates_real_granules_nan_sum_i128_and_dict_code_ranges() {
        use arrow::array::{Float64Array, TimestampMicrosecondArray};
        use arrow::datatypes::TimeUnit;
        use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
        use std::collections::HashMap;
        use vortex::VortexSessionDefault as _;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::StructArray;
        use vortex::array::dtype::FieldNames;
        use vortex::array::validity::Validity;
        use vortex::file::{OpenOptionsSessionExt as _, WriteOptionsSessionExt as _};

        use crate::tables::fields::PARQUET_FIELD_ID;
        use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

        /// Writes `batches` into a sealed two-layer Zstd-wrapped Vortex file
        /// configured with explicit dictionary slice row and byte bounds.
        ///
        /// # Panics
        ///
        /// Panics if `batches` is empty, `dict_max_rows` overflows `u32`, or
        /// Arrow-to-Vortex encoding or sealing fails.
        async fn write_sealed_two_layer_sliced(
            batches: &[RecordBatch],
            dict_max_rows: usize,
            dict_max_bytes: usize,
            object_identity: &str,
            tenant: DataTenantId,
        ) -> Bytes {
            use vortex::arrow::ArrowSessionExt as _;
            use vortex::compressor::BtrBlocksCompressorBuilder;
            use vortex::file::WriteStrategyBuilder;
            use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
            use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

            let schema = batches[0].schema();
            let storage = storage_schema(&schema);
            let session =
                crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
            let strategy = WriteStrategyBuilder::from_session(&session)
                .with_row_block_size(8_192)
                .with_data_block_target_bytes(None)
                .with_segment_row_multiple(8_192)
                .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
                .with_dict_options(DictLayoutOptions {
                    constraints: DictLayoutConstraints {
                        max_bytes: dict_max_bytes,
                        max_len: u32::try_from(dict_max_rows).expect("fits u32"),
                    },
                    probe_len: 8_192,
                    strings_only: true,
                    max_ndv_ratio: Some(0.65),
                    max_rows: Some(dict_max_rows),
                    sort_values: true,
                })
                .with_btrblocks_builder(
                    BtrBlocksCompressorBuilder::from_session(&session)
                        .with_compact()
                        .exclude_zstd(),
                )
                .build();
            let mut dtype_opt = None;
            let mut vortex_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let cols = b
                    .columns()
                    .iter()
                    .zip(storage.fields())
                    .map(|(col, field)| {
                        if col.data_type() == field.data_type() {
                            Ok(Arc::clone(col))
                        } else {
                            arrow::compute::cast(col, field.data_type())
                        }
                    })
                    .collect::<Result<Vec<arrow::array::ArrayRef>, _>>()
                    .expect("cast batch");
                let casted = RecordBatch::try_new(Arc::clone(&storage), cols).expect("casted");
                let arr = session
                    .arrow()
                    .from_arrow_record_batch(casted, &storage)
                    .expect("arrow to vortex");
                if dtype_opt.is_none() {
                    dtype_opt = Some(arr.dtype().clone());
                }
                vortex_batches.push(arr);
            }
            let mut sink = Vec::new();
            let mut writer = session
                .write_options()
                .include_nested_statistics()
                .with_strategy(strategy)
                .writer(&mut sink, dtype_opt.expect("dtype"));
            for arr in vortex_batches {
                writer.push(arr).await.expect("push batch");
            }
            let seal =
                crate::vortex::VortexSeal::new(&schema, object_identity.to_owned(), tenant, None);
            let _ = writer
                .finish_with_metadata(seal.segments().expect("seal segments"))
                .await
                .expect("finish sealed");
            Bytes::from(sink)
        }

        let n = 10_000_usize; // 8,192 full granule + 1,808 partial final granule
        let field_with_id = |name: &str, dt: DataType, nullable: bool, id: i32| {
            Field::new(name, dt, nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
                101,
            ),
            field_with_id("big_id", DataType::Int64, false, 202),
            field_with_id("metric", DataType::Float64, true, 303),
            field_with_id("category", DataType::Utf8, false, 404),
            field_with_id("long_note", DataType::Utf8, true, 505),
            field_with_id("exact_64", DataType::Utf8, true, 606),
            field_with_id("all_null_note", DataType::Utf8, true, 707),
            field_with_id("all_null_int", DataType::Int64, true, 808),
        ]));
        let n_i64 = i64::try_from(n).expect("n fits i64");
        let ts: Vec<i64> = (0..n_i64).map(|i| 1_700_000_000_000_000 + i).collect();
        // Each row is ~2e15 so 8,192 rows sum to ~1.6e19 > i64::MAX (~9.2e18).
        let big_ids: Vec<i64> = (0..n_i64).map(|i| 2_000_000_000_000_000 + i).collect();
        let metrics: Vec<Option<f64>> = (0..n)
            .map(|i| {
                if i % 10 == 0 {
                    None
                } else if i % 10 == 1 {
                    Some(f64::NAN)
                } else {
                    Some(i as f64 * 0.5)
                }
            })
            .collect();
        let categories: Vec<String> = (0..n).map(|i| format!("cat-{:02}", i % 16)).collect();
        // >64-byte strings so `BoundedMinV2` / `BoundedMaxV2` truncate bounds while recording known nulls.
        let long_pad = "x".repeat(72);
        let long_notes: Vec<Option<String>> = (0..n)
            .map(|i| {
                if i % 25 == 0 {
                    None
                } else {
                    Some(format!("note-{:04}-{long_pad}-tail-{:02}", i % 32, i % 7))
                }
            })
            .collect();
        let expected_long_nulls = u32::try_from(long_notes.iter().filter(|v| v.is_none()).count())
            .expect("nulls fit u32");
        // Exact 64-byte control strings: must stay exact (not truncated) with known nulls.
        let exact_pad = "e".repeat(55);
        let exact_64_vals: Vec<Option<String>> = (0..n)
            .map(|i| {
                if i % 20 == 0 {
                    None
                } else {
                    let s = format!("ex-{:06}{exact_pad}", i % 16);
                    debug_assert_eq!(s.len(), 64);
                    Some(s)
                }
            })
            .collect();
        let expected_exact_nulls =
            u32::try_from(exact_64_vals.iter().filter(|v| v.is_none()).count())
                .expect("nulls fit u32");
        let all_null_notes: Vec<Option<String>> = vec![None; n];
        let all_null_ints: Vec<Option<i64>> = vec![None; n];

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(big_ids.clone())),
                Arc::new(Float64Array::from(metrics)),
                Arc::new(StringArray::from(categories)),
                Arc::new(StringArray::from(long_notes)),
                Arc::new(StringArray::from(exact_64_vals)),
                Arc::new(StringArray::from(all_null_notes)),
                Arc::new(Int64Array::from(all_null_ints)),
            ],
        )
        .expect("build s5 batch");

        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            schema.as_ref(),
            "test-s5-prepared-index",
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open s5 writer");
        writer.write(&batch).expect("write s5 batch");
        let (_, _, raw_bytes) = writer
            .finish(*FIXTURE_TENANT, None)
            .expect("finish s5 file");

        let session = oracle_vortex_session();
        let file = session
            .open_options()
            .include_metadata()
            .open_buffer(ByteBuffer::from(raw_bytes))
            .expect("open s5 vortex file");

        let index =
            build_prepared_file_index_from_file(&file, Some(schema.as_ref()), &session).await;
        assert_eq!(index.row_count, n as u64);
        assert_eq!(index.granule_rows, 8_192);
        assert_eq!(index.columns.len(), 8);
        assert_eq!(
            index.columns.iter().map(|c| c.col_id).collect::<Vec<_>>(),
            vec![101, 202, 303, 404, 505, 606, 707, 808],
            "PreparedFileIndex must map stable Iceberg field IDs"
        );

        // big_id (field 202): 2 granules (0..8192 and 8192..10000), exact i128 sum > i64::MAX.
        let big_col = &index.columns[1];
        assert_eq!(big_col.granules.len(), 2);
        assert_eq!(big_col.granules[0].row_range, (0, 8_192));
        assert_eq!(big_col.granules[1].row_range, (8_192, 10_000));
        let expected_g0_sum: i128 = big_ids[..8_192].iter().map(|&v| i128::from(v)).sum();
        let expected_g1_sum: i128 = big_ids[8_192..].iter().map(|&v| i128::from(v)).sum();
        assert!(expected_g0_sum > i128::from(i64::MAX));
        assert_eq!(big_col.granules[0].sum_i128, Some(expected_g0_sum));
        assert!(!big_col.granules[0].sum_overflow);
        assert_eq!(big_col.granules[1].sum_i128, Some(expected_g1_sum));
        assert!(!big_col.granules[1].sum_overflow);

        // metric (field 303): real per-granule null_count and nan_count.
        let metric_col = &index.columns[2];
        assert_eq!(metric_col.granules.len(), 2);
        let g0_nulls = metric_col.granules[0].null_count.expect("g0 null_count");
        let g0_nans = metric_col.granules[0].nan_count.expect("g0 nan_count");
        let g0_nn = metric_col.granules[0].non_null.expect("g0 non_null");
        assert!(g0_nulls > 0);
        assert!(g0_nans > 0);
        assert_eq!(g0_nn + g0_nulls, 8_192);
        let g1_nn = metric_col.granules[1].non_null.expect("g1 non_null");
        let g1_nulls = metric_col.granules[1].null_count.expect("g1 null_count");
        assert_eq!(g1_nn + g1_nulls, 1_808);

        // category (field 404): sorted front-coded DictLayout -> real dict_code_range per granule.
        let cat_col = &index.columns[3];
        assert_eq!(cat_col.granules.len(), 2);
        assert_eq!(cat_col.granules[0].dict_code_range, Some((0, 15)));
        assert_eq!(cat_col.granules[1].dict_code_range, Some((0, 15)));

        // R4 FIND-R12-07 truncated vs exact-at-limit UTF-8 bounds:
        // long_note (field 505) has >64-byte strings truncated by BoundedMinV2/BoundedMaxV2:
        // bounds remain usable (Some) and null_count is known, but exact MUST be false.
        let long_col = &index.columns[4];
        assert!(
            long_col.file_stats.min.is_some() && long_col.file_stats.max.is_some(),
            "writer-truncated UTF-8 bounds must remain usable"
        );
        assert_eq!(
            long_col.file_stats.null_count,
            Some(expected_long_nulls),
            "writer-truncated UTF-8 column must retain known null_count"
        );
        assert!(
            !long_col.file_stats.exact,
            "writer-truncated BoundedMinV2/BoundedMaxV2 bounds must set exact = false"
        );
        // exact_64 (field 606) has exact 64-byte strings (not truncated): must remain exact = true.
        let exact_col = &index.columns[5];
        assert!(
            exact_col.file_stats.min.is_some() && exact_col.file_stats.max.is_some(),
            "exact 64-byte UTF-8 control must expose usable bounds"
        );
        assert_eq!(
            exact_col.file_stats.null_count,
            Some(expected_exact_nulls),
            "exact 64-byte UTF-8 control must retain known null_count"
        );
        assert!(
            exact_col.file_stats.exact,
            "non-truncated 64-byte UTF-8 control must remain exact = true"
        );
        // All-null UTF-8 column (field 707): null partial struct must not panic.
        let all_null_note_col = &index.columns[6];
        assert!(all_null_note_col.file_stats.min.is_none());
        assert!(all_null_note_col.file_stats.max.is_none());
        assert_eq!(
            all_null_note_col.file_stats.null_count,
            Some(u32::try_from(n).expect("n fits u32")),
            "all-null UTF-8 column must retain exact null_count"
        );
        // All-null Int64 column (field 808): null partial/zone sum struct must not panic.
        let all_null_int_col = &index.columns[7];
        assert!(all_null_int_col.file_stats.min.is_none());
        assert!(all_null_int_col.file_stats.max.is_none());
        assert_eq!(
            all_null_int_col.file_stats.null_count,
            Some(u32::try_from(n).expect("n fits u32")),
            "all-null Int64 column must retain exact null_count"
        );
        assert!(all_null_int_col.file_stats.sum_i128.is_none());
        assert!(!all_null_int_col.file_stats.sum_overflow);

        // R3 FIND-R12-07 Case 2: real flat-then-dictionary file with partial final
        // granule and projected/reordered fields read through the real opener path.
        let mixed_schema = Arc::new(Schema::new(vec![
            field_with_id(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
                11,
            ),
            field_with_id("label", DataType::Utf8, false, 22),
            field_with_id("seq_id", DataType::Int64, false, 33),
        ]));
        let flat_len = 8_192_usize;
        let dict_len = 4_096_usize; // partial second granule
        let flat_i64 = i64::try_from(flat_len).expect("flat_len fits i64");
        let dict_i64 = i64::try_from(dict_len).expect("dict_len fits i64");
        let batch_flat = RecordBatch::try_new(
            Arc::clone(&mixed_schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..flat_i64)
                            .map(|i| 1_700_000_000_000_000 + i)
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(StringArray::from(
                    (0..flat_len)
                        .map(|i| format!("unique-flat-row-{i:06}"))
                        .collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from((0..flat_i64).collect::<Vec<_>>())),
            ],
        )
        .expect("build flat batch");
        let batch_dict = RecordBatch::try_new(
            Arc::clone(&mixed_schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..dict_i64)
                            .map(|i| 1_700_000_010_000_000 + i)
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(StringArray::from(
                    (0..dict_len)
                        .map(|i| format!("dict-{:02}", i % 8))
                        .collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(
                    (flat_i64..(flat_i64 + dict_i64)).collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("build dict batch");

        let mixed_bytes = write_sealed_two_layer_sliced(
            &[batch_flat, batch_dict],
            8_192,
            64 << 20,
            "test-r3-flat-then-dict",
            *FIXTURE_TENANT,
        )
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let mixed_path = Path::from("tenant/r3_flat_then_dict.vortex");
        warehouse
            .storage()
            .objects()
            .put(&mixed_path, mixed_bytes.clone().into())
            .await
            .expect("put mixed vortex");

        // R4 FIND-R12-07 Case 2: Prime the real Oracle planning/footer path FIRST
        // (`open_cached_vortex_file`, as called by `OracleTableProvider::cache_footers`)
        // with zoned statistics segments still uncached in RangeCache, then open via
        // the normal governed reader.
        let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
        let primed_entry = open_cached_vortex_file(
            warehouse.storage().objects(),
            meta_cache,
            warehouse.storage().data_cache(),
            warehouse.storage().metadata_resources(),
            *FIXTURE_TENANT,
            mixed_path.to_string(),
            mixed_bytes.len() as u64,
        )
        .await
        .expect("footer-first planner prime");
        assert!(
            primed_entry.prepared_index().is_none(),
            "footer-first sizing entry starts without a prepared index"
        );
        // Ensure zoned statistics segments are uncached in RangeCache while keeping
        // the sizing-only opened-file entry live in OpenedVortexFileCache.
        warehouse
            .storage()
            .data_cache()
            .expect("data cache")
            .clear_for_test();

        // Drive real opener with reordered/projected fields [seq_id(33), label(22)].
        let proj_schema = Arc::new(Schema::new(vec![
            mixed_schema.field(2).clone(),
            mixed_schema.field(1).clone(),
        ]));
        let opts = crate::resources::OracleSessionShape::for_test().config_options();
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            *FIXTURE_TENANT,
            &mixed_schema,
            true,
            None,
        );
        let base_scan = super::super::exec::hot_file_scan(
            source,
            vec![super::super::exec::HotFileSource {
                location: mixed_path.to_string(),
                size_bytes: mixed_bytes.len(),
                row_count: Some((flat_len + dict_len) as u64),
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            &mixed_schema,
            None,
            &Arc::new(opts.clone()),
            None,
        )
        .expect("hot scan");
        let projected_exec: Arc<dyn datafusion::physical_plan::ExecutionPlan> = Arc::new(
            datafusion::physical_plan::projection::ProjectionExec::try_new(
                vec![
                    datafusion::physical_expr::projection::ProjectionExpr::new(
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            "seq_id", 2,
                        )),
                        "seq_id",
                    ),
                    datafusion::physical_expr::projection::ProjectionExpr::new(
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            "label", 1,
                        )),
                        "label",
                    ),
                ],
                base_scan,
            )
            .expect("projection"),
        );
        let projected_scan =
            datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                .optimize(projected_exec, &opts)
                .expect("projection pushdown");
        let ctx = datafusion::prelude::SessionContext::new();
        let out_batches = datafusion::physical_plan::collect(projected_scan, ctx.task_ctx())
            .await
            .expect("execute projected opener scan");
        assert_eq!(out_batches[0].schema(), proj_schema);
        let total_rows: usize = out_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total_rows, flat_len + dict_len);

        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");
        let mixed_key = PreparedIndexKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(mixed_path.as_ref(), None),
        };
        let mixed_entry = file_cache
            .get_prepared_index(&mixed_key)
            .expect("real opener scan must populate PreparedFileIndex in ImmutableFileCache");
        let opened_entry = opened_vortex_file_cache()
            .get(
                meta_cache,
                &mixed_path,
                *FIXTURE_TENANT,
                mixed_bytes.len() as u64,
            )
            .expect("real opener scan must populate OpenedVortexFileCache");
        let opener_prepared = opened_entry
            .prepared_index()
            .expect("footer-primed CachedOpenedVortexFile must publish and expose PreparedFileIndex after governed scan");
        assert!(
            Arc::ptr_eq(&mixed_entry, opener_prepared),
            "opener PreparedFileIndex must point to the exact admitted cache entry"
        );
        // Second real consumer must observe the exact same published PreparedFileIndex.
        let second_consumer = opened_vortex_file_cache()
            .get(
                meta_cache,
                &mixed_path,
                *FIXTURE_TENANT,
                mixed_bytes.len() as u64,
            )
            .expect("second consumer lookup");
        let second_prepared = second_consumer
            .prepared_index()
            .expect("second consumer must see published PreparedFileIndex");
        assert!(
            Arc::ptr_eq(opener_prepared, second_prepared),
            "second real consumer must share the exact published PreparedFileIndex"
        );
        let exec_meta = OpenedFileMetadataCache {
            inner: Arc::clone(meta_cache),
            tenant: *FIXTURE_TENANT,
        }
        .get(&mixed_path)
        .expect("execution metadata cache adapter must surface CachedOpenedVortexFile");
        assert_eq!(
            exec_meta
                .file_metadata
                .extra_info()
                .get("wyrd.prepared_index.columns")
                .map(String::as_str),
            Some("3"),
            "execution ChargedOpenedFileMetadata must expose PreparedFileIndex column count"
        );
        let mixed_idx = opener_prepared.value();
        assert_eq!(
            mixed_idx
                .columns
                .iter()
                .map(|c| c.col_id)
                .collect::<Vec<_>>(),
            vec![11, 22, 33],
            "PreparedFileIndex must keep stable Iceberg field IDs across projection/reorder"
        );
        let label_col = mixed_idx
            .columns
            .iter()
            .find(|c| c.col_id == 22)
            .expect("label column");
        assert_eq!(label_col.granules.len(), 2);
        assert_eq!(label_col.granules[0].row_range, (0, 8_192));
        assert_eq!(label_col.granules[1].row_range, (8_192, 12_288));
        assert_eq!(
            label_col.granules[0].dict_code_range, None,
            "flat slice granule 0..8192 must NOT receive later dictionary slice code bounds"
        );
        assert_eq!(
            label_col.granules[1].dict_code_range,
            Some((0, 7)),
            "dictionary slice partial granule 8192..12288 must keep real code bounds (0, 7)"
        );

        // R3 FIND-R12-07 Case 3: legacy file without zone statistics preserves
        // unavailable / inexact markers rather than fabricating exact zeros.
        let vx_session = vortex::session::VortexSession::default();
        let legacy_arr = StructArray::try_new(
            FieldNames::from(["val"]),
            vec![vortex::array::arrays::PrimitiveArray::from_iter([10_i64, 20, 30]).into_array()],
            3,
            Validity::NonNullable,
        )
        .expect("legacy struct")
        .into_array();
        let mut legacy_bytes = Vec::new();
        vx_session
            .write_options()
            .with_strategy(Arc::new(
                vortex::layout::layouts::flat::writer::FlatLayoutStrategy::default(),
            ))
            .write(&mut legacy_bytes, legacy_arr.to_array_stream())
            .await
            .expect("write raw legacy vortex");
        let legacy_file = vx_session
            .open_options()
            .open_buffer(ByteBuffer::from(legacy_bytes))
            .expect("open raw legacy vortex");
        let legacy_index =
            build_prepared_file_index_from_file(&legacy_file, None, &vx_session).await;
        assert_eq!(legacy_index.columns.len(), 1);
        assert_eq!(
            legacy_index.columns[0].granules.len(),
            1,
            "legacy file without Zoned stats must still represent unknown granule metadata"
        );
        assert!(
            !legacy_index.columns[0].granules[0].exact,
            "absent legacy stats must mark granule exact = false"
        );
        assert_eq!(legacy_index.columns[0].granules[0].non_null, None);
        assert_eq!(legacy_index.columns[0].granules[0].null_count, None);
        assert_eq!(legacy_index.columns[0].granules[0].nan_count, None);

        // R4 FIND-R12-07 Case 4: real byte-cap rollover inside a parent granule with
        // differing adjacent code extrema. Granule 0 (0..8192) rolls over mid-granule
        // across two distinct dictionaries; granule 1 (8192..16384) is covered by one
        // complete matching dictionary slice.
        let rollover_schema = Arc::new(Schema::new(vec![
            field_with_id(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
                71,
            ),
            field_with_id("bucket", DataType::Utf8, false, 72),
        ]));
        let g0_first_half: Vec<String> = (0..4_096)
            .map(|i| format!("rollover-slice0-{:02}-{}", i % 16, "a".repeat(60)))
            .collect();
        let g0_second_half: Vec<String> = (0..4_096)
            .map(|i| format!("rollover-slice1-{:02}-{}", i % 16, "b".repeat(60)))
            .collect();
        let g1_rows: Vec<String> = (0..8_192)
            .map(|i| format!("aligned-g1-{:02}-{}", i % 6, "c".repeat(80)))
            .collect();
        let make_rollover_batch = |start_ts: i64, vals: Vec<String>| {
            let len = i64::try_from(vals.len()).expect("fits i64");
            RecordBatch::try_new(
                Arc::clone(&rollover_schema),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            (0..len).map(|i| start_ts + i).collect::<Vec<_>>(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(StringArray::from(vals)),
                ],
            )
            .expect("rollover batch")
        };
        let rollover_bytes = write_sealed_two_layer_sliced(
            &[
                make_rollover_batch(1_700_000_000_000_000, g0_first_half),
                make_rollover_batch(1_700_000_000_004_096, g0_second_half),
                make_rollover_batch(1_700_000_000_008_192, g1_rows),
            ],
            8_192,
            1_536,
            "test-r4-byte-cap-rollover",
            *FIXTURE_TENANT,
        )
        .await;
        let rollover_file = session
            .open_options()
            .include_metadata()
            .open_buffer(ByteBuffer::from(rollover_bytes))
            .expect("open rollover file");
        // Verify the writer actually produced >=2 Dict slices inside parent granule 0.
        let dict_slice_count = rollover_file
            .footer()
            .layout()
            .children()
            .expect("root children")[1]
            .depth_first_traversal()
            .flatten()
            .filter(|l| l.is::<vortex::layout::layouts::dict::Dict>())
            .count();
        assert!(
            dict_slice_count >= 3,
            "byte-cap rollover fixture must produce >=3 Dict slices (2 inside granule 0 + 1 for granule 1), got {dict_slice_count}"
        );
        let rollover_index = build_prepared_file_index_from_file(
            &rollover_file,
            Some(rollover_schema.as_ref()),
            &session,
        )
        .await;
        let bucket_col = rollover_index
            .columns
            .iter()
            .find(|c| c.col_id == 72)
            .expect("bucket column");
        assert_eq!(bucket_col.granules.len(), 2);
        assert_eq!(bucket_col.granules[0].row_range, (0, 8_192));
        assert_eq!(bucket_col.granules[1].row_range, (8_192, 16_384));
        assert_eq!(
            bucket_col.granules[0].dict_code_range, None,
            "parent granule spanning a mid-granule byte-cap dictionary rollover must leave dict_code_range unavailable (None)"
        );
        assert_eq!(
            bucket_col.granules[1].dict_code_range,
            Some((0, 5)),
            "parent granule covered by one complete matching dictionary slice must retain exact code range (0, 5)"
        );
    }

    /// Test-only `MemoryPool` delegating to a [`FairSpillPool`] while
    /// recording peak and live reserved bytes so refusal execution-charging
    /// checks observe real allocations without brittle sleep heuristics.
    struct RecordingMemoryPool {
        /// Underlying bounded DataFusion memory pool enforcing `limit`.
        inner: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        /// High-water mark of reserved bytes observed across all consumers.
        peak_bytes: std::sync::atomic::AtomicUsize,
    }

    impl std::fmt::Debug for RecordingMemoryPool {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RecordingMemoryPool")
                .field("reserved", &self.inner.reserved())
                .field(
                    "peak_bytes",
                    &self.peak_bytes.load(std::sync::atomic::Ordering::Relaxed),
                )
                .finish_non_exhaustive()
        }
    }

    impl RecordingMemoryPool {
        /// Constructs a bounded recording pool with maximum `limit` bytes.
        fn new(limit: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(datafusion::execution::memory_pool::FairSpillPool::new(
                    limit,
                )),
                peak_bytes: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        /// Updates `peak_bytes` from the current reserved byte count.
        fn update_peak(&self) {
            let current = self.inner.reserved();
            let _ = self
                .peak_bytes
                .fetch_max(current, std::sync::atomic::Ordering::SeqCst);
        }

        /// Returns the highest concurrent reserved byte count observed so far.
        fn peak(&self) -> usize {
            self.peak_bytes.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl fmt::Display for RecordingMemoryPool {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "RecordingMemoryPool")
        }
    }

    impl datafusion::execution::memory_pool::MemoryPool for RecordingMemoryPool {
        fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.register(consumer);
        }

        fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.unregister(consumer);
        }

        fn grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) {
            self.inner.grow(reservation, additional);
            self.update_peak();
        }

        fn shrink(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            shrink: usize,
        ) {
            self.inner.shrink(reservation, shrink);
        }

        fn try_grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            let res = self.inner.try_grow(reservation, additional);
            if res.is_ok() {
                self.update_peak();
            }
            res
        }

        fn reserved(&self) -> usize {
            self.inner.reserved()
        }

        fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
            self.inner.memory_limit()
        }

        fn name(&self) -> &'static str {
            "RecordingMemoryPool"
        }
    }

    /// R3 proof for FIND-R12-02: cold range-backed and footer-seeded Zstd
    /// segment reads across V2, V1, and follower bindings carry canonical
    /// segment identity, decode once into Layer-1 `ImmutableFileCache`, retain
    /// reservations across eviction while a view is borrowed, isolate tenants,
    /// track concurrent distinct-key `resident + in_flight`, and charge query
    /// `MemoryPool` on namespace refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r3_real_segment_cache_charges_cold_and_borrowed_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let oracle = crate::resources::OracleResources::for_test();
        let managed_bytes = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy = crate::storage::BifrostStoragePolicy::resolve(
            crate::storage::BifrostStorageConfig::default(),
            managed_bytes,
            true,
        )
        .expect("storage policy");
        let storage = BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: dir.path().to_path_buf(),
            },
            policy,
        )
        .expect("storage")
        .with_oracle_caches(&oracle.metadata())
        .expect("oracle caches")
        .with_objects_for_test(|inner| {
            Arc::new(LoggedStore {
                inner,
                log: Arc::clone(&log),
            })
        });
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", dir.path().display()),
        ));
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");

        let write_two_layer_sealed = |batch: &RecordBatch, name: &str| {
            let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                batch.schema_ref(),
                name,
                crate::vortex::VortexWriterOptions {
                    two_layer_compact: true,
                    ..crate::vortex::VortexWriterOptions::default()
                },
            )
            .expect("open two-layer writer");
            writer.write(batch).expect("write two-layer batch");
            Bytes::from(
                writer
                    .finish(*FIXTURE_TENANT, None)
                    .expect("finish two-layer")
                    .2,
            )
        };

        // 1. Range-backed Zstd-wrapped file (> 64 KiB payload).
        let big_batch = large_batch(20_000);
        let big_bytes = write_two_layer_sealed(&big_batch, "test-r3-cold-range");
        let big_path = Path::from("tenant/r3_cold_range.vortex");
        warehouse
            .storage()
            .objects()
            .put(&big_path, big_bytes.clone().into())
            .await
            .expect("put big vortex");

        // 2. Footer-seeded Zstd-wrapped file (< 64 KiB total).
        let small_batch = large_batch(300);
        let small_bytes = write_two_layer_sealed(&small_batch, "test-r3-cold-footer");
        assert!(small_bytes.len() < usize::try_from(FOOTER_WINDOW).expect("window fits usize"));
        let small_path = Path::from("tenant/r3_cold_footer.vortex");
        warehouse
            .storage()
            .objects()
            .put(&small_path, small_bytes.clone().into())
            .await
            .expect("put small vortex");

        let run_real_scan = |path: &Path,
                             size: usize,
                             schema: &SchemaRef,
                             scan_v2: bool,
                             follower: bool,
                             cache_writes: bool,
                             tenant: DataTenantId,
                             pool: Arc<RecordingMemoryPool>| {
            let warehouse = Arc::clone(&warehouse);
            let schema = Arc::clone(schema);
            let path = path.to_string();
            async move {
                let source: Arc<dyn FileSource> = if follower {
                    let mut base = VortexSource::new(
                        TableSchema::from(Arc::clone(&schema)),
                        oracle_vortex_session(),
                    );
                    let mut opts = vortex_datafusion::VortexTableOptions::default();
                    opts.scan_v2 = scan_v2;
                    base = base.with_options(opts).with_projection_pushdown(true);
                    bind_warehouse_source_with_options(&base, &warehouse, tenant, cache_writes)
                } else if scan_v2 {
                    vortex_source_with_options(
                        &HotObjects::Warehouse(Arc::clone(&warehouse)),
                        tenant,
                        &schema,
                        cache_writes,
                        None,
                    )
                } else {
                    let mut opts = vortex_datafusion::VortexTableOptions::default();
                    opts.scan_v2 = false;
                    let src = VortexSource::new(
                        TableSchema::from(Arc::clone(&schema)),
                        oracle_vortex_session(),
                    )
                    .with_options(opts)
                    .with_projection_pushdown(true);
                    tenant_reads(
                        src,
                        &HotObjects::Warehouse(Arc::clone(&warehouse)),
                        tenant,
                        cache_writes,
                    )
                };
                let plan = super::super::exec::hot_file_scan(
                    source,
                    vec![super::super::exec::HotFileSource {
                        location: path,
                        size_bytes: size,
                        row_count: None,
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    &HotObjects::Warehouse(warehouse),
                    &schema,
                    None,
                    &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
                    None,
                )
                .expect("plan scan");
                let grant = super::super::bindings::OracleExecutionGrant::for_test(
                    crate::oracle::QueryClass::Analytical,
                );
                bind_plan_attempt_context(
                    plan.as_ref(),
                    Some(grant.cancellation.clone()),
                    Some(Arc::clone(&pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let task_ctx = super::super::bindings::bind_test_session(
                    datafusion::prelude::SessionConfig::new(),
                    pool,
                    grant,
                );
                datafusion::physical_plan::collect(plan, task_ctx).await
            }
        };

        // Cold V2 read on range-backed file must admit Layer-1 unwrapped segments.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
        let pool1 = RecordingMemoryPool::new(64 * 1024 * 1024);
        let rows1: usize = run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            true,
            false,
            true,
            *FIXTURE_TENANT,
            Arc::clone(&pool1),
        )
        .await
        .expect("cold V2 range scan")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(rows1, 20_000);
        let stats_after_cold_v2 = file_cache.stats()[0];
        assert!(
            stats_after_cold_v2.misses > 0,
            "cold range-backed V2 scan must admit eligible segments into Layer-1 cache: {stats_after_cold_v2:?}"
        );
        let (resident_after_v2, _) = file_cache.unwrapped_segments_accounted_bytes();
        assert!(
            resident_after_v2 > 0,
            "cold V2 scan must retain unwrapped segment bytes in ImmutableFileCache"
        );

        // Repeat V2 scan with RangeCache cleared & cache_writes=false must hit Layer-1 without re-decoding.
        warehouse
            .storage()
            .data_cache()
            .expect("data cache")
            .clear_for_test();
        let rows_hit: usize = run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            true,
            false,
            false,
            *FIXTURE_TENANT,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await
        .expect("warm Layer-1 V2 scan")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(rows_hit, 20_000);
        let stats_after_hit = file_cache.stats()[0];
        assert!(
            stats_after_hit.hits > stats_after_cold_v2.hits,
            "repeated read after RangeCache eviction must hit Layer-1 unwrapped_segments: {stats_after_hit:?}"
        );
        assert_eq!(
            stats_after_hit.misses, stats_after_cold_v2.misses,
            "eligible fragments must decode once across repeated reads"
        );

        // Cold footer-seeded read on small file (< 64 KiB) must also admit Layer-1 segments.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
        let misses_before_small = file_cache.stats()[0].misses;
        let rows_small: usize = run_real_scan(
            &small_path,
            small_bytes.len(),
            &small_batch.schema(),
            true,
            false,
            true,
            *FIXTURE_TENANT,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await
        .expect("cold footer-seeded V2 scan")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(rows_small, 300);
        assert!(
            file_cache.stats()[0].misses > misses_before_small,
            "footer-seeded segment read must carry identity and admit to Layer-1 cache"
        );

        // Cold V1 (scan_v2 = false) and Follower binding (bind_warehouse_source) paths.
        for (label, scan_v2, follower) in [("V1", false, false), ("follower", true, true)] {
            warehouse.storage().clear_data_cache_for_test();
            opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
            let before = file_cache.stats()[0].misses;
            let rows: usize = run_real_scan(
                &big_path,
                big_bytes.len(),
                &big_batch.schema(),
                scan_v2,
                follower,
                true,
                *FIXTURE_TENANT,
                RecordingMemoryPool::new(64 * 1024 * 1024),
            )
            .await
            .expect(label)
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
            assert_eq!(rows, 20_000, "{label} row count");
            assert!(
                file_cache.stats()[0].misses > before,
                "{label} cold path must admit unwrapped segments into Layer-1 cache"
            );
        }

        // Two-tenant isolation control: another tenant cannot read FIXTURE_TENANT's key.
        let wrong_tenant = DataTenantId::new_v7();
        assert!(
            file_cache
                .get_unwrapped_segment(&UnwrappedSegmentKey {
                    tenant_id: wrong_tenant,
                    object: ObjectIdentity::from_path(big_path.as_ref(), None),
                    segment_id: 0,
                })
                .is_none()
        );
        let wrong_res = run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            true,
            false,
            true,
            wrong_tenant,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await
        .expect_err("wrong tenant scan must fail");
        assert!(is_tenant_invariant_error(&wrong_res));

        // Eviction while a borrowed view is held retains the charge in OracleResources; dropping frees it.
        let key_obj = ObjectIdentity::from_path(big_path.as_ref(), None);
        let admitted_seg = open(big_bytes.to_vec())
            .footer()
            .layout()
            .depth_first_traversal()
            .filter_map(Result::ok)
            .flat_map(|l| l.segment_ids())
            .find_map(|seg_id| {
                file_cache
                    .get_unwrapped_segment(&UnwrappedSegmentKey {
                        tenant_id: *FIXTURE_TENANT,
                        object: key_obj,
                        segment_id: *seg_id,
                    })
                    .map(|entry| (*seg_id, entry))
            })
            .expect("cold scan must admit at least one unwrapped segment");
        let borrowed_charge = admitted_seg.1.retained_bytes();
        let borrowed_handle =
            pin_charged_unwrapped_segment(admitted_seg.1, *FIXTURE_TENANT, key_obj, admitted_seg.0);
        let mem_before_evict = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;
        assert!(mem_before_evict >= borrowed_charge);
        file_cache.clear();
        assert_eq!(file_cache.unwrapped_segments_accounted_bytes().0, 0);
        assert!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
                >= borrowed_charge,
            "eviction must retain shared reservation while borrowed handle lives"
        );
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
        opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
        let mem_while_borrowed = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;
        assert!(
            mem_while_borrowed >= borrowed_charge,
            "borrowed reservation ({borrowed_charge}) must remain charged while borrowed handle lives (live={mem_while_borrowed})"
        );
        drop(borrowed_handle);
        let mem_after_drop = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;
        assert_eq!(
            mem_while_borrowed.saturating_sub(mem_after_drop),
            borrowed_charge,
            "dropping final borrowed handle must release exact retained segment reservation"
        );

        // Concurrent distinct-key admission: resident (small_path) + in_flight (big_path)
        // both remain live and bounded simultaneously.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
        opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
        let small_warm_rows: usize = run_real_scan(
            &small_path,
            small_bytes.len(),
            &small_batch.schema(),
            true,
            false,
            true,
            *FIXTURE_TENANT,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await
        .expect("warm small scan")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(small_warm_rows, 300);

        let pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&pause)));
        let pause_task_handle = tokio::spawn({
            run_real_scan(
                &big_path,
                big_bytes.len(),
                &big_batch.schema(),
                true,
                false,
                true,
                *FIXTURE_TENANT,
                RecordingMemoryPool::new(64 * 1024 * 1024),
            )
        });
        pause.wait_leader_entered().await;
        let (resident_live, in_flight_live) = file_cache.unwrapped_segments_accounted_bytes();
        assert!(
            resident_live > 0 && in_flight_live > 0,
            "concurrent resident ({resident_live}) + in_flight ({in_flight_live}) bytes must both be accounted before decode allocation"
        );
        pause.release();
        file_cache.set_unwrapped_segment_pause(None);
        let pause_rows: usize = pause_task_handle
            .await
            .expect("join")
            .expect("scan after pause")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(pause_rows, 20_000);
        let (_, in_flight_done) = file_cache.unwrapped_segments_accounted_bytes();
        assert_eq!(in_flight_done, 0);

        // R4 FIND-R12-02: Unified resident + in-flight admission bound under tight cap.
        // Populate resident bytes, hold one admitted build live with resident
        // bytes, start a distinct oversized key, and verify resident + in-flight
        // stays strictly under cap with reconciled charge and full release.
        file_cache.clear();
        let tight_cap = 5_120_usize;
        let entry_bytes = 2_048_usize;
        file_cache.set_unwrapped_segments_cap_for_test(Some(tight_cap));
        for sid in 0..96_u32 {
            let k = UnwrappedSegmentKey {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path("tenant/r4_same_shard_res.vortex", None),
                segment_id: sid,
            };
            let _ = file_cache.get_or_insert_unwrapped_segment(k, entry_bytes, || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: ByteBuffer::copy_from(vec![0xAB_u8; entry_bytes]),
                })
            });
        }
        let (res_before_flight, _) = file_cache.unwrapped_segments_accounted_bytes();
        assert!(
            res_before_flight > 0,
            "tight-cap fixture must hold live resident bytes"
        );
        let shard_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&shard_pause)));
        let flight_key = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r4_same_shard_flight.vortex", None),
            segment_id: 1_000,
        };
        let flight_actual_len = 1_536_usize;
        let flight_handle = tokio::task::spawn_blocking({
            let fc = Arc::clone(file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(flight_key, entry_bytes, || {
                    Ok::<_, ()>(UnwrappedSegment {
                        bytes: ByteBuffer::copy_from(vec![0xCD_u8; flight_actual_len]),
                    })
                })
            }
        });
        shard_pause.wait_leader_entered().await;
        // Start a 2nd distinct oversized key while 1st build + resident bytes are live.
        let second_key = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r4_same_shard_second.vortex", None),
            segment_id: 2_000,
        };
        let second_outcome = file_cache
            .get_or_insert_unwrapped_segment(second_key, tight_cap + 1, || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: ByteBuffer::copy_from(vec![0xEF_u8; 64]),
                })
            })
            .expect("second key executes");
        assert!(
            matches!(second_outcome, CacheOutcome::Uncached(_)),
            "oversized second key must be refused while resident + in_flight stay under cap"
        );
        let (res_mid, inf_mid) = file_cache.unwrapped_segments_accounted_bytes();
        assert!(res_mid > 0 && inf_mid == entry_bytes);
        assert!(
            res_mid + inf_mid <= tight_cap,
            "resident ({res_mid}) + in_flight ({inf_mid}) must remain bounded under cap ({tight_cap})"
        );
        shard_pause.release();
        file_cache.set_unwrapped_segment_pause(None);
        let flight_outcome = flight_handle
            .await
            .expect("flight join")
            .expect("flight ok");
        let CacheOutcome::Cached(flight_entry) = flight_outcome else {
            panic!("first admitted build must commit to cache");
        };
        assert_eq!(
            flight_entry.retained_bytes(),
            flight_actual_len + std::mem::size_of::<UnwrappedSegment>(),
            "committed entry must reconcile charge from estimate to actual retained bytes"
        );
        drop(flight_entry);
        file_cache.clear();
        assert_eq!(
            file_cache.unwrapped_segments_accounted_bytes(),
            (0, 0),
            "clearing constrained shard must release all accounted bytes"
        );

        // R4 FIND-R12-02: Namespace refusal (ceiling = 0) with constrained execution pool
        // (< decoded length) MUST refuse BEFORE decode allocation (zero decode start,
        // zero retained allocation, expected refusal). Raising ONLY execution capacity
        // succeeds across V1, V2, and follower bindings with execution charge held
        // throughout live borrow and released on drop.
        file_cache.set_unwrapped_segments_cap_for_test(Some(0));
        let opened_big = open(big_bytes.to_vec());
        let (real_seg_id, real_uncompressed_len) = opened_big
            .footer()
            .layout()
            .depth_first_traversal()
            .flatten()
            .filter_map(|l| {
                let flat = l.as_opt::<vortex::layout::layouts::flat::Flat>()?;
                let uncomp = flat.zstd_uncompressed_len()?;
                Some((flat.segment_id(), uncomp))
            })
            .max_by_key(|&(_, uncomp)| uncomp)
            .expect("big_bytes must contain at least one Zstd-wrapped flat segment");
        let real_uncomp_usize = usize::try_from(real_uncompressed_len).expect("fits usize");
        assert!(
            real_uncomp_usize > 256,
            "expected Zstd-wrapped segment > 256 bytes, got {real_uncomp_usize}"
        );
        let real_seg_bytes = opened_big
            .segment_source()
            .request(real_seg_id)
            .await
            .expect("fetch real wrapped segment")
            .to_host_sync();
        let real_seg_identity = SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(big_path.as_ref(), None),
            segment_id: *real_seg_id,
        };
        let path_hash = *blake3::hash(big_path.as_ref().as_bytes()).as_bytes();

        // Corrupt 1 byte of the compressed payload: if decode starts before execution
        // admission, `zstd_unwrap_segment` returns a Zstd decompression error instead of
        // the typed memory-pool refusal.
        let mut corrupt_payload = real_seg_bytes.as_slice().to_vec();
        corrupt_payload[0] ^= 0xFF;
        let tagged_corrupt = SegmentExternalOwner::tag_buffer(
            ByteBuffer::from(corrupt_payload),
            real_seg_identity,
            path_hash,
        );
        let tight_exec_pool = RecordingMemoryPool::new(512);
        let refusal_attempt = VortexAttemptContext::new();
        refusal_attempt.bind(
            None,
            Some(Arc::clone(&tight_exec_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let unwrapper = ImmutableSegmentUnwrapCache {
            immutable_file_cache: Arc::clone(file_cache),
            attempt: Arc::clone(&refusal_attempt),
        };
        let sync_refusal_err = vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment(
            &unwrapper,
            BufferHandle::new_host(tagged_corrupt.clone()),
            real_uncompressed_len,
        )
        .expect_err("sync unwrap under namespace refusal + tight execution pool must refuse");
        assert!(
            sync_refusal_err
                .to_string()
                .contains("query memory pool exhausted"),
            "sync unwrap must refuse BEFORE starting Zstd decode (got: {sync_refusal_err})"
        );
        assert_eq!(
            file_cache.unwrapped_segments_accounted_bytes(),
            (0, 0),
            "refused sync unwrap must retain zero cache bytes"
        );
        assert_eq!(tight_exec_pool.reserved(), 0);

        let async_refusal_err =
            vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment_async(
                &unwrapper,
                BufferHandle::new_host(tagged_corrupt),
                real_uncompressed_len,
            )
            .await
            .expect_err("async unwrap under namespace refusal + tight execution pool must refuse");
        assert!(
            async_refusal_err
                .to_string()
                .contains("query memory pool exhausted"),
            "async unwrap must refuse BEFORE starting Zstd decode (got: {async_refusal_err})"
        );
        assert_eq!(
            file_cache.unwrapped_segments_accounted_bytes(),
            (0, 0),
            "refused async unwrap must retain zero cache bytes"
        );
        assert_eq!(tight_exec_pool.reserved(), 0);

        // Real cold footer (`small_path`) and range-backed (`big_path`) scans under
        // namespace refusal + constrained execution pool (< decoded length) must fail
        // with typed memory refusal and retain zero bytes.
        for (label, target_path, target_bytes, target_schema) in [
            ("cold-range", &big_path, &big_bytes, big_batch.schema()),
            (
                "cold-footer",
                &small_path,
                &small_bytes,
                small_batch.schema(),
            ),
        ] {
            warehouse.storage().clear_data_cache_for_test();
            opened_vortex_file_cache().invalidate_and_sync(target_path, *FIXTURE_TENANT);
            let constrained_pool = RecordingMemoryPool::new(16);
            let err = run_real_scan(
                target_path,
                target_bytes.len(),
                &target_schema,
                true,
                false,
                true,
                *FIXTURE_TENANT,
                Arc::clone(&constrained_pool),
            )
            .await
            .expect_err("constrained execution pool under namespace refusal must fail");
            assert!(
                err.to_string().contains("query memory pool exhausted")
                    || err.to_string().contains("memory")
                    || err.to_string().contains("Memory"),
                "{label}: expected memory refusal error, got: {err}"
            );
            assert_eq!(
                file_cache.unwrapped_segments_accounted_bytes(),
                (0, 0),
                "{label}: refused scan must retain zero cache bytes"
            );
            assert_eq!(
                constrained_pool.reserved(),
                0,
                "{label}: refused scan must release execution reservation"
            );
        }

        // Raise ONLY execution capacity (namespace cap still 0): live borrowed handle
        // retains the admitted execution charge until dropped, and V1, V2, and follower
        // bindings all return exact rows with execution charge observed.
        let ample_exec_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let ample_attempt = VortexAttemptContext::new();
        ample_attempt.bind(
            None,
            Some(Arc::clone(&ample_exec_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let ample_unwrapper = ImmutableSegmentUnwrapCache {
            immutable_file_cache: Arc::clone(file_cache),
            attempt: Arc::clone(&ample_attempt),
        };
        let tagged_real =
            SegmentExternalOwner::tag_buffer(real_seg_bytes, real_seg_identity, path_hash);
        let borrowed_sync = vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment(
            &ample_unwrapper,
            BufferHandle::new_host(tagged_real.clone()),
            real_uncompressed_len,
        )
        .expect("ample execution pool admits sync uncached unwrap");
        assert!(
            ample_exec_pool.reserved() >= usize::try_from(real_uncompressed_len).expect("usize"),
            "sync uncached borrow must hold execution charge throughout live borrow"
        );
        drop(borrowed_sync);
        assert_eq!(
            ample_exec_pool.reserved(),
            0,
            "dropping sync borrowed handle must release execution charge"
        );
        let borrowed_async =
            vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment_async(
                &ample_unwrapper,
                BufferHandle::new_host(tagged_real),
                real_uncompressed_len,
            )
            .await
            .expect("ample execution pool admits async uncached unwrap");
        assert!(
            ample_exec_pool.reserved() >= usize::try_from(real_uncompressed_len).expect("usize"),
            "async uncached borrow must hold execution charge throughout live borrow"
        );
        drop(borrowed_async);
        assert_eq!(
            ample_exec_pool.reserved(),
            0,
            "dropping async borrowed handle must release execution charge"
        );

        for (label, scan_v2, follower) in [
            ("V2-refusal-ok", true, false),
            ("V1-refusal-ok", false, false),
            ("follower-refusal-ok", true, true),
        ] {
            warehouse.storage().clear_data_cache_for_test();
            opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
            let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let rows_refused: usize = run_real_scan(
                &big_path,
                big_bytes.len(),
                &big_batch.schema(),
                scan_v2,
                follower,
                true,
                *FIXTURE_TENANT,
                Arc::clone(&refusal_pool),
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: namespace refusal with ample pool failed: {e}"))
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
            assert_eq!(rows_refused, 20_000, "{label}: exact rows");
            assert!(
                refusal_pool.peak() > 0,
                "{label}: namespace refusal must charge unwrapped segment bytes against query MemoryPool (peak={})",
                refusal_pool.peak()
            );
            assert_eq!(
                refusal_pool.reserved(),
                0,
                "{label}: execution reservation must return to zero after scan drops"
            );
        }
        file_cache.set_unwrapped_segments_cap_for_test(None);
    }

    /// Builds a two-slice front-coded dictionary Vortex test file whose string
    /// columns (`cat_a`, `cat_b`) carry `nullable` Arrow schema nullability
    /// with all-valid dictionary entries.
    async fn build_front_coded_test_file(nullable: bool) -> (Arc<Schema>, Bytes) {
        use crate::tables::fields::PARQUET_FIELD_ID;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
            Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id("cat_a", DataType::Utf8, nullable, 501),
            field_with_id("cat_b", DataType::Utf8, nullable, 502),
            field_with_id("val", DataType::Int64, false, 503),
        ]));
        let make_batch = |offset: usize, len: usize| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| {
                                format!(
                                    "alpha-cat-{:02}-long-prefix-for-front-code",
                                    (i + offset) % 16
                                )
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| {
                                format!(
                                    "beta-dept-{:02}-long-prefix-for-front-code",
                                    (i + offset) % 8
                                )
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(
                        (0..len)
                            .map(|i| i64::try_from(i + offset).expect("offset fits i64"))
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .expect("batch")
        };

        let storage = storage_schema(&schema);
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let strategy = WriteStrategyBuilder::from_session(&session)
            .with_row_block_size(8_192)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(8_192)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(8_192),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let batches = [make_batch(0, 8_192), make_batch(8_192, 8_192)];
        let mut dtype_opt = None;
        let mut v_batches = Vec::with_capacity(2);
        for b in batches {
            let arr = session
                .arrow()
                .from_arrow_record_batch(b, &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push batch");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-r3-front-coded".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish");
        (schema, Bytes::from(sink))
    }

    /// Executes `sql` against a single sealed Vortex file in `warehouse` for
    /// `tenant` using the production physical optimizer and fused Vortex
    /// scan/aggregate plan, returning the raw [`DataFusionResult`] so callers
    /// can assert both success and typed memory refusal.
    async fn run_front_coded_test_sql_result(
        warehouse: Arc<BifrostIcebergStorage>,
        tenant: DataTenantId,
        schema: Arc<Schema>,
        path_str: String,
        size: usize,
        sql: String,
        pool: Arc<RecordingMemoryPool>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        use datafusion::common::tree_node::{Transformed, TreeNode as _};
        use datafusion::physical_optimizer::PhysicalOptimizerRule as _;

        let df_ctx = datafusion::prelude::SessionContext::new();
        df_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(
                        Arc::clone(&schema),
                        vec![Vec::new()],
                    )
                    .expect("memtable"),
                ),
            )
            .expect("register");
        let opts = crate::resources::OracleSessionShape::for_test().config_options();
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &schema,
            true,
            None,
        );
        let base_scan = super::super::exec::hot_file_scan(
            source,
            vec![super::super::exec::HotFileSource {
                location: path_str,
                size_bytes: size,
                row_count: Some(16_384),
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            &HotObjects::Warehouse(warehouse),
            &schema,
            None,
            &Arc::new(opts.clone()),
            None,
        )
        .expect("base scan");
        let swapped = df_ctx
            .sql(&sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan")
            .transform_up(|node| {
                if !node.children().is_empty() {
                    return Ok(Transformed::no(node));
                }
                let cols = node
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| {
                        let idx = schema.index_of(f.name()).expect("col");
                        datafusion::physical_expr::projection::ProjectionExpr::new(
                            Arc::new(datafusion::physical_expr::expressions::Column::new(
                                f.name(),
                                idx,
                            )),
                            f.name(),
                        )
                    })
                    .collect::<Vec<_>>();
                Ok(Transformed::yes(Arc::new(
                    datafusion::physical_plan::projection::ProjectionExec::try_new(
                        cols,
                        Arc::clone(&base_scan),
                    )?,
                )))
            })
            .expect("swap")
            .data;
        let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
            .optimize(swapped, &opts)
            .expect("filter pushdown");
        let projected =
            datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                .optimize(filtered, &opts)
                .expect("projection pushdown");
        let fused = super::super::vortex_engine::planner::fuse_vortex_plans(projected);
        let grant = super::super::bindings::OracleExecutionGrant::for_test(
            crate::oracle::QueryClass::Analytical,
        );
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let task_ctx = super::super::bindings::bind_test_session(
            datafusion::prelude::SessionConfig::new(),
            pool,
            grant,
        );
        datafusion::physical_plan::collect(fused, task_ctx).await
    }

    /// Executes `sql` against a single sealed Vortex file in `warehouse` using
    /// the production physical optimizer and fused Vortex scan/aggregate plan.
    async fn run_front_coded_test_sql(
        warehouse: Arc<BifrostIcebergStorage>,
        schema: Arc<Schema>,
        path_str: String,
        size: usize,
        sql: String,
        pool: Arc<RecordingMemoryPool>,
    ) -> Vec<RecordBatch> {
        run_front_coded_test_sql_result(
            warehouse,
            *FIXTURE_TENANT,
            schema,
            path_str,
            size,
            sql,
            pool,
        )
        .await
        .expect("collect query")
    }

    /// Extracts sorted `(cat_a, count, sum_len)` rows from grouped front-coded
    /// test query batches.
    fn extract_front_coded_group_rows(batches: &[RecordBatch]) -> Vec<(String, i64, i64)> {
        let mut rows = Vec::new();
        for b in batches {
            let cats = b
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("cat_a utf8");
            let c1 = arrow::compute::cast(b.column(1), &DataType::Int64).expect("c1 i64");
            let c2 = arrow::compute::cast(b.column(2), &DataType::Int64).expect("c2 i64");
            let c1 = c1.as_any().downcast_ref::<Int64Array>().expect("c1");
            let c2 = c2.as_any().downcast_ref::<Int64Array>().expect("c2");
            for i in 0..b.num_rows() {
                rows.push((cats.value(i).to_owned(), c1.value(i), c2.value(i)));
            }
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Encodes `values` into Vortex's front-coded UTF-8 wire representation
    /// (32-entry restart blocks, 1-byte `< 127` prefix or `[127][decimal][0x1F]`
    /// extended prefix) for direct `FrontCodedDictCache` boundary tests.
    fn encode_front_coded_test_utf8(values: &[Option<&str>]) -> vortex::array::ArrayRef {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let mut encoded: Vec<Option<String>> = Vec::with_capacity(values.len());
        let mut prev: Option<&str> = None;
        for (idx, val) in values.iter().enumerate() {
            let Some(cur) = val else {
                encoded.push(None);
                prev = None;
                continue;
            };
            if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                encoded.push(Some((*cur).to_owned()));
            } else if let Some(p) = prev {
                let mut shared = p
                    .bytes()
                    .zip(cur.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                while shared > 0 && !cur.is_char_boundary(shared) {
                    shared -= 1;
                }
                let mut buf = Vec::new();
                if shared < 127 {
                    buf.push(u8::try_from(shared).expect("fits u8"));
                } else {
                    buf.push(127_u8);
                    buf.extend_from_slice(shared.to_string().as_bytes());
                    buf.push(0x1F_u8);
                }
                buf.extend_from_slice(&cur.as_bytes()[shared..]);
                encoded.push(Some(String::from_utf8(buf).expect("valid utf8")));
            } else {
                let mut buf = Vec::with_capacity(cur.len() + 1);
                buf.push(0_u8);
                buf.extend_from_slice(cur.as_bytes());
                encoded.push(Some(String::from_utf8(buf).expect("valid utf8")));
            }
            prev = Some(cur);
        }
        if values.iter().all(Option::is_some) {
            VarBinViewArray::from_iter_str(encoded.iter().map(|s| s.as_deref().expect("some")))
                .into_array()
        } else {
            VarBinViewArray::from_iter_nullable_str(encoded.iter().map(Option::as_deref))
                .into_array()
        }
    }

    /// R3 proof for FIND-R12-03: real current-edition front-coded dictionary
    /// files with two fields and two slices admit expanded offsets + payload
    /// bytes into `ImmutableFileCache::flat_dicts` before build and reuse that
    /// single `FlatDict` across code lookup, pushed predicate, and length
    /// consumers without rebuilding `VarBinViewArray::from_iter_str` copies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r3_real_front_coded_dictionary_reuses_flat_dict() {
        let (schema, file_bytes) = build_front_coded_test_file(false).await;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");
        let path = Path::from("tenant/r3_front_coded_2x2.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file_bytes.clone().into())
            .await
            .expect("put file");

        // Helper running real DataFusion queries (predicate pushdown + VortexAggregateExec lookup + ByteLength).
        let run_sql = |sql: String, pool: Arc<RecordingMemoryPool>| {
            run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path.to_string(),
                file_bytes.len(),
                sql,
                pool,
            )
        };

        // 1. Cold query exercising pushed predicate on `cat_b` AND code lookup + `octet_length(cat_a)`.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let q1_batches = run_sql(
            "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
             WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
                .to_owned(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        let q1_rows = extract_front_coded_group_rows(&q1_batches);
        assert_eq!(
            q1_rows,
            vec![
                (
                    "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
                (
                    "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
            ]
        );
        assert_eq!(
            warehouse
                .storage()
                .decoded_onpair_cache()
                .expect("onpair cache")
                .total_bytes(),
            0,
            "front-coded FlatDict scans must not populate duplicate legacy VarBinView cache"
        );
        let dict_stats_after_q1 = file_cache.stats()[2];
        assert!(
            dict_stats_after_q1.misses >= 4,
            "2 fields x 2 front-coded slices must admit 4 FlatDict entries (stats={dict_stats_after_q1:?})"
        );
        let (flat_resident_bytes, _) = file_cache.flat_dicts_accounted_bytes();
        assert!(
            flat_resident_bytes > 0,
            "FlatDict entries must retain expanded offsets + payload charge"
        );

        // 2. Second query with cleared RangeCache must hit `ImmutableFileCache::flat_dicts`
        //    without eager re-decode or extra misses.
        let hits_before_q2 = dict_stats_after_q1.hits;
        let misses_before_q2 = dict_stats_after_q1.misses;
        warehouse
            .storage()
            .data_cache()
            .expect("data cache")
            .clear_for_test();
        let q2_batches = run_sql(
            "SELECT cat_a, SUM(octet_length(cat_a)), SUM(octet_length(cat_b)) FROM t \
             WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
                .to_owned(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        assert_eq!(
            extract_front_coded_group_rows(&q2_batches),
            vec![
                (
                    "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                    39_936,
                    39_936
                ),
                (
                    "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                    39_936,
                    39_936
                ),
            ]
        );
        assert_eq!(
            warehouse
                .storage()
                .decoded_onpair_cache()
                .expect("onpair cache")
                .total_bytes(),
            0,
            "repeat front-coded FlatDict query must keep legacy DecodedOnPairCache empty"
        );
        let dict_stats_after_q2 = file_cache.stats()[2];
        assert!(
            dict_stats_after_q2.hits > hits_before_q2,
            "second query must hit retained FlatDicts in ImmutableFileCache: {dict_stats_after_q2:?}"
        );
        assert_eq!(
            dict_stats_after_q2.misses, misses_before_q2,
            "second query must not decode or rebuild a second FlatDict"
        );

        // 3. Expanded payload + offsets must be reserved (`in_flight_bytes > 0`) before build.
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let dict_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_flat_dict_pause(Some(Arc::clone(&dict_pause)));
        let leader = tokio::spawn(run_sql(
            "SELECT cat_a, COUNT(*) FROM t GROUP BY cat_a".to_owned(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        ));
        dict_pause.wait_leader_entered().await;
        let (_, dict_in_flight) = file_cache.flat_dicts_accounted_bytes();
        assert!(
            dict_in_flight > 0,
            "FlatDict expanded offsets + payload must be reserved in-flight before decoding"
        );
        dict_pause.release();
        file_cache.set_flat_dict_pause(None);
        let leader_rows: usize = leader
            .await
            .expect("join")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(leader_rows, 16);

        // 4. Two-tenant isolation with SAME object key and DIFFERENT dictionary contents.
        let other_tenant = DataTenantId::new_v7();
        assert!(
            file_cache
                .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                    tenant_id: other_tenant,
                    object: ObjectIdentity::from_path(path.as_ref(), None),
                    col_id: 501,
                    dict_slice_id: 0,
                })
                .is_none()
        );
        {
            use vortex::array::IntoArray as _;
            use vortex::array::arrays::VarBinViewArray;
            use vortex::layout::layouts::dict::FrontCodedDictCache as _;

            let make_tagged_fc_values =
                |tenant: DataTenantId, prefix: &str, seg_id: u32| -> vortex::array::ArrayRef {
                    let strs: Vec<String> = (0..16)
                        .map(|i| format!("{prefix}-{i:02}-long-prefix-for-front-code"))
                        .collect();
                    let refs: Vec<Option<&str>> = strs.iter().map(|s| Some(s.as_str())).collect();
                    let mut ctx = oracle_vortex_session().create_execution_ctx();
                    let fc = encode_front_coded_test_utf8(&refs);
                    let vbv = fc.execute::<VarBinViewArray>(&mut ctx).expect("vbv");
                    let views_buf = SegmentExternalOwner::tag_buffer(
                        vbv.views_handle().to_host_sync(),
                        SegmentIdentity {
                            tenant_id: tenant,
                            object: ObjectIdentity::from_path(path.as_ref(), None),
                            segment_id: seg_id,
                        },
                        *blake3::hash(path.as_ref().as_bytes()).as_bytes(),
                    );
                    VarBinViewArray::new_handle(
                        BufferHandle::new_host(views_buf),
                        Arc::from(vbv.data_buffers().to_vec()),
                        vbv.dtype().clone(),
                        vbv.validity().expect("validity").clone(),
                    )
                    .into_array()
                };
            let slice_map = Arc::new(RwLock::new(HashMap::from([(
                (ObjectIdentity::from_path(path.as_ref(), None), 901_u32),
                (501_u32, 0_u32),
            )])));
            let fc_cache = FrontCodedDictCache::new(
                Arc::clone(file_cache),
                VortexAttemptContext::new(),
                slice_map,
            );
            let tenant_b_vals = make_tagged_fc_values(other_tenant, "gamma-tenant-b", 901);
            let mut exec_ctx = oracle_vortex_session().create_execution_ctx();
            let decoded_b = fc_cache
                .decode_front_coded(tenant_b_vals, &mut exec_ctx)
                .expect("decode tenant B same object key");
            let entry_a = file_cache
                .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                    tenant_id: *FIXTURE_TENANT,
                    object: ObjectIdentity::from_path(path.as_ref(), None),
                    col_id: 501,
                    dict_slice_id: 0,
                })
                .expect("tenant A FlatDict still resident");
            let entry_b = file_cache
                .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                    tenant_id: other_tenant,
                    object: ObjectIdentity::from_path(path.as_ref(), None),
                    col_id: 501,
                    dict_slice_id: 0,
                })
                .expect("tenant B FlatDict admitted under same object key");
            assert!(
                !Arc::ptr_eq(&entry_a, &entry_b),
                "two tenants reading the same object key must retain distinct FlatDict entries"
            );
            let arrow_b = decoded_b
                .execute_arrow(
                    Some(&Field::new("cat_a", DataType::Utf8, false)),
                    &mut exec_ctx,
                )
                .expect("arrow b");
            let str_b = arrow_b
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8 b");
            assert_eq!(
                str_b.value(0),
                "gamma-tenant-b-00-long-prefix-for-front-code"
            );
            assert_eq!(
                entry_a.value().get_bytes(0),
                Some(b"alpha-cat-00-long-prefix-for-front-code".as_slice())
            );
        }

        // 5. R4 FIND-R12-03: Namespace refusal (`flat_dicts` ceiling = 0) with
        //    constrained execution pool (< expanded payload + offsets) MUST refuse
        //    BEFORE expansion starts (zero `flat_dict_builds`, zero retained bytes,
        //    no late charge masking) across both sync and async cache routes and SQL.
        file_cache.set_flat_dicts_cap_for_test(Some(0));
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let builds_before_sql_refusal = file_cache.dict_hot_path_stats().flat_dict_builds;
        let fallbacks_before_sql_refusal = file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
        let tight_sql_pool = RecordingMemoryPool::new(128);
        let refused_sql_err = run_front_coded_test_sql_result(
            Arc::clone(&warehouse),
            *FIXTURE_TENANT,
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            "SELECT cat_a, COUNT(*) FROM t WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a".to_owned(),
            Arc::clone(&tight_sql_pool),
        )
        .await
        .expect_err("SQL under flat_dicts refusal + constrained execution pool must fail");
        assert!(
            refused_sql_err
                .to_string()
                .contains("query memory pool exhausted")
                || refused_sql_err.to_string().contains("memory")
                || refused_sql_err.to_string().contains("Memory"),
            "expected typed memory refusal on front-coded SQL, got: {refused_sql_err}"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            builds_before_sql_refusal,
            "refused front-coded SQL must NOT start FlatDict expansion before execution admission"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
            fallbacks_before_sql_refusal,
            "refused front-coded SQL must NOT fall back to uncharged default decode"
        );
        assert_eq!(file_cache.flat_dicts_accounted_bytes(), (0, 0));

        // Direct sync & async FrontCodedDictCache refusal routes + nullable default fallback control.
        {
            use vortex::array::IntoArray as _;
            use vortex::array::arrays::VarBinViewArray;
            use vortex::layout::layouts::dict::FrontCodedDictCache as _;

            let session = oracle_vortex_session();
            let mut exec_ctx = session.create_execution_ctx();
            let raw_strs: Vec<String> = (0..32)
                .map(|i| format!("refusal-cat-{i:02}-long-prefix-for-front-code"))
                .collect();
            let raw_refs: Vec<Option<&str>> = raw_strs.iter().map(|s| Some(s.as_str())).collect();
            let fc_raw = encode_front_coded_test_utf8(&raw_refs);
            let vbv = fc_raw
                .execute::<VarBinViewArray>(&mut exec_ctx)
                .expect("vbv");
            let views_tagged = SegmentExternalOwner::tag_buffer(
                vbv.views_handle().to_host_sync(),
                SegmentIdentity {
                    tenant_id: *FIXTURE_TENANT,
                    object: ObjectIdentity::from_path("tenant/r4_direct_refusal.vortex", None),
                    segment_id: 77,
                },
                *blake3::hash(b"tenant/r4_direct_refusal.vortex").as_bytes(),
            );
            let tagged_fc = VarBinViewArray::new_handle(
                BufferHandle::new_host(views_tagged),
                Arc::from(vbv.data_buffers().to_vec()),
                vbv.dtype().clone(),
                vbv.validity().expect("validity").clone(),
            )
            .into_array();

            let tight_pool = RecordingMemoryPool::new(128);
            let tight_attempt = VortexAttemptContext::new();
            tight_attempt.bind(
                None,
                Some(Arc::clone(&tight_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let fc_cache = FrontCodedDictCache::new(
                Arc::clone(file_cache),
                Arc::clone(&tight_attempt),
                Arc::new(RwLock::new(HashMap::new())),
            );

            let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
            let sync_err = fc_cache
                .decode_front_coded(tagged_fc.clone(), &mut exec_ctx)
                .expect_err("sync decode_front_coded must refuse under constrained execution pool");
            assert!(
                sync_err.to_string().contains("query memory pool exhausted"),
                "expected sync memory refusal, got: {sync_err}"
            );
            assert_eq!(
                file_cache.dict_hot_path_stats().flat_dict_builds,
                builds_before,
                "sync decode_front_coded refusal must not start expansion"
            );
            assert_eq!(tight_pool.reserved(), 0);

            let async_err = fc_cache
                .decode_front_coded_async(tagged_fc.clone(), &session)
                .await
                .expect_err(
                    "async decode_front_coded_async must refuse under constrained execution pool",
                );
            assert!(
                async_err
                    .to_string()
                    .contains("query memory pool exhausted"),
                "expected async memory refusal, got: {async_err}"
            );
            assert_eq!(
                file_cache.dict_hot_path_stats().flat_dict_builds,
                builds_before,
                "async decode_front_coded_async refusal must not start expansion"
            );
            assert_eq!(tight_pool.reserved(), 0);

            // Nullable dictionary control (default fallback): constrained pool must refuse BEFORE decoding.
            let nullable_strs: Vec<Option<String>> = (0..32)
                .map(|i| {
                    if i == 0 {
                        None
                    } else {
                        Some(format!("nullable-cat-{i:02}-long-prefix-for-front-code"))
                    }
                })
                .collect();
            let nullable_refs: Vec<Option<&str>> =
                nullable_strs.iter().map(Option::as_deref).collect();
            let nullable_fc = encode_front_coded_test_utf8(&nullable_refs);
            let fallback_err = fc_cache
                .decode_front_coded(nullable_fc.clone(), &mut exec_ctx)
                .expect_err("nullable default fallback must refuse under constrained pool");
            assert!(
                fallback_err
                    .to_string()
                    .contains("query memory pool exhausted"),
                "expected memory refusal on nullable fallback, got: {fallback_err}"
            );
            assert_eq!(tight_pool.reserved(), 0);

            // Sufficient execution capacity (still cap = 0): succeeds, charges execution
            // pool throughout live borrow, and releases on drop.
            let ample_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let ample_attempt = VortexAttemptContext::new();
            ample_attempt.bind(
                None,
                Some(Arc::clone(&ample_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let ample_fc_cache = FrontCodedDictCache::new(
                Arc::clone(file_cache),
                Arc::clone(&ample_attempt),
                Arc::new(RwLock::new(HashMap::new())),
            );
            let borrowed_dict = ample_fc_cache
                .decode_front_coded_async(tagged_fc, &session)
                .await
                .expect("ample execution pool succeeds on namespace refusal");
            assert!(
                ample_pool.reserved() > 0,
                "uncached FlatDict borrow must hold execution pool charge while live"
            );
            drop(borrowed_dict);
            assert_eq!(
                ample_pool.reserved(),
                0,
                "dropping uncached FlatDict borrow must release execution pool charge"
            );
            let borrowed_nullable = ample_fc_cache
                .decode_front_coded(nullable_fc, &mut exec_ctx)
                .expect("ample pool decodes nullable fallback");
            assert!(
                ample_pool.reserved() > 0,
                "nullable fallback must hold execution charge while live"
            );
            drop(borrowed_nullable);
            assert_eq!(ample_pool.reserved(), 0);
        }

        // With sufficient execution capacity (cap = 0): exact code/value, LIKE, and length results.
        let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let refused_batches = run_sql(
            "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
             WHERE cat_b LIKE 'beta-dept-03%' GROUP BY cat_a"
                .to_owned(),
            Arc::clone(&refusal_pool),
        )
        .await;
        file_cache.set_flat_dicts_cap_for_test(None);
        assert_eq!(
            extract_front_coded_group_rows(&refused_batches),
            vec![
                (
                    "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
                (
                    "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
            ]
        );
        assert!(
            refusal_pool.peak() > 0,
            "FlatDict namespace refusal must charge decoded dictionary bytes to query MemoryPool"
        );
        assert_eq!(refusal_pool.reserved(), 0);

        // 6. R4 FIND-R12-03: Separate admitted-path case with an actual compressed values
        //    leaf with long shared prefixes so expanded bytes (>130 KiB) far exceed the
        //    naive `values.nbytes() * 2` / `n * 16` estimate (~4 KiB).
        {
            use vortex::compressor::BtrBlocksCompressorBuilder;
            use vortex::layout::layouts::dict::FrontCodedDictCache as _;

            let session = oracle_vortex_session();
            let mut exec_ctx = session.create_execution_ctx();
            let shared_prefix = "p".repeat(512);
            let long_strs: Vec<String> = (0..256)
                .map(|i| format!("{shared_prefix}-item-{i:04}"))
                .collect();
            let expected_expanded_payload: usize = long_strs.iter().map(String::len).sum();
            let expected_expanded_total =
                expected_expanded_payload + (257 * std::mem::size_of::<u32>());
            assert!(expected_expanded_total > 130_000);
            let long_refs: Vec<Option<&str>> = long_strs.iter().map(|s| Some(s.as_str())).collect();
            let fc_long = encode_front_coded_test_utf8(&long_refs);
            // Compress the front-coded values leaf so `values.as_opt::<VarBinView>()` is None
            // and compressed `nbytes()` is tiny compared to `expected_expanded_total`.
            let compressed_leaf = BtrBlocksCompressorBuilder::from_session(&session)
                .build()
                .compress(&fc_long, &mut exec_ctx)
                .expect("compress front-coded values leaf");
            assert!(
                compressed_leaf
                    .as_opt::<vortex::array::arrays::VarBinView>()
                    .is_none(),
                "compressed values leaf must not already be canonical VarBinView"
            );
            assert!(
                usize::try_from(compressed_leaf.nbytes()).unwrap_or(usize::MAX) * 2
                    < expected_expanded_total / 4,
                "compressed leaf estimate must be far below expanded bytes"
            );
            // Wrap compressed leaf buffers with a real SegmentIdentity via Zstd/raw buffer tag:
            // write a 1-column sealed Vortex file or tag the compressed leaf buffer directly.
            let leaf_obj =
                ObjectIdentity::from_path("tenant/r4_compressed_long_prefix.vortex", None);
            let tagged_compressed = {
                use futures_util::TryStreamExt as _;
                use vortex::file::WriteOptionsSessionExt as _;
                let mut buf = Vec::new();
                session
                    .write_options()
                    .write(&mut buf, compressed_leaf.clone().to_array_stream())
                    .await
                    .expect("serialize compressed leaf");
                let tagged_buf = SegmentExternalOwner::tag_buffer(
                    ByteBuffer::from(buf),
                    SegmentIdentity {
                        tenant_id: *FIXTURE_TENANT,
                        object: leaf_obj,
                        segment_id: 55,
                    },
                    *blake3::hash(b"tenant/r4_compressed_long_prefix.vortex").as_bytes(),
                );
                let opened_leaf = session
                    .open_options()
                    .open_buffer(tagged_buf)
                    .expect("open tagged compressed leaf");
                let mut stream = opened_leaf
                    .scan()
                    .expect("scan")
                    .into_array_stream()
                    .expect("stream");
                stream.try_next().await.expect("next").expect("chunk")
            };
            assert!(
                extract_segment_identity_from_array(&tagged_compressed).is_some(),
                "compressed values leaf must carry SegmentIdentity"
            );

            // (a) Tight shard cap (16 KiB) + tight execution pool (16 KiB): bigger than naive
            //     estimate (~4 KiB) but smaller than exact expanded (~134 KiB) -> MUST refuse
            //     BEFORE expanding (`flat_dict_builds` unchanged).
            file_cache.set_flat_dicts_cap_for_test(Some(16 * 1024));
            let tight_pool = RecordingMemoryPool::new(16 * 1024);
            let tight_attempt = VortexAttemptContext::new();
            tight_attempt.bind(
                None,
                Some(Arc::clone(&tight_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let fc_cache_tight = FrontCodedDictCache::new(
                Arc::clone(file_cache),
                Arc::clone(&tight_attempt),
                Arc::new(RwLock::new(HashMap::new())),
            );
            let builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
            let err = fc_cache_tight
                .decode_front_coded(tagged_compressed.clone(), &mut exec_ctx)
                .expect_err("compressed long-prefix leaf exceeding tight cap+pool must refuse");
            assert!(
                err.to_string().contains("query memory pool exhausted"),
                "expected memory refusal before exact expanded allocation, got: {err}"
            );
            assert_eq!(
                file_cache.dict_hot_path_stats().flat_dict_builds,
                builds_before,
                "compressed long-prefix refusal must not start expansion"
            );
            file_cache.set_flat_dicts_cap_for_test(None);

            // (b) Admitted path with TestFlightPause: witness in_flight reservation covers
            //     exact expanded payload + offsets (>= expected_expanded_total) BEFORE expansion.
            let lp_pause = crate::storage::file_cache::TestFlightPause::new();
            file_cache.set_flat_dict_pause(Some(Arc::clone(&lp_pause)));
            let ample_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let ample_attempt = VortexAttemptContext::new();
            ample_attempt.bind(
                None,
                Some(Arc::clone(&ample_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let fc_cache_ample = Arc::new(FrontCodedDictCache::new(
                Arc::clone(file_cache),
                Arc::clone(&ample_attempt),
                Arc::new(RwLock::new(HashMap::new())),
            ));
            let lp_task = tokio::spawn({
                let cache = Arc::clone(&fc_cache_ample);
                let arr = tagged_compressed.clone();
                let sess = session.clone();
                async move { cache.decode_front_coded_async(arr, &sess).await }
            });
            lp_pause.wait_leader_entered().await;
            let (_, in_flight_lp) = file_cache.flat_dicts_accounted_bytes();
            assert!(
                in_flight_lp >= expected_expanded_total,
                "compressed long-prefix leaf must reserve exact expanded bytes ({expected_expanded_total}) before expansion (observed in_flight={in_flight_lp})"
            );
            lp_pause.release();
            file_cache.set_flat_dict_pause(None);
            let lp_decoded = lp_task.await.expect("lp join").expect("lp decode succeeds");
            let lp_arrow = lp_decoded
                .execute_arrow(Some(&Field::new("s", DataType::Utf8, false)), &mut exec_ctx)
                .expect("lp arrow");
            let lp_str = lp_arrow
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("lp utf8");
            assert_eq!(lp_str.len(), 256);
            assert_eq!(lp_str.value(0), long_strs[0]);
            assert_eq!(lp_str.value(255), long_strs[255]);
        }

        // 7. R4 FIND-R12-03: Generic dictionary SQL expression under normal physical
        //    `Utf8View` schema must charge newly allocated Arrow `BinaryView` descriptors
        //    (`n * 16` bytes) before materialization and while retained, share that charge
        //    on repeated use, and keep `FlatDict` payload+offsets charged once at its owner.
        {
            let view_schema = Arc::new(Schema::new(vec![
                Field::new("cat_a", DataType::Utf8View, false)
                    .with_metadata(schema.field(0).metadata().clone()),
                Field::new("cat_b", DataType::Utf8View, false)
                    .with_metadata(schema.field(1).metadata().clone()),
                schema.field(2).clone(),
            ]));
            let view_sql_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let view_batches = run_front_coded_test_sql_result(
                Arc::clone(&warehouse),
                *FIXTURE_TENANT,
                Arc::clone(&view_schema),
                path.to_string(),
                file_bytes.len(),
                "SELECT upper(cat_a) AS up_cat, COUNT(*) FROM t \
                 WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY upper(cat_a)"
                    .to_owned(),
                Arc::clone(&view_sql_pool),
            )
            .await
            .expect("generic dict SQL under Utf8View schema succeeds");
            let mut up_rows: Vec<(String, i64)> = Vec::new();
            for b in &view_batches {
                let col_str = arrow::compute::cast(b.column(0), &DataType::Utf8).expect("utf8");
                let strs = col_str.as_any().downcast_ref::<StringArray>().expect("str");
                let cnt = arrow::compute::cast(b.column(1), &DataType::Int64).expect("i64");
                let cnts = cnt.as_any().downcast_ref::<Int64Array>().expect("cnt");
                for i in 0..b.num_rows() {
                    up_rows.push((strs.value(i).to_owned(), cnts.value(i)));
                }
            }
            up_rows.sort();
            assert_eq!(
                up_rows,
                vec![
                    ("ALPHA-CAT-03-LONG-PREFIX-FOR-FRONT-CODE".to_owned(), 1_024),
                    ("ALPHA-CAT-11-LONG-PREFIX-FOR-FRONT-CODE".to_owned(), 1_024),
                ]
            );

            // Directly observe `DictEvalCache` + `SharedDictEvalRegistry` view-descriptor
            // charging for `Utf8View` over a retained `FlatDict` through the production
            // `materialize_computed_cols` entry point: descriptor bytes (`n * 16`) must
            // be charged separately from `FlatDict` payload+offsets, shared on repeat use,
            // and released on clear.
            let retained_entry = file_cache
                .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                    tenant_id: *FIXTURE_TENANT,
                    object: ObjectIdentity::from_path(path.as_ref(), None),
                    col_id: 501,
                    dict_slice_id: 0,
                })
                .expect("cached FlatDict entry");
            let dict_len = retained_entry.value().len();
            let expected_descriptor_bytes = dict_len * std::mem::size_of::<u128>();
            let flat_dict_retained = retained_entry.retained_bytes();
            let source_values = varbin_array_from_retained_flat_dict(
                RetainedFlatDict::Cached(retained_entry),
                vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
            );
            let input_field = Arc::new(Field::new("cat_a", DataType::Utf8View, false));
            let input_schema = Arc::new(Schema::new(vec![input_field.as_ref().clone()]));
            // Two distinct generic expressions on the same `source_values` share the
            // single decoded `Utf8View` Arrow input allocation.
            let upper_udf = datafusion::functions::string::upper();
            let lower_udf = datafusion::functions::string::lower();
            let col_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
                datafusion::physical_expr::expressions::Column::new("cat_a", 0),
            );
            let out_field1 = Arc::new(Field::new("c1", DataType::Utf8View, false));
            let out_field2 = Arc::new(Field::new("c2", DataType::Utf8View, false));
            let expr1: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
                Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
                    "upper",
                    upper_udf,
                    vec![Arc::clone(&col_expr)],
                    Arc::clone(&out_field1),
                    Arc::new(datafusion::config::ConfigOptions::default()),
                ));
            let expr2: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
                Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
                    "lower",
                    lower_udf,
                    vec![col_expr],
                    Arc::clone(&out_field2),
                    Arc::new(datafusion::config::ConfigOptions::default()),
                ));
            let spec1 = super::super::vortex_engine::dict_eval::ComputedColSpec::new(
                expr1,
                vec![0],
                Arc::clone(&input_schema),
                out_field1,
            );
            let spec2 = super::super::vortex_engine::dict_eval::ComputedColSpec::new(
                expr2,
                vec![0],
                Arc::clone(&input_schema),
                out_field2,
            );
            let dict_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let dict_pool_dyn: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
                Arc::clone(&dict_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>;
            let shared_eval =
                super::super::vortex_engine::dict_eval::SharedDictEvalRegistry::new(&dict_pool_dyn);
            let mut eval_cache = super::super::vortex_engine::dict_eval::DictEvalCache::default();
            let session = oracle_vortex_session();
            let mut exec_ctx = session.create_execution_ctx();
            let codes_arr = vortex::array::arrays::PrimitiveArray::from_iter(
                (0..128_u32).map(|i| i % u32::try_from(dict_len).expect("u32")),
            );
            let mut seg1 = super::super::vortex_engine::vector::DecodedSegment {
                len: 128,
                columns: vec![super::super::vortex_engine::vector::VortexColumn::Dict {
                    codes: super::super::vortex_engine::vector::DictCodes::Primitive(
                        codes_arr.clone(),
                    ),
                    codes_validity: vortex::mask::Mask::new_true(128),
                    values: source_values.clone(),
                    compacted: None,
                    offset: 0,
                    len: 128,
                }],
            };
            let mut dctx = super::super::vortex_engine::dict_eval::DictEvalCtx {
                cache: &mut eval_cache,
                shared_eval: &shared_eval,
                shared_dicts: None,
                session: &session,
                ctx: &mut exec_ctx,
            };
            super::super::vortex_engine::dict_eval::materialize_computed_cols(
                &mut seg1,
                &[spec1],
                &mut dctx,
            )
            .expect("materialize first generic dict expr under Utf8View");
            let charged_first = dctx.cache.allocated_bytes();
            assert!(
                charged_first >= expected_descriptor_bytes && charged_first < flat_dict_retained,
                "Utf8View descriptor backing ({expected_descriptor_bytes}B) must be charged separately from FlatDict payload+offsets ({flat_dict_retained}B), got {charged_first}"
            );
            // Second distinct generic expression over the SAME `source_values` reuses the
            // cached `Utf8View` descriptors and shares its single charge (zero growth).
            let mut seg2 = super::super::vortex_engine::vector::DecodedSegment {
                len: 128,
                columns: vec![super::super::vortex_engine::vector::VortexColumn::Dict {
                    codes: super::super::vortex_engine::vector::DictCodes::Primitive(codes_arr),
                    codes_validity: vortex::mask::Mask::new_true(128),
                    values: source_values,
                    compacted: None,
                    offset: 0,
                    len: 128,
                }],
            };
            super::super::vortex_engine::dict_eval::materialize_computed_cols(
                &mut seg2,
                &[spec2],
                &mut dctx,
            )
            .expect("materialize second generic dict expr sharing Utf8View descriptors");
            assert_eq!(
                dctx.cache.allocated_bytes(),
                charged_first,
                "repeated use of cached Utf8View descriptors must share the single charge"
            );
            dctx.cache.clear();
            assert_eq!(dctx.cache.allocated_bytes(), 0);
        }
    }

    /// Regression test for Gate 2a ClickBench panic: nullable `utf8?` columns
    /// with all-valid front-coded dictionary entries must decode through
    /// `FrontCodedDictCache`, `varbin_array_from_retained_flat_dict`, and
    /// `CachedDecodedVarBinView::to_arrow_array` without panicking on
    /// `Validity::NonNullable`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r3_real_front_coded_dictionary_nullable_utf8_reuses_flat_dict() {
        let (schema, file_bytes) = build_front_coded_test_file(true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");
        let path = Path::from("tenant/r3_front_coded_nullable_utf8.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file_bytes.clone().into())
            .await
            .expect("put file");

        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let batches = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
             WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
                .to_owned(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        assert_eq!(
            extract_front_coded_group_rows(&batches),
            vec![
                (
                    "alpha-cat-03-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
                (
                    "alpha-cat-11-long-prefix-for-front-code".to_owned(),
                    1_024,
                    39_936
                ),
            ]
        );
        assert_eq!(
            warehouse
                .storage()
                .decoded_onpair_cache()
                .expect("onpair cache")
                .total_bytes(),
            0
        );

        let retained = file_cache
            .get_flat_dict(&crate::storage::file_cache::FlatDictKey {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                col_id: 501,
                dict_slice_id: 0,
            })
            .expect("nullable front-coded column must admit FlatDict");
        let dict = crate::storage::CachedDecodedVarBinView::from_retained_flat_dict(
            crate::storage::file_cache::RetainedFlatDict::Cached(retained),
        );
        let mut exec_ctx = vortex::session::VortexSession::empty().create_execution_ctx();
        let nullable_view_field = Field::new("cat_a", DataType::Utf8View, true);
        let (arrow_vals, _did_cast) = dict
            .to_arrow_array(&DataType::Utf8View, &nullable_view_field, &mut exec_ctx)
            .expect("to_arrow_array for nullable Utf8View");
        assert_eq!(arrow_vals.data_type(), &DataType::Utf8View);
        assert_eq!(arrow_vals.len(), 16);
        assert_eq!(arrow_vals.null_count(), 0);
    }

    /// R3 proof for FIND-R12-04: real query-attempt cancellation propagates to
    /// waiters blocked in segment, dictionary, and prepared-index single-flight
    /// preparation across V2, V1, and follower bindings without starting
    /// duplicate work, while surviving attempts receive the leader's result and
    /// leader errors/panics wake waiters cleanly for subsequent retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn r3_query_attempt_cancel_reaches_preparation_waiters() {
        use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        /// Test stage authority accepting the fixture tenant's signed stage
        /// claims so registered follower execution routes through production
        /// [`AnalyticalStageIngress`] and [`AnalyticalSessionBuilder`] binding.
        struct AllowFixtureStageAuthority {
            /// Authorized fixture tenant embedded in issued stage ticket claims.
            tenant: DataTenantId,
        }
        #[async_trait]
        impl super::super::peer::OracleStageAuthority for AllowFixtureStageAuthority {
            async fn authorize_stage(
                &self,
                _context: &wyrd_spec::vala::api::PeerContext,
                binding: &super::super::peer::StageBinding,
                body: &[u8],
                now: chrono::DateTime<chrono::Utc>,
            ) -> Result<super::super::peer::AuthorizedStage, super::super::peer::PeerSecurityError>
            {
                let claims = super::super::peer::StageTicketClaims::for_binding(
                    binding,
                    super::super::peer::stage_body_digest(body)
                        .map_err(|_| super::super::peer::PeerSecurityError::Claims)?,
                    (now + chrono::Duration::hours(1)).timestamp_millis(),
                    0,
                    Vec::new(),
                );
                Ok(super::super::peer::AuthorizedStage {
                    claims,
                    tenant_id: self.tenant,
                })
            }
        }

        /// Ensures an armed [`TestFlightPause`] is always released on unwind so
        /// blocked leader threads cannot stall Tokio runtime teardown on test failure.
        struct PauseGuard(
            /// Armed flight pause released on drop.
            Arc<crate::storage::file_cache::TestFlightPause>,
        );
        impl Drop for PauseGuard {
            fn drop(&mut self) {
                self.0.release();
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");

        let batch = large_batch(20_000);
        let file_bytes = {
            let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                batch.schema_ref(),
                "test-r3-cancel-waiters",
                crate::vortex::VortexWriterOptions {
                    two_layer_compact: true,
                    ..crate::vortex::VortexWriterOptions::default()
                },
            )
            .expect("open cancel writer");
            writer.write(&batch).expect("write cancel batch");
            Bytes::from(
                writer
                    .finish(*FIXTURE_TENANT, None)
                    .expect("finish cancel")
                    .2,
            )
        };
        let path = Path::from("tenant/r3_cancel_waiters.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file_bytes.clone().into())
            .await
            .expect("put cancel test file");

        let oracle_resources = crate::resources::BifrostRuntimeResources::composed_for_test(
            4 << 30,
            1 << 30,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("oracle resources");
        let node_id = wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7());
        let local_role = crate::cluster::RegisteredRole {
            key: wyrd_spec::vala::api::ClusterNodeKey {
                node_id,
                role: wyrd_spec::vala::api::ClusterRole::Oracle,
            },
            fencing_token: 1,
            capabilities: wyrd_spec::vala::api::ClusterCapabilities::OracleV1(
                wyrd_spec::vala::api::OracleCapabilitiesV1 {
                    storage_protocol_version: 1,
                    cpu_cores: 4.0,
                    memory_budget_bytes: 512 * 1024 * 1024,
                    cpu_cores_per_slot: 1.0,
                    memory_bytes_per_slot: 128 * 1024 * 1024,
                    raw_slots: 4,
                    usable_slots: 4,
                    supported_classes: vec![
                        crate::oracle::QueryClass::Interactive,
                        crate::oracle::QueryClass::Analytical,
                    ],
                    max_workers_per_query: 4,
                },
            ),
        };
        let admission = Arc::new(
            super::super::admission::OracleAdmission::with_config(
                local_role.clone(),
                true,
                super::super::admission::OracleAdmissionConfig::from(&super::super::OracleConfig {
                    tenant_interactive_slots: 8,
                    tenant_analytical_slots: 8,
                    ..super::super::OracleConfig::default()
                }),
                oracle_resources.clone(),
            )
            .expect("oracle admission"),
        );
        let reservations = Arc::new(super::super::dispatcher::ReservationRegistry::new(64, 64));
        let audit_sink: Arc<dyn super::super::OracleAudit> =
            Arc::new(super::super::AcceptingOracleAudit);

        let stage_authority = Arc::new(AllowFixtureStageAuthority {
            tenant: *FIXTURE_TENANT,
        });
        let follower_supervisor = Arc::new(super::super::analytical::AnalyticalSupervisor::new());
        let follower_egress = Arc::new(super::super::analytical::AnalyticalStageEgress::new(
            node_id,
            1,
            chrono::Duration::seconds(30),
            super::super::dispatcher::BifrostPeerTls::unreachable_for_test(),
        ));
        let follower_ingress = super::super::analytical::AnalyticalStageIngress::new(
            super::super::analytical::AnalyticalStageIngressConfig {
                node_id,
                oracle_fence: 1,
                authority: Arc::clone(&stage_authority)
                    as Arc<dyn super::super::peer::OracleStageAuthority>,
                supervisor: Arc::clone(&follower_supervisor),
                reservations: Arc::clone(&reservations),
                egress: Arc::clone(&follower_egress),
                objects: Arc::clone(&warehouse),
                workloads: oracle_resources.workloads().clone(),
            },
        );

        let make_auth_context = || {
            let mut perms = wyrd_runtime::PermissionSet::default();
            perms.insert(wyrd_runtime::Permission::bifrost_query_read());
            super::super::AuthorizedQueryContext::try_new(
                wyrd_runtime::Principal::new(
                    wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
                    wyrd_runtime::PrincipalKind::User,
                    *FIXTURE_TENANT,
                    perms,
                ),
                *FIXTURE_TENANT,
                wyrd_spec::request_id::RequestId::now_v7(),
                None,
                wyrd_spec::vala::api::AuthMethod::Internal,
                wyrd_runtime::Permission::bifrost_query_read(),
            )
            .expect("authorized query context")
        };

        let fixture_cut = Arc::new(crate::catalog::PinnedSealedTable {
            binding: crate::catalog::TenantTableBinding::resolve((
                *FIXTURE_TENANT,
                crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans"),
            ))
            .expect("binding"),
            table_uid: crate::catalog::TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes()),
            iceberg_table: super::super::exec::tests::projection_fixture_table(),
            snapshot_id: Some(1),
            snapshot_digest: "r4-snap".to_owned(),
            iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
            iceberg_files: Arc::new(Vec::new()),
            cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
            hot_files: Vec::new(),
            hot_manifest_digest: "r4-hot".to_owned(),
            estimated_bytes: 0,
            publication_revisions: HashMap::new(),
        });

        let spawn_scan_attempt = |scan_v2: bool, follower: bool| {
            let warehouse = Arc::clone(&warehouse);
            let admission = Arc::clone(&admission);
            let audit_sink = Arc::clone(&audit_sink);
            let fixture_cut = Arc::clone(&fixture_cut);
            let oracle_resources = oracle_resources.clone();
            let follower_ingress = Arc::clone(&follower_ingress);
            let reservations = Arc::clone(&reservations);
            let schema = batch.schema();
            let path_str = path.to_string();
            let size = file_bytes.len();
            let attempt_cancel_tx = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
            let attempt_cancel_rx = Arc::clone(&attempt_cancel_tx);
            let ready = Arc::new(tokio::sync::Notify::new());
            let ready_tx = Arc::clone(&ready);
            let handle = tokio::spawn(async move {
                let source: Arc<dyn FileSource> = if follower {
                    let mut opts = vortex_datafusion::VortexTableOptions::default();
                    opts.scan_v2 = scan_v2;
                    Arc::new(
                        VortexSource::new(
                            TableSchema::from(Arc::clone(&schema)),
                            oracle_vortex_session(),
                        )
                        .with_options(opts)
                        .with_projection_pushdown(true),
                    )
                } else {
                    let mut opts = vortex_datafusion::VortexTableOptions::default();
                    opts.scan_v2 = scan_v2;
                    let src = VortexSource::new(
                        TableSchema::from(Arc::clone(&schema)),
                        oracle_vortex_session(),
                    )
                    .with_options(opts)
                    .with_projection_pushdown(true);
                    tenant_reads(
                        src,
                        &HotObjects::Warehouse(Arc::clone(&warehouse)),
                        *FIXTURE_TENANT,
                        true,
                    )
                };
                let plan = super::super::exec::hot_file_scan(
                    source,
                    vec![super::super::exec::HotFileSource {
                        location: path_str,
                        size_bytes: size,
                        row_count: Some(20_000),
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    &schema,
                    None,
                    &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
                    None,
                )
                .expect("plan scan");

                let now = chrono::Utc::now();
                let wall_deadline = now + chrono::Duration::hours(1);
                let deadline = std::time::Instant::now() + Duration::from_secs(3600);
                if follower {
                    use futures_util::StreamExt as _;

                    // Register a real follower reservation + authorize graph via
                    // `AnalyticalStageIngress`, then execute through the follower `Worker`
                    // which invokes the registered `AnalyticalSessionBuilder` +
                    // `TenantWarehouseReads` `WorkerPlanRewriteHandler`.
                    let query_id = super::super::QueryId::new(uuid::Uuid::now_v7());
                    let df_query_id = uuid::Uuid::now_v7();
                    let graph_key = super::super::analytical::AnalyticalGraphKey {
                        public_query_id: super::super::analytical::PublicQueryId::from_uuid(
                            query_id.as_uuid(),
                        ),
                        datafusion_query_id: super::super::analytical::DataFusionQueryId::from_uuid(
                            df_query_id,
                        ),
                    };
                    let envelope = oracle_resources
                        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                            crate::oracle::QueryClass::Analytical,
                            1,
                        ))
                        .expect("follower envelope");
                    let held = reservations
                        .hold(
                            &wyrd_spec::vala::api::ReserveNodeSlotsRequest {
                                query_id,
                                leader_node_id: node_id,
                                leader_fencing_token: 1,
                                expires_at: wall_deadline,
                                graph: wyrd_spec::vala::api::AnalyticalGraphRef {
                                    public_query_id: query_id.as_uuid(),
                                    datafusion_query_id: df_query_id,
                                },
                            },
                            now,
                            Box::new(envelope),
                        )
                        .expect("hold follower grant");
                    let res_id_str = held.reservation().reservation_id.as_uuid().to_string();
                    let wire_identity = super::super::analytical_transport::StageWireIdentity {
                        source_node_id: node_id,
                        source_fence: 1,
                        tenant_id: *FIXTURE_TENANT,
                        graph: graph_key,
                        snapshot_digest: "r4-snap".to_owned(),
                        stage_id: 0,
                        task_id: Some(0),
                        attempt: 0,
                        reservation_id: res_id_str,
                        permission_digest: "r4-perms".to_owned(),
                    };
                    let mut headers = http::HeaderMap::new();
                    wire_identity
                        .write(&mut headers)
                        .expect("encode wire identity");
                    let binding = wire_identity.to_binding(
                        super::super::peer::StageOperationV1::SetPlan,
                        node_id,
                        1,
                    );
                    let body = b"r4-cancel-stage";
                    let claims = super::super::peer::StageTicketClaims::for_binding(
                        &binding,
                        super::super::peer::stage_body_digest(body).expect("body digest"),
                        wall_deadline.timestamp_millis(),
                        0,
                        Vec::new(),
                    );
                    let peer_ctx = claims
                        .to_context(super::super::peer::StageOperationV1::SetPlan)
                        .expect("peer context");
                    super::super::analytical_transport::write_context(&mut headers, &peer_ctx)
                        .expect("write peer context");
                    let _ = follower_ingress
                        .authorize_stage_message(
                            super::super::peer::StageOperationV1::SetPlan,
                            &headers,
                            body,
                            now,
                        )
                        .await
                        .expect("authorize follower graph");
                    let worker = follower_ingress
                        .graph_worker(&graph_key)
                        .expect("graph_worker ok")
                        .expect("follower worker present");
                    let task_key = datafusion_distributed::TaskKey {
                        query_id: df_query_id,
                        stage_id: 0,
                        task_number: 0,
                    };
                    let set_plan_req = datafusion_distributed::SetPlanRequest {
                        task_key,
                        task_count: 1,
                        plan: datafusion_distributed::MaybeEncoded::Decoded(plan),
                        work_unit_feed_declarations: Vec::new(),
                        target_worker_url: url::Url::parse("http://follower.invalid").expect("url"),
                        query_start_time_ns: 0,
                    };
                    let _metrics_stream = worker
                        .coordinator_channel(
                            headers,
                            set_plan_req,
                            futures_util::stream::pending().boxed(),
                        )
                        .await
                        .expect("follower coordinator_channel sets and rewrites plan");
                    // Dropping `held` settles the follower graph through the real
                    // `AnalyticalStageIngress` settlement driver, cancelling its token.
                    let cancel_trigger = CancellationToken::new();
                    let cancel_watcher = cancel_trigger.clone();
                    tokio::spawn(async move {
                        cancel_watcher.cancelled().await;
                        drop(held);
                    });
                    *attempt_cancel_tx.lock().expect("lock") = Some(cancel_trigger);
                    ready_tx.notify_one();
                    let (streams, _task_ctx) = worker
                        .execute_task(datafusion_distributed::ExecuteTaskRequest {
                            task_key,
                            target_partition_start: 0,
                            target_partition_end: 1,
                            producer_head: datafusion_distributed::ProducerHead::None,
                        })
                        .await?;
                    let mut out = Vec::new();
                    for mut s in streams {
                        while let Some(item) = s.next().await {
                            out.push(item?);
                        }
                    }
                    Ok(out)
                } else {
                    // Production leader path: admit via `OracleAdmission`, bind via `audit_and_bind_with`.
                    let attempt_id = super::super::QueryId::new(uuid::Uuid::now_v7());
                    let context = make_auth_context();
                    let admitted = admission
                        .admit_for_attempt(
                            super::super::admission::PreparedAdmission {
                                tenant: *FIXTURE_TENANT,
                                query_class: crate::oracle::QueryClass::Analytical,
                                target_partitions: 1,
                                deadline,
                                cancellation: CancellationToken::new(),
                            },
                            attempt_id,
                        )
                        .await
                        .expect("admit leader query");
                    let cancel_token = admitted.cancellation.clone();
                    *attempt_cancel_tx.lock().expect("lock") = Some(cancel_token);
                    ready_tx.notify_one();
                    let config = crate::resources::OracleSessionShape::for_test()
                        .session_config()
                        .with_extension(Arc::new(super::super::OracleExecutionLock::new()));
                    let retained = super::super::RetainedPhysicalPlan {
                        config,
                        root: plan,
                        analyze: false,
                        live_listing_lost: false,
                    };
                    let profile = super::super::profile::QueryProfile::disabled_shared();
                    let request = wyrd_spec::vala::api::BifrostQueryRequest {
                        sql: "SELECT * FROM t".to_owned(),
                        params: Vec::new(),
                        deadline_ms: None,
                    };
                    let perm_digest =
                        super::super::audit_digest("r4-cancel").expect("audit digest");
                    let _lock = super::super::audit_and_bind_with(
                        audit_sink.as_ref(),
                        super::super::CutAuditInput {
                            context: &context,
                            request: &request,
                            cuts: std::slice::from_ref(fixture_cut.as_ref()),
                            permission_digest: &perm_digest,
                            query_class: crate::oracle::QueryClass::Interactive,
                            oracle_count: 1,
                            deadline,
                            admitted: &admitted,
                        },
                        &retained,
                        wall_deadline,
                        None,
                        &profile,
                    )
                    .expect("production audit_and_bind_with succeeds");
                    let exec = admitted.execution().expect("admitted execution");
                    let task_ctx = Arc::new(datafusion::execution::TaskContext::new(
                        None,
                        "r4-leader".to_owned(),
                        retained.config,
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        HashMap::new(),
                        Arc::clone(exec.runtime()),
                    ));
                    let res = datafusion::physical_plan::collect(retained.root, task_ctx).await;
                    admitted.release();
                    res
                }
            });
            (handle, attempt_cancel_rx, ready)
        };

        // 1. Prepared-index single-flight wait on real opener (`validate_file` / `ensure_prepared_index`).
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let idx_pause = crate::storage::file_cache::TestFlightPause::new();
        let _idx_guard = PauseGuard(Arc::clone(&idx_pause));
        file_cache.set_prepared_index_pause(Some(Arc::clone(&idx_pause)));

        let (leader, _leader_cancel, _leader_ready) = spawn_scan_attempt(true, false);
        tokio::time::timeout(Duration::from_secs(3), idx_pause.wait_leader_entered())
            .await
            .expect("idx leader must enter prepared_indexes pause");

        let (cancelled, cancelled_token_cell, cancelled_ready) = spawn_scan_attempt(true, true);
        let (survivor, _surv_cancel, _surv_ready) = spawn_scan_attempt(true, false);
        tokio::time::timeout(Duration::from_secs(2), idx_pause.wait_for_waiters(2))
            .await
            .expect("both followers must enter prepared_indexes single-flight wait");

        let misses_before_cancel = file_cache.stats()[1].misses;
        cancelled_ready.notified().await;
        cancelled_token_cell
            .lock()
            .expect("lock")
            .as_ref()
            .expect("cancel token bound")
            .cancel();
        let cancelled_res = tokio::time::timeout(Duration::from_millis(400), cancelled)
            .await
            .expect("cancelled preparation waiter must exit promptly while leader is paused")
            .expect("cancelled task join");
        assert!(
            cancelled_res.is_err(),
            "cancelled preparation waiter must return cancellation/execution error, not succeed"
        );
        assert_eq!(
            file_cache.stats()[1].misses,
            misses_before_cancel,
            "cancelled waiter must not trigger duplicate index build while leader is held"
        );

        idx_pause.release();
        file_cache.set_prepared_index_pause(None);
        let leader_rows: usize = leader
            .await
            .expect("leader join")
            .expect("leader rows")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        let survivor_rows: usize = survivor
            .await
            .expect("survivor join")
            .expect("survivor rows")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(leader_rows, 20_000);
        assert_eq!(survivor_rows, 20_000);

        // 2. Segment unwrap wait across V2, V1 (`scan_v2=false`), and follower (`bind_warehouse_source`).
        for (label, scan_v2, follower) in [
            ("V2", true, false),
            ("V1", false, false),
            ("follower", true, true),
        ] {
            warehouse.storage().clear_data_cache_for_test();
            opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
            let seg_pause = crate::storage::file_cache::TestFlightPause::new();
            let _seg_guard = PauseGuard(Arc::clone(&seg_pause));
            file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&seg_pause)));

            let (seg_leader, _, _) = spawn_scan_attempt(scan_v2, follower);
            tokio::time::timeout(Duration::from_secs(3), seg_pause.wait_leader_entered())
                .await
                .unwrap_or_else(|_| panic!("{label}: seg leader must enter pause"));

            let (seg_cancelled, seg_cancel_cell, seg_cancel_ready) =
                spawn_scan_attempt(scan_v2, follower);
            let (seg_survivor, _, _) = spawn_scan_attempt(scan_v2, follower);
            tokio::time::timeout(Duration::from_secs(2), seg_pause.wait_for_waiters(2))
                .await
                .unwrap_or_else(|_| {
                    panic!("{label}: followers must enter unwrapped_segments wait")
                });

            let seg_misses_before = file_cache.stats()[0].misses;
            seg_cancel_ready.notified().await;
            seg_cancel_cell
                .lock()
                .expect("lock")
                .as_ref()
                .expect("seg cancel token bound")
                .cancel();
            let seg_cancelled_res = tokio::time::timeout(Duration::from_millis(400), seg_cancelled)
                .await
                .unwrap_or_else(|_| panic!("{label}: cancelled segment waiter must exit promptly"))
                .expect("seg cancel join");
            assert!(
                seg_cancelled_res.is_err(),
                "{label}: cancelled waiter must error"
            );
            assert_eq!(
                file_cache.stats()[0].misses,
                seg_misses_before,
                "{label}: cancelled segment waiter must not trigger duplicate decode while leader is held"
            );

            seg_pause.release();
            file_cache.set_unwrapped_segment_pause(None);
            let l_rows: usize = seg_leader
                .await
                .expect("seg leader join")
                .expect("seg leader")
                .iter()
                .map(RecordBatch::num_rows)
                .sum();
            let s_rows: usize = seg_survivor
                .await
                .expect("seg survivor join")
                .expect("seg survivor")
                .iter()
                .map(RecordBatch::num_rows)
                .sum();
            assert_eq!(l_rows, 20_000, "{label} leader rows");
            assert_eq!(s_rows, 20_000, "{label} survivor rows");
        }

        // 3. Dictionary preparation wait through real front-coded file + VortexAggregateExec.
        let dict_schema = Arc::new(Schema::new(vec![
            Field::new("cat", DataType::Utf8, false),
            Field::new("val", DataType::Int64, false),
        ]));
        let dict_batch = RecordBatch::try_new(
            Arc::clone(&dict_schema),
            vec![
                Arc::new(StringArray::from(
                    (0..8_192)
                        .map(|i| format!("dict-cancel-{:02}-long-prefix", i % 8))
                        .collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from((0..8_192).collect::<Vec<_>>())),
            ],
        )
        .expect("dict batch");
        let mut dict_writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            dict_schema.as_ref(),
            "test-r3-cancel-dict",
            VortexWriterOptions {
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("dict writer");
        dict_writer.write(&dict_batch).expect("write dict batch");
        let (_, _, dict_bytes) = dict_writer.finish(*FIXTURE_TENANT, None).expect("finish");
        let dict_path = Path::from("tenant/r3_cancel_dict.vortex");
        warehouse
            .storage()
            .objects()
            .put(&dict_path, dict_bytes.clone().into())
            .await
            .expect("put dict file");

        let spawn_dict_agg_attempt = || {
            let warehouse = Arc::clone(&warehouse);
            let admission = Arc::clone(&admission);
            let audit_sink = Arc::clone(&audit_sink);
            let fixture_cut = Arc::clone(&fixture_cut);
            let schema = Arc::clone(&dict_schema);
            let path_str = dict_path.to_string();
            let size = dict_bytes.len();
            let cancel_cell = Arc::new(std::sync::Mutex::new(None::<CancellationToken>));
            let cancel_cell_tx = Arc::clone(&cancel_cell);
            let ready = Arc::new(tokio::sync::Notify::new());
            let ready_tx = Arc::clone(&ready);
            let handle = tokio::spawn(async move {
                use datafusion::common::tree_node::{Transformed, TreeNode as _};

                let df_ctx = datafusion::prelude::SessionContext::new();
                df_ctx
                    .register_table(
                        "t",
                        Arc::new(
                            datafusion::datasource::MemTable::try_new(
                                Arc::clone(&schema),
                                vec![Vec::new()],
                            )
                            .expect("memtable"),
                        ),
                    )
                    .expect("register");
                let opts = crate::resources::OracleSessionShape::for_test().config_options();
                let source = vortex_source_with_options(
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    *FIXTURE_TENANT,
                    &schema,
                    true,
                    None,
                );
                let base_scan = super::super::exec::hot_file_scan(
                    source,
                    vec![super::super::exec::HotFileSource {
                        location: path_str,
                        size_bytes: size,
                        row_count: Some(8_192),
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    &HotObjects::Warehouse(warehouse),
                    &schema,
                    None,
                    &Arc::new(opts.clone()),
                    None,
                )
                .expect("base scan");
                let swapped = df_ctx
                    .sql("SELECT cat, COUNT(*) FROM t GROUP BY cat")
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan")
                    .transform_up(|node| {
                        if !node.children().is_empty() {
                            return Ok(Transformed::no(node));
                        }
                        let cols = node
                            .schema()
                            .fields()
                            .iter()
                            .map(|f| {
                                let idx = schema.index_of(f.name()).expect("col");
                                datafusion::physical_expr::projection::ProjectionExpr::new(
                                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                                        f.name(),
                                        idx,
                                    )),
                                    f.name(),
                                )
                            })
                            .collect::<Vec<_>>();
                        Ok(Transformed::yes(Arc::new(
                            datafusion::physical_plan::projection::ProjectionExec::try_new(
                                cols,
                                Arc::clone(&base_scan),
                            )?,
                        )))
                    })
                    .expect("swap")
                    .data;
                let fused = super::super::vortex_engine::planner::fuse_vortex_plans(swapped);
                let wall_deadline = chrono::Utc::now() + chrono::Duration::hours(1);
                let deadline = std::time::Instant::now() + Duration::from_secs(3600);
                let attempt_id = super::super::QueryId::new(uuid::Uuid::now_v7());
                let context = make_auth_context();
                let admitted = admission
                    .admit_for_attempt(
                        super::super::admission::PreparedAdmission {
                            tenant: *FIXTURE_TENANT,
                            query_class: crate::oracle::QueryClass::Interactive,
                            target_partitions: 1,
                            deadline,
                            cancellation: CancellationToken::new(),
                        },
                        attempt_id,
                    )
                    .await
                    .expect("admit dict leader query");
                *cancel_cell_tx.lock().expect("lock") = Some(admitted.cancellation.clone());
                ready_tx.notify_one();
                let config = crate::resources::OracleSessionShape::for_test()
                    .session_config()
                    .with_extension(Arc::new(super::super::OracleExecutionLock::new()));
                let retained = super::super::RetainedPhysicalPlan {
                    config,
                    root: fused,
                    analyze: false,
                    live_listing_lost: false,
                };
                let profile = super::super::profile::QueryProfile::disabled_shared();
                let request = wyrd_spec::vala::api::BifrostQueryRequest {
                    sql: "SELECT cat, COUNT(*) FROM t GROUP BY cat".to_owned(),
                    params: Vec::new(),
                    deadline_ms: None,
                };
                let perm_digest =
                    super::super::audit_digest("r4-dict-cancel").expect("audit digest");
                let _lock = super::super::audit_and_bind_with(
                    audit_sink.as_ref(),
                    super::super::CutAuditInput {
                        context: &context,
                        request: &request,
                        cuts: std::slice::from_ref(fixture_cut.as_ref()),
                        permission_digest: &perm_digest,
                        query_class: crate::oracle::QueryClass::Interactive,
                        oracle_count: 1,
                        deadline,
                        admitted: &admitted,
                    },
                    &retained,
                    wall_deadline,
                    None,
                    &profile,
                )
                .expect("production audit_and_bind_with for dict agg");
                let exec = admitted.execution().expect("admitted dict execution");
                let task_ctx = Arc::new(datafusion::execution::TaskContext::new(
                    None,
                    "r4-dict-leader".to_owned(),
                    retained.config,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    Arc::clone(exec.runtime()),
                ));
                let res = datafusion::physical_plan::collect(retained.root, task_ctx).await;
                admitted.release();
                res
            });
            (handle, cancel_cell, ready)
        };

        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&dict_path, *FIXTURE_TENANT);
        let dict_pause = crate::storage::file_cache::TestFlightPause::new();
        let _dict_guard = PauseGuard(Arc::clone(&dict_pause));
        file_cache.set_flat_dict_pause(Some(Arc::clone(&dict_pause)));

        let (d_leader, _, _) = spawn_dict_agg_attempt();
        tokio::time::timeout(Duration::from_secs(3), dict_pause.wait_leader_entered())
            .await
            .expect("dict leader must enter flat_dicts pause");
        let (d_cancelled, d_cancel_cell, d_cancel_ready) = spawn_dict_agg_attempt();
        let (d_survivor, _, _) = spawn_dict_agg_attempt();
        tokio::time::timeout(Duration::from_secs(2), dict_pause.wait_for_waiters(2))
            .await
            .expect("dict followers must enter flat_dicts single-flight wait");

        let dict_misses_before = file_cache.stats()[2].misses;
        let dict_builds_before = file_cache.dict_hot_path_stats().flat_dict_builds;
        let dict_fallbacks_before = file_cache.dict_hot_path_stats().legacy_dict_fallbacks;
        d_cancel_ready.notified().await;
        d_cancel_cell
            .lock()
            .expect("lock")
            .as_ref()
            .expect("dict cancel token bound")
            .cancel();
        let d_cancelled_res = tokio::time::timeout(Duration::from_millis(400), d_cancelled)
            .await
            .expect("cancelled dict waiter must exit promptly")
            .expect("dict cancel join");
        assert!(d_cancelled_res.is_err());
        assert_eq!(
            file_cache.stats()[2].misses,
            dict_misses_before,
            "cancelled dict waiter must not start a duplicate FlatDict miss while leader is held"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            dict_builds_before,
            "cancelled dict waiter must not start a duplicate FlatDict build while leader is held"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().legacy_dict_fallbacks,
            dict_fallbacks_before,
            "cancelled dict waiter must not fall back to default decode while leader is held"
        );

        dict_pause.release();
        file_cache.set_flat_dict_pause(None);
        let d_l_rows: usize = d_leader
            .await
            .expect("d leader join")
            .expect("d leader")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        let d_s_rows: usize = d_survivor
            .await
            .expect("d survivor join")
            .expect("d survivor")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(d_l_rows, 8);
        assert_eq!(d_s_rows, 8);

        // 4. Leader error and panic recovery controls wake waiting followers for retry.
        let key_err = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
            segment_id: 1,
        };
        let err_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&err_pause)));
        let leader_err = tokio::task::spawn_blocking({
            let fc = Arc::clone(file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_err, 64, || {
                    Err::<UnwrappedSegment, _>("boom")
                })
            }
        });
        err_pause.wait_leader_entered().await;
        let waiter_err = tokio::task::spawn_blocking({
            let fc = Arc::clone(file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_err, 64, || {
                    Ok::<_, &str>(UnwrappedSegment {
                        bytes: ByteBuffer::copy_from(b"retried-after-error"),
                    })
                })
            }
        });
        tokio::time::timeout(Duration::from_secs(2), err_pause.wait_for_waiters(1))
            .await
            .expect("waiter must enter");
        err_pause.release();
        file_cache.set_unwrapped_segment_pause(None);
        assert!(leader_err.await.expect("join").is_err());
        let retry_res = waiter_err
            .await
            .expect("waiter retry join")
            .expect("retry succeeds after leader error");
        assert!(matches!(retry_res, CacheOutcome::Cached(_)));

        let key_panic = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r3_err_panic.vortex", None),
            segment_id: 2,
        };
        let panic_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&panic_pause)));
        let leader_panic = tokio::task::spawn_blocking({
            let fc = Arc::clone(file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(
                    key_panic,
                    64,
                    || -> Result<UnwrappedSegment, &str> {
                        panic!("simulated leader panic");
                    },
                )
            }
        });
        panic_pause.wait_leader_entered().await;
        let waiter_panic = tokio::task::spawn_blocking({
            let fc = Arc::clone(file_cache);
            move || {
                fc.get_or_insert_unwrapped_segment(key_panic, 64, || {
                    Ok::<_, &str>(UnwrappedSegment {
                        bytes: ByteBuffer::copy_from(b"retried-after-panic"),
                    })
                })
            }
        });
        tokio::time::timeout(Duration::from_secs(2), panic_pause.wait_for_waiters(1))
            .await
            .expect("waiter must enter");
        panic_pause.release();
        file_cache.set_unwrapped_segment_pause(None);
        assert!(leader_panic.await.is_err());
        let retry_panic_res = waiter_panic
            .await
            .expect("waiter panic retry join")
            .expect("retry succeeds after leader panic");
        assert!(matches!(retry_panic_res, CacheOutcome::Cached(_)));
    }

    /// Deterministic hot-path invariant and Layer-1 refusal regression matrix
    /// for `FrontCodedDictCache` + `ImmutableFileCache`:
    /// - Parameterized over (a) non-nullable `Utf8` and (b) nullable `Utf8`
    ///   all-valid: warm reads assert `flat_dict_builds == 0`,
    ///   `legacy_dict_fallbacks == 0`, `prefix_scans == 0`, `flat_dict_hits > 0`,
    ///   and warm `flat_dicts` byte delta `== 0`, plus zero-copy `as_ptr()`
    ///   identity on Vortex `VarBinArray` payload bytes and `Buffer<u32>` offsets.
    /// - Case (e): Layer-1 unwrapped-segment cache refusal (`cap = 0`) with a
    ///   bound query `MemoryPool` preserves `SegmentIdentity` via
    ///   `SegmentExternalOwner::tag_buffer`, so `FrontCodedDictCache` still
    ///   admits into `flat_dicts` with `legacy_dict_fallbacks == 0` and hits on
    ///   the warm repeat query.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r3_warm_read_invariants_and_layer1_refusal_matrix() {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, VarBin};
        use vortex::array::dtype::{DType, Nullability};

        for nullable in [false, true] {
            let (schema, file_bytes) = build_front_coded_test_file(nullable).await;
            let dir = tempfile::tempdir().expect("tempdir");
            let log = Arc::new(ReadLog::default());
            let warehouse = logged_warehouse(dir.path(), &log);
            let file_cache = warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable file cache");
            let path = Path::from(if nullable {
                "tenant/r3_matrix_nullable.vortex"
            } else {
                "tenant/r3_matrix_non_nullable.vortex"
            });
            warehouse
                .storage()
                .objects()
                .put(&path, file_bytes.clone().into())
                .await
                .expect("put file");

            let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
                       WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
                .to_owned();

            // Cold read: builds FlatDicts with prefix scans, zero legacy fallbacks.
            warehouse.storage().clear_data_cache_for_test();
            opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
            let before_cold = file_cache.dict_hot_path_stats();
            let q1 = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path.to_string(),
                file_bytes.len(),
                sql.clone(),
                RecordingMemoryPool::new(64 * 1024 * 1024),
            )
            .await;
            assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
            let after_cold = file_cache.dict_hot_path_stats();
            assert!(
                after_cold.flat_dict_builds > before_cold.flat_dict_builds,
                "nullable={nullable}: cold query must build FlatDicts"
            );
            assert!(
                after_cold.prefix_scans > before_cold.prefix_scans,
                "nullable={nullable}: cold query must run 1 prefix scan per cold front-coded dict"
            );
            assert_eq!(
                after_cold.legacy_dict_fallbacks - before_cold.legacy_dict_fallbacks,
                0,
                "nullable={nullable}: all-valid front-coded dicts must not fall back"
            );

            // Warm read: clear RangeCache, keep ImmutableFileCache warm.
            let (bytes_before_warm, _) = file_cache.flat_dicts_accounted_bytes();
            assert!(bytes_before_warm > 0);
            warehouse
                .storage()
                .data_cache()
                .expect("data cache")
                .clear_for_test();
            let q2 = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path.to_string(),
                file_bytes.len(),
                sql.clone(),
                RecordingMemoryPool::new(64 * 1024 * 1024),
            )
            .await;
            assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
            let after_warm = file_cache.dict_hot_path_stats();
            let (bytes_after_warm, _) = file_cache.flat_dicts_accounted_bytes();
            assert_eq!(
                after_warm.flat_dict_builds - after_cold.flat_dict_builds,
                0,
                "nullable={nullable}: warm read must execute 0 FlatDict builds"
            );
            assert_eq!(
                after_warm.legacy_dict_fallbacks - after_cold.legacy_dict_fallbacks,
                0,
                "nullable={nullable}: warm read must execute 0 legacy fallbacks"
            );
            assert_eq!(
                after_warm.prefix_scans - after_cold.prefix_scans,
                0,
                "nullable={nullable}: warm read must execute 0 prefix scans"
            );
            assert!(
                after_warm.flat_dict_hits > after_cold.flat_dict_hits,
                "nullable={nullable}: warm read must hit flat_dicts"
            );
            assert_eq!(
                bytes_after_warm, bytes_before_warm,
                "nullable={nullable}: warm read must have 0 cache byte delta"
            );

            // Zero-copy pointer identity on a cached FlatDict from this file.
            let cached_entry = file_cache
                .get_flat_dict(&FlatDictKey {
                    tenant_id: *FIXTURE_TENANT,
                    object: ObjectIdentity::from_path(path.as_ref(), None),
                    col_id: 501,
                    dict_slice_id: 0,
                })
                .expect("col 501 slice 0 FlatDict must be resident");
            let expected_bytes_ptr = cached_entry.value().bytes.as_ptr();
            let expected_offsets_ptr = cached_entry.value().offsets.as_ptr();
            let dtype = DType::Utf8(if nullable {
                Nullability::Nullable
            } else {
                Nullability::NonNullable
            });
            let vx_arr =
                varbin_array_from_retained_flat_dict(RetainedFlatDict::Cached(cached_entry), dtype);
            let vb = vx_arr.as_opt::<VarBin>().expect("VarBinArray");
            assert_eq!(
                vb.bytes().as_ptr(),
                expected_bytes_ptr,
                "nullable={nullable}: VarBin payload must share FlatDict::bytes zero-copy"
            );
            let offsets_prim = vb
                .offsets()
                .as_opt::<Primitive>()
                .expect("Primitive offsets");
            assert_eq!(
                offsets_prim.as_slice::<u32>().as_ptr(),
                expected_offsets_ptr,
                "nullable={nullable}: VarBin offsets must share FlatDict::offsets Buffer<u32> zero-copy"
            );
        }

        // Case (e): Layer-1 cache refusal (`unwrapped_segments` cap = 0) with a
        // bound query MemoryPool must preserve `SegmentIdentity` via
        // `SegmentExternalOwner::tag_buffer` so `flat_dicts` still caches & hits.
        let (schema, file_bytes) = build_front_coded_test_file(false).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache");
        let path = Path::from("tenant/r3_layer1_refusal_preserves_identity.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file_bytes.clone().into())
            .await
            .expect("put file");

        file_cache.set_unwrapped_segments_cap_for_test(Some(0));
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let sql = "SELECT cat_a, COUNT(*), SUM(octet_length(cat_a)) FROM t \
                   WHERE cat_b = 'beta-dept-03-long-prefix-for-front-code' GROUP BY cat_a"
            .to_owned();
        let l1_before = file_cache.stats()[0];
        let dict_before = file_cache.dict_hot_path_stats();
        let q1 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            sql.clone(),
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        assert_eq!(extract_front_coded_group_rows(&q1).len(), 2);
        let l1_after = file_cache.stats()[0];
        let dict_after_q1 = file_cache.dict_hot_path_stats();
        let (flat_bytes_after_q1, _) = file_cache.flat_dicts_accounted_bytes();
        assert!(
            l1_after.refusals > l1_before.refusals,
            "Layer-1 unwrapped_segments cap=0 must trigger refusals ({l1_after:?})"
        );
        assert!(
            dict_after_q1.flat_dict_builds > dict_before.flat_dict_builds
                && flat_bytes_after_q1 > 0,
            "Layer-1 refusal must preserve SegmentIdentity into flat_dicts ({dict_after_q1:?})"
        );
        assert_eq!(
            dict_after_q1.legacy_dict_fallbacks - dict_before.legacy_dict_fallbacks,
            0,
            "Layer-1 refusal must not silently bypass FlatDict caching"
        );

        // Warm repeat query under continued Layer-1 refusal still hits flat_dicts
        // with 0 builds, 0 prefix scans, 0 legacy fallbacks, and 0 byte delta.
        let q2 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path.to_string(),
            file_bytes.len(),
            sql,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await;
        file_cache.set_unwrapped_segments_cap_for_test(None);
        assert_eq!(extract_front_coded_group_rows(&q2).len(), 2);
        let dict_after_q2 = file_cache.dict_hot_path_stats();
        let (flat_bytes_after_q2, _) = file_cache.flat_dicts_accounted_bytes();
        assert_eq!(
            dict_after_q2.flat_dict_builds,
            dict_after_q1.flat_dict_builds
        );
        assert_eq!(dict_after_q2.prefix_scans, dict_after_q1.prefix_scans);
        assert_eq!(
            dict_after_q2.legacy_dict_fallbacks,
            dict_after_q1.legacy_dict_fallbacks
        );
        assert!(dict_after_q2.flat_dict_hits > dict_after_q1.flat_dict_hits);
        assert_eq!(flat_bytes_after_q2, flat_bytes_after_q1);
    }

    /// Verifies `bind_source_attempt_context` does not clobber an already-bound
    /// `CancellationToken` when a caller passes `cancel = None`.
    #[test]
    fn bind_source_attempt_context_none_preserves_existing_cancellation() {
        use vortex::session::SessionExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Utf8, false)]));
        let file_source = vortex_source_with_options(
            &HotObjects::Warehouse(warehouse),
            *FIXTURE_TENANT,
            &schema,
            true,
            None,
        );
        let source = (file_source.as_ref() as &dyn std::any::Any)
            .downcast_ref::<VortexSource>()
            .expect("VortexSource");
        let cancel = tokio_util::sync::CancellationToken::new();
        bind_source_attempt_context(source, Some(cancel.clone()), None);
        let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            RecordingMemoryPool::new(1024 * 1024);
        bind_source_attempt_context(source, None, Some(pool));
        let attempt = source
            .vortex_session()
            .get_opt::<VortexAttemptSession>()
            .expect("VortexAttemptSession");
        assert!(!attempt.0.cancellation_token().is_cancelled());
        cancel.cancel();
        assert!(
            attempt.0.cancellation_token().is_cancelled(),
            "cancel = None must preserve the previously bound CancellationToken"
        );
    }

    /// Proves that when `prepared_indexes` refuses admission (`capacity <
    /// estimated`), [`TenantVortexReaderFactory::ensure_prepared_index`] returns
    /// `Ok(None)` immediately with zero segment reads (never invoking
    /// [`build_prepared_file_index_from_file`]), and succeeds once capacity is
    /// restored.
    #[tokio::test]
    async fn ensure_prepared_index_refused_performs_zero_segment_reads() {
        /// Segment source wrapper counting every segment read triggered by
        /// [`build_prepared_file_index_from_file`].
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

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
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
        let path = Path::from("warehouse/prepared-refusal/part-000.vortex");
        let store = warehouse.storage().objects();
        store
            .put(&path, PutPayload::from_bytes(Bytes::from(bytes.clone())))
            .await
            .expect("put vortex file");
        let file_len = bytes.len() as u64;

        let file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache enabled");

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

        let factory = TenantVortexReaderFactory {
            store: Arc::clone(store),
            metadata_cache: None,
            ranges: None,
            immutable_file_cache: Some(Arc::clone(file_cache)),
            decoded_onpair_cache: None,
            dict_slices: Arc::new(RwLock::new(HashMap::new())),
            attempt: VortexAttemptContext::new(),
            metadata_resources: None,
            cache_writes: true,
            tenant: *FIXTURE_TENANT,
        };

        // Tighten `prepared_indexes` cap below the file's estimated size so
        // admission is refused before `build_prepared_file_index_from_file`.
        file_cache.set_prepared_indexes_cap_for_test(Some(64));
        let reads_before = log.ranges(file_len).len();
        let refusals_before = file_cache.stats()[1].refusals;

        let refused = factory
            .ensure_prepared_index(path.as_ref(), &vortex_file, Some(schema.as_ref()))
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
            object: ObjectIdentity::from_path(path.as_ref(), None),
        };
        assert!(
            file_cache.get_prepared_index(&key).is_none(),
            "refused index must not be cached"
        );

        // Restoring normal budget admits and populates real granule stats.
        file_cache.set_prepared_indexes_cap_for_test(None);
        let admitted = factory
            .ensure_prepared_index(path.as_ref(), &vortex_file, Some(schema.as_ref()))
            .await
            .expect("admitted ensure_prepared_index succeeds")
            .expect("index must be cached once capacity is restored");
        assert_eq!(admitted.value().columns.len(), 2);
        assert!(
            admitted
                .value()
                .columns
                .iter()
                .all(|c| !c.granules.is_empty()),
            "admitted prepared index must populate per-granule stats"
        );
        assert!(
            segment_requests.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "admitted build must read zoned stats segments"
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
        let path = Path::from("warehouse/wave_a_dict_coords.vortex");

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

        let meta_cache = storage.metadata_cache().cloned();
        let factory = TenantVortexReaderFactory {
            store: Arc::clone(&store),
            metadata_cache: meta_cache.clone(),
            ranges: storage.data_cache().cloned(),
            immutable_file_cache: storage.immutable_file_cache().cloned(),
            decoded_onpair_cache: Some(Arc::clone(&onpair_cache)),
            dict_slices: Arc::new(RwLock::new(HashMap::new())),
            attempt: VortexAttemptContext::new(),
            metadata_resources: storage.metadata_resources().cloned(),
            cache_writes: true,
            tenant: *FIXTURE_TENANT,
        };

        // Cold validate_file populates OpenedVortexFileCache + dict_slice_coords.
        let _ = factory
            .validate_file(&pf, &vortex_file, false)
            .await
            .expect("cold validate_file");
        let cached = opened_vortex_file_cache()
            .get(
                meta_cache.as_ref().expect("metadata cache"),
                &path,
                *FIXTURE_TENANT,
                size,
            )
            .expect("entry cached after cold validate_file");

        // Warm validate_file with a brand-new DecodedOnPairCache (simulating
        // eviction) must NOT re-walk `collect_dict_slice_coords` yet must
        // re-register every cached coordinate into the fresh cache.
        let fresh_onpair = Arc::new(DecodedOnPairCache::new(4 << 20, None));
        let warm_factory = TenantVortexReaderFactory {
            store: Arc::clone(&store),
            metadata_cache: meta_cache,
            ranges: storage.data_cache().cloned(),
            immutable_file_cache: storage.immutable_file_cache().cloned(),
            decoded_onpair_cache: Some(Arc::clone(&fresh_onpair)),
            dict_slices: Arc::new(RwLock::new(HashMap::new())),
            attempt: VortexAttemptContext::new(),
            metadata_resources: storage.metadata_resources().cloned(),
            cache_writes: true,
            tenant: *FIXTURE_TENANT,
        };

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

    /// Concurrent cold misses against [`FrontCodedDictCache`] for the same
    /// compressed front-coded dictionary must coalesce BEFORE decompression and
    /// prefix-scanning so only 1 leader runs `estimate_cold_miss` and builds
    /// the [`FlatDict`] (`prefix_scans == 1`, `flat_dict_builds == 1`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn front_coded_dict_cache_single_flight_cold_miss_decodes_once() {
        use futures_util::TryStreamExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;

        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let shared_prefix = "https://example.com/single-flight-front-coded/";
        let raw_strs: Vec<String> = (0..128)
            .map(|i| format!("{shared_prefix}entry-{i:04}"))
            .collect();
        let raw_refs: Vec<Option<&str>> = raw_strs.iter().map(|s| Some(s.as_str())).collect();
        let fc_arr = encode_front_coded_test_utf8(&raw_refs);
        let compressed_leaf = BtrBlocksCompressorBuilder::from_session(&session)
            .build()
            .compress(&fc_arr, &mut exec_ctx)
            .expect("compress front-coded leaf");

        let serialize_tagged = |path_str: &'static str, seg_id: u32| {
            let sess = session.clone();
            let leaf = compressed_leaf.clone();
            async move {
                let mut buf = Vec::new();
                sess.write_options()
                    .write(&mut buf, leaf.to_array_stream())
                    .await
                    .expect("serialize compressed leaf");
                let tagged = SegmentExternalOwner::tag_buffer(
                    ByteBuffer::from(buf),
                    SegmentIdentity {
                        tenant_id: *FIXTURE_TENANT,
                        object: ObjectIdentity::from_path(path_str, None),
                        segment_id: seg_id,
                    },
                    *blake3::hash(path_str.as_bytes()).as_bytes(),
                );
                let opened = sess
                    .open_options()
                    .open_buffer(tagged)
                    .expect("open tagged leaf");
                let mut stream = opened
                    .scan()
                    .expect("scan")
                    .into_array_stream()
                    .expect("stream");
                stream.try_next().await.expect("next").expect("chunk")
            }
        };

        // 1. Async concurrent cold misses: pause leader inside `try_get_or_insert_flat_dict_async`
        //    so all 7 followers deterministically arrive while the leader is in-flight.
        let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
        let pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_flat_dict_pause(Some(Arc::clone(&pause)));

        let attempt = VortexAttemptContext::new();
        let pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        attempt.bind(
            None,
            Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let fc_cache = Arc::new(FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            Arc::clone(&attempt),
            Arc::new(RwLock::new(HashMap::new())),
        ));
        let tagged_async = serialize_tagged("tenant/single_flight_async.vortex", 71).await;

        let leader = tokio::spawn({
            let cache = Arc::clone(&fc_cache);
            let arr = tagged_async.clone();
            let sess = session.clone();
            async move { cache.decode_front_coded_async(arr, &sess).await }
        });
        pause.wait_leader_entered().await;

        let mut followers = Vec::new();
        for _ in 0..7 {
            let cache = Arc::clone(&fc_cache);
            let arr = tagged_async.clone();
            let sess = session.clone();
            followers.push(tokio::spawn(async move {
                cache.decode_front_coded_async(arr, &sess).await
            }));
        }
        // Yield briefly so followers enter `acquire_cold_flight_async` and park
        // on the single-flight slot before the leader completes.
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // While the leader is paused, only the leader has run `estimate_cold_miss`.
        assert_eq!(
            file_cache.dict_hot_path_stats().prefix_scans,
            1,
            "followers must wait on cold single-flight before prefix scanning"
        );

        pause.release();
        file_cache.set_flat_dict_pause(None);

        let leader_arr = leader
            .await
            .expect("leader join")
            .expect("leader decode succeeds");
        for f in followers {
            let arr = f
                .await
                .expect("follower join")
                .expect("follower decode succeeds");
            assert_eq!(arr.len(), raw_strs.len());
        }
        assert_eq!(leader_arr.len(), raw_strs.len());

        let async_stats = file_cache.dict_hot_path_stats();
        assert_eq!(
            async_stats.prefix_scans, 1,
            "concurrent async cold misses must prefix-scan exactly once"
        );
        assert_eq!(
            async_stats.flat_dict_builds, 1,
            "concurrent async cold misses must build FlatDict exactly once"
        );

        // 2. Sync concurrent cold misses via `decode_front_coded`.
        let sync_pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_flat_dict_pause(Some(Arc::clone(&sync_pause)));
        let tagged_sync = serialize_tagged("tenant/single_flight_sync.vortex", 72).await;

        let sync_leader = tokio::task::spawn_blocking({
            let cache = Arc::clone(&fc_cache);
            let arr = tagged_sync.clone();
            let sess = session.clone();
            move || {
                let mut ctx = sess.create_execution_ctx();
                cache.decode_front_coded(arr, &mut ctx)
            }
        });
        sync_pause.wait_leader_entered().await;

        let mut sync_followers = Vec::new();
        for _ in 0..3 {
            let cache = Arc::clone(&fc_cache);
            let arr = tagged_sync.clone();
            let sess = session.clone();
            sync_followers.push(tokio::task::spawn_blocking(move || {
                let mut ctx = sess.create_execution_ctx();
                cache.decode_front_coded(arr, &mut ctx)
            }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        assert_eq!(
            file_cache.dict_hot_path_stats().prefix_scans,
            2,
            "sync followers must wait on cold single-flight before prefix scanning"
        );

        sync_pause.release();
        file_cache.set_flat_dict_pause(None);

        let sync_leader_arr = sync_leader
            .await
            .expect("sync leader join")
            .expect("sync leader decode succeeds");
        assert_eq!(sync_leader_arr.len(), raw_strs.len());
        for f in sync_followers {
            let arr = f
                .await
                .expect("sync follower join")
                .expect("sync follower decode succeeds");
            assert_eq!(arr.len(), raw_strs.len());
        }

        let final_stats = file_cache.dict_hot_path_stats();
        assert_eq!(
            final_stats.prefix_scans, 2,
            "concurrent sync cold misses must prefix-scan exactly once"
        );
        assert_eq!(
            final_stats.flat_dict_builds, 2,
            "concurrent sync cold misses must build FlatDict exactly once"
        );
    }

    /// Verifies that [`VORTEX_EXECUTION_BATCH_ROWS`] (`65,536`) is applied
    /// consistently across initial sources ([`vortex_source_with_options`]),
    /// follower binding ([`bind_warehouse_source_with_options`]), and
    /// cached-plan rebinding ([`bind_warehouse_vortex_source_fresh`]),
    /// preserving aligned `65,536`-row batches, exact final partial tails, and
    /// selective `LIMIT` bounds on both direct `FileOpener` and
    /// `DataSourceExec` paths.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, object-store writes, opener/scan
    /// execution, aligned `65,536`-row + partial-tail batch sizing, exact row
    /// sums, or selective `LIMIT` enforcement fail.
    #[tokio::test]
    async fn vortex_execution_batch_65k_consistent_across_initial_follower_and_rebind() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;

        const PARTIAL_TAIL: usize = 1_234;
        const TOTAL_ROWS: usize = VORTEX_EXECUTION_BATCH_ROWS + PARTIAL_TAIL;
        let ids: Vec<i64> = (0..i64::try_from(TOTAL_ROWS).expect("rows fit i64")).collect();
        let expected_sum: i64 = ids.iter().sum();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
        ]));
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
                .expect("65k batch fixture");
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let size = file.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/batch_65k.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file.into())
            .await
            .expect("put vortex file");

        let initial_source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            *FIXTURE_TENANT,
            &schema,
            true,
            Some(1),
        );
        let base_vx = initial_source
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();
        let follower_source =
            bind_warehouse_source_with_options(&base_vx, &warehouse, *FIXTURE_TENANT, true);
        let rebound_source: Arc<dyn FileSource> =
            bind_warehouse_vortex_source_fresh(&base_vx, &warehouse, *FIXTURE_TENANT, true);

        let ctx = datafusion::prelude::SessionContext::new_with_config(
            datafusion::prelude::SessionConfig::new().with_batch_size(VORTEX_EXECUTION_BATCH_ROWS),
        );
        for (label, source) in [
            ("initial", initial_source),
            ("follower", follower_source),
            ("rebind", rebound_source),
        ] {
            let config =
                FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source))
                    .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                        path.to_string(),
                        size,
                    )]))
                    .build();

            // 1. Direct FileOpener path (used by fused aggregate scans) respects the source's
            //    own 65,536-row batch size without relying on SessionConfig.
            let opener = source
                .create_file_opener(Arc::clone(warehouse.storage().objects()), &config, 0)
                .unwrap_or_else(|e| panic!("{label} create_file_opener failed: {e}"));
            let mut direct_stream = opener
                .open(PartitionedFile::new(path.to_string(), size))
                .unwrap_or_else(|e| panic!("{label} open failed: {e}"))
                .await
                .unwrap_or_else(|e| panic!("{label} open future failed: {e}"));
            let mut direct_batches: Vec<RecordBatch> = Vec::new();
            while let Some(item) = direct_stream.next().await {
                direct_batches
                    .push(item.unwrap_or_else(|e| panic!("{label} direct stream failed: {e}")));
            }
            let direct_counts: Vec<usize> =
                direct_batches.iter().map(RecordBatch::num_rows).collect();
            assert_eq!(
                direct_counts,
                vec![VORTEX_EXECUTION_BATCH_ROWS, PARTIAL_TAIL],
                "{label}: direct opener must emit aligned 65,536-row batch + final partial batch"
            );

            // 2. DataSourceExec path with 65K session config preserves exact rows and sum.
            let exec = DataSourceExec::from_data_source(config);
            let batches = datafusion::physical_plan::collect(exec, ctx.task_ctx())
                .await
                .unwrap_or_else(|e| panic!("{label} scan failed: {e}"));
            let row_counts: Vec<usize> = batches.iter().map(RecordBatch::num_rows).collect();
            assert_eq!(
                row_counts.iter().sum::<usize>(),
                TOTAL_ROWS,
                "{label}: exact total row count"
            );
            assert!(
                row_counts.contains(&VORTEX_EXECUTION_BATCH_ROWS),
                "{label}: expected a 65,536-row batch, got {row_counts:?}"
            );
            assert!(
                row_counts.contains(&PARTIAL_TAIL),
                "{label}: expected final partial batch of {PARTIAL_TAIL} rows, got {row_counts:?}"
            );
            let actual_sum: i64 = batches
                .iter()
                .flat_map(|b| {
                    b.column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("id column")
                        .values()
                        .iter()
                        .copied()
                })
                .sum();
            assert_eq!(actual_sum, expected_sum, "{label}: exact row values");
        }

        // Verify selective LIMIT scheduling still stops cleanly at the requested limit.
        let limit_source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            *FIXTURE_TENANT,
            &schema,
            true,
            Some(1),
        );
        let limit_config =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), limit_source)
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .with_limit(Some(10))
                .build();
        let limit_exec = DataSourceExec::from_data_source(limit_config);
        let limit_batches = datafusion::physical_plan::collect(limit_exec, ctx.task_ctx())
            .await
            .expect("limit scan");
        let limit_rows: usize = limit_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(limit_rows, 10, "selective LIMIT scan must emit exact limit");
    }

    /// Verifies that:
    /// 1. A front-coded dictionary containing SQL `NULL` entries is admitted to
    ///    `ImmutableFileCache` as a [`NullableFlatDict`] (0 legacy fallbacks)
    ///    and reused on warm runs (0 re-decodes, exact NULL and `""`
    ///    preservation, and shared cached per-code `entry_hashes` with
    ///    `STR_NULL_HASH` for NULL slots).
    /// 2. Composite GROUP BY (`FixedPlusStr` and multi-string
    ///    `CompositeDictKeySchema`) with nullable dictionary string keys reuses
    ///    cached per-code hashes with exact DataFusion SQL parity and
    ///    `pool.reserved() == 0`.
    #[tokio::test]
    async fn nullable_dict_cache_reuses_decoded_dict_and_hashes() {
        use crate::oracle::fused::keys::strings::BYTE_HASHER_SEED;
        use crate::oracle::vortex_engine::german_str::STR_NULL_HASH;
        use crate::storage::file_cache::{
            extract_retained_flat_dict, extract_retained_flat_dict_any,
        };
        use crate::tables::fields::PARQUET_FIELD_ID;
        use datafusion::common::hash_utils::LocalByteHasher;
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        // --- Part 1: Direct FrontCodedDictCache nullable dictionary hit & hash reuse ---
        let pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let file_cache = Arc::new(ImmutableFileCache::new(16 * 1024 * 1024, None));
        let attempt = VortexAttemptContext::new();
        attempt.bind(
            Some(CancellationToken::new()),
            Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let dict_slices = Arc::new(RwLock::new(HashMap::new()));
        let cache = FrontCodedDictCache::new(Arc::clone(&file_cache), attempt, dict_slices);

        let long_prefix = "https://example.invalid/segment/prefix/".to_owned();
        let expected_entries: Vec<Option<String>> = (0..40_usize)
            .map(|i| match i {
                0 | 5 | 17 | 39 => None,
                2 => Some(String::new()),
                _ => Some(format!("{long_prefix}item_{i:03}")),
            })
            .collect();
        let expected_refs: Vec<Option<&str>> =
            expected_entries.iter().map(|opt| opt.as_deref()).collect();
        let session = vortex::session::VortexSession::empty();
        let mut exec_ctx = session.create_execution_ctx();
        let encoded = encode_front_coded_test_utf8(&expected_refs);
        let encoded_vbv = encoded
            .execute::<VarBinViewArray>(&mut exec_ctx)
            .expect("encoded vbv");
        let seg_identity = SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_bytes([0xAB; 32]),
            segment_id: 77,
        };
        let path_hash = path_hash_of("nullable-front-coded-test.vortex");
        let tagged_views = SegmentExternalOwner::tag_buffer(
            encoded_vbv.views_handle().to_host_sync(),
            seg_identity,
            path_hash,
        );
        let tagged_data: Arc<[BufferHandle]> = encoded_vbv
            .data_buffers()
            .iter()
            .map(|h| {
                BufferHandle::new_host(SegmentExternalOwner::tag_buffer(
                    h.to_host_sync(),
                    seg_identity,
                    path_hash,
                ))
            })
            .collect();
        let tagged_encoded = VarBinViewArray::new_handle(
            BufferHandle::new_host(tagged_views),
            tagged_data,
            encoded_vbv.dtype().clone(),
            encoded_vbv.validity().expect("validity").clone(),
        )
        .into_array();

        let decoded_cold = cache
            .decode_front_coded(tagged_encoded.clone(), &mut exec_ctx)
            .expect("cold decode nullable front-coded dict");
        let hot_after_cold = file_cache.dict_hot_path_stats();
        assert_eq!(
            hot_after_cold.flat_dict_builds, 1,
            "cold nullable dict must build exactly 1 cached NullableFlatDict"
        );
        assert_eq!(
            hot_after_cold.legacy_dict_fallbacks, 0,
            "nullable front-coded dict must not fall back to uncached legacy decode"
        );
        assert!(
            extract_retained_flat_dict(&decoded_cold).is_none(),
            "all-valid extractor must reject nullable FlatDict"
        );
        let retained_cold = extract_retained_flat_dict_any(&decoded_cold)
            .expect("nullable extractor must recover cached NullableFlatDict");
        assert!(retained_cold.has_nulls());
        assert_eq!(
            retained_cold.flat().empty_code,
            Some(2),
            "empty_code must identify valid empty string, never a NULL slot"
        );
        assert!(
            !retained_cold.flat().is_sorted,
            "nullable FlatDict must mark is_sorted=false"
        );
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let hashes_cold = retained_cold
            .entry_hashes()
            .expect("cached NullableFlatDict must expose cached entry_hashes");
        assert_eq!(hashes_cold.len(), expected_entries.len());
        let hashes_bytes = hashes_cold.len().saturating_mul(std::mem::size_of::<u64>());
        assert!(
            retained_cold.retained_bytes()
                >= retained_cold
                    .flat()
                    .retained_bytes()
                    .saturating_add(hashes_bytes),
            "NullableFlatDict retained_bytes ({}) must pre-admit entry_hashes ({hashes_bytes} B) + flat payload ({} B)",
            retained_cold.retained_bytes(),
            retained_cold.flat().retained_bytes(),
        );
        for (idx, expected) in expected_entries.iter().enumerate() {
            let code = u32::try_from(idx).expect("u32");
            match expected {
                None => {
                    assert!(!retained_cold.is_valid(code), "slot {idx} must be NULL");
                    assert_eq!(
                        retained_cold.get_bytes(code),
                        None,
                        "NULL slot {idx} must not dereference bytes"
                    );
                    assert_eq!(
                        hashes_cold[idx], STR_NULL_HASH,
                        "NULL slot {idx} must hash as STR_NULL_HASH"
                    );
                }
                Some(s) => {
                    assert!(retained_cold.is_valid(code), "slot {idx} must be valid");
                    assert_eq!(retained_cold.get_bytes(code), Some(s.as_bytes()));
                    assert_eq!(hashes_cold[idx], hasher.hash_bytes(s.as_bytes()));
                }
            }
        }

        // Warm hit: 0 re-decodes, exact same cached entry_hashes slice pointer.
        let decoded_warm = cache
            .decode_front_coded(tagged_encoded, &mut exec_ctx)
            .expect("warm decode nullable front-coded dict");
        let hot_after_warm = file_cache.dict_hot_path_stats();
        assert_eq!(
            hot_after_warm.flat_dict_builds, 1,
            "warm hit must not re-decode nullable dictionary"
        );
        assert_eq!(hot_after_warm.legacy_dict_fallbacks, 0);
        assert!(
            hot_after_warm.flat_dict_hits >= 1,
            "warm hit must increment flat_dict_hits"
        );
        let retained_warm = extract_retained_flat_dict_any(&decoded_warm)
            .expect("warm nullable extractor must recover cached NullableFlatDict");
        let hashes_warm = retained_warm
            .entry_hashes()
            .expect("warm hit must reuse cached entry_hashes");
        assert_eq!(
            hashes_cold.as_ptr(),
            hashes_warm.as_ptr(),
            "warm hit must reuse the exact cached per-code hash table"
        );

        drop(retained_warm);
        drop(retained_cold);
        drop(decoded_warm);
        drop(decoded_cold);
        drop(cache);
        drop(file_cache);
        assert_eq!(
            pool.reserved(),
            0,
            "pool reservation must settle to 0 after dropping cache and decoded views"
        );

        // --- Part 2: End-to-end composite GROUP BY (FixedPlusStr + multi-string) SQL parity ---
        let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
            Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id("id", DataType::Int64, false, 601),
            field_with_id("cat_a", DataType::Utf8, true, 602),
            field_with_id("cat_b", DataType::Utf8, true, 603),
            field_with_id("val", DataType::Int64, false, 604),
        ]));
        let make_batch = |offset: usize, len: usize| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(
                        (0..len)
                            .map(|i| i64::try_from((i + offset) % 7).expect("i64"))
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| match (i + offset) % 10 {
                                0 => None,
                                1 => Some(String::new()),
                                k => Some(format!(
                                    "https://service.invalid/alpha-long-prefix/cat-{k:02}"
                                )),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| match (i + offset) % 6 {
                                0 => None,
                                1 => Some(String::new()),
                                k => Some(format!(
                                    "https://service.invalid/beta-long-prefix/dept-{k:02}"
                                )),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(
                        (0..len)
                            .map(|i| i64::try_from((i + offset) % 100).expect("i64"))
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .expect("nullable composite batch")
        };

        let batches = vec![make_batch(0, 8_192), make_batch(8_192, 8_192)];
        let storage = storage_schema(&schema);
        let vx_session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_row_block_size(8_192)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(8_192)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(8_192),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&vx_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut dtype_opt = None;
        let mut v_batches = Vec::with_capacity(batches.len());
        for b in &batches {
            let arr = vx_session
                .arrow()
                .from_arrow_record_batch(b.clone(), &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = vx_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push batch");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-nullable-dict-composite-gb".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path_str = "warehouse/nullable-dict-composite-gb.vortex".to_owned();
        warehouse
            .storage()
            .objects()
            .put(
                &object_store::path::Path::from(path_str.as_str()),
                file_bytes.clone().into(),
            )
            .await
            .expect("put vortex file");
        let wh_file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache enabled");

        // Reference DataFusion MemTable over the exact same batches.
        let ref_ctx = datafusion::prelude::SessionContext::new();
        ref_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                        .expect("memtable"),
                ),
            )
            .expect("register ref table");

        let queries = [
            "SELECT id, cat_a, COUNT(*) AS cnt, SUM(val) AS s FROM t GROUP BY id, cat_a ORDER BY id, cat_a NULLS FIRST",
            "SELECT id, cat_a, COUNT(*) AS cnt FROM t GROUP BY id, cat_a ORDER BY id, cat_a NULLS FIRST",
            "SELECT id, cat_a, cat_b, COUNT(*) AS cnt, SUM(val) AS s FROM t GROUP BY id, cat_a, cat_b ORDER BY id, cat_a NULLS FIRST, cat_b NULLS FIRST",
        ];

        let mut cold_builds = None;
        for (q_idx, sql) in queries.iter().enumerate() {
            let expected = ref_ctx
                .sql(sql)
                .await
                .expect("ref sql")
                .collect()
                .await
                .expect("ref collect");
            let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                .expect("format expected")
                .to_string();

            for pass in 0..2 {
                let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
                let actual = run_front_coded_test_sql(
                    Arc::clone(&warehouse),
                    Arc::clone(&schema),
                    path_str.clone(),
                    file_bytes.len(),
                    (*sql).to_owned(),
                    Arc::clone(&q_pool),
                )
                .await;
                let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                    .expect("format actual")
                    .to_string();
                assert_eq!(
                    actual_str, expected_str,
                    "query {q_idx} pass {pass} must match DataFusion SQL exactly"
                );
                assert_eq!(
                    q_pool.reserved(),
                    0,
                    "query {q_idx} pass {pass} must settle pool.reserved() == 0"
                );
                let stats = wh_file_cache.dict_hot_path_stats();
                assert_eq!(
                    stats.legacy_dict_fallbacks, 0,
                    "query {q_idx} pass {pass} must have 0 legacy dictionary fallbacks"
                );
                if q_idx == 2 && pass == 0 {
                    cold_builds = Some(stats.flat_dict_builds);
                } else if q_idx == 2 && pass == 1 {
                    assert_eq!(
                        stats.flat_dict_builds,
                        cold_builds.expect("cold builds recorded"),
                        "warm composite GROUP BY must reuse cached dicts with 0 re-decodes"
                    );
                }
            }
        }
    }

    /// Verifies demand-specific front-coded dictionary length and emptiness
    /// decoding across multiple dictionaries (long `> 140`-byte shared prefixes,
    /// empty strings, NULLs, pure ASCII and multi-byte UTF-8, concurrent
    /// single-flight, forced memory-pool refusal) and end-to-end Q27-shaped
    /// `VortexAggregateExec` SQL queries (`octet_length`, `length`, `bit_length`,
    /// `<> ''`, `= ''`), asserting exact parity and zero full `FlatDict` string
    /// expansion.
    ///
    /// # Panics
    ///
    /// Panics if any length, emptiness, NULL, refusal, memory-accounting, or
    /// SQL parity assertion fails, or if full `FlatDict` expansion occurs.
    #[tokio::test]
    async fn front_coded_length_and_emptiness_skip_full_string_expansion() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use bytes::Bytes;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::array::{IntoArray as _, VortexSessionExecute as _};
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
        use vortex::layout::layouts::dict::FrontCodedDictCache as _;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        use crate::oracle::vortex_engine::dict_eval::SharedDictEvalRegistry;
        use crate::storage::file_cache::extract_retained_flat_dict_any;
        use crate::tables::fields::PARQUET_FIELD_ID;

        // --- Part 1: Direct FrontCodedDictCache length/emptiness decode (ASCII + UTF-8 + NULLs + refusal + single-flight) ---
        let session = oracle_vortex_session().fork();
        let mut exec_ctx = session.create_execution_ctx();

        let long_ascii_prefix = "https://cdn.example.invalid/assets/v2/region-us-east-1/tenant-shard-0042/bucket-alpha/long-shared-prefix-segment-exceeding-127-bytes/";
        assert!(long_ascii_prefix.len() > 130);
        let long_utf8_prefix = "https://cdn.example.invalid/assets/v2/café-über/日本語パス/long-shared-utf8-prefix-segment-exceeding-127-bytes-for-extended-header/";
        assert!(long_utf8_prefix.len() > 130);

        let mut ascii_entries: Vec<Option<String>> = Vec::with_capacity(256);
        let mut utf8_entries: Vec<Option<String>> = Vec::with_capacity(256);
        for i in 0..256_usize {
            let ascii_val = match i {
                0 => Some(String::new()),
                33 | 127 | 200 => None,
                _ => Some(format!("{long_ascii_prefix}page-{i:04}/item-{}", i % 17)),
            };
            let utf8_val = match i {
                0 => Some(String::new()),
                17 | 64 | 199 => None,
                k if k % 5 == 0 => Some(format!("{long_utf8_prefix}🚀-launch-{k:04}")),
                k if k % 3 == 0 => Some(format!("{long_utf8_prefix}日本語-{k:04}")),
                k => Some(format!("{long_utf8_prefix}café-{k:04}")),
            };
            ascii_entries.push(ascii_val);
            utf8_entries.push(utf8_val);
        }
        let ascii_refs: Vec<Option<&str>> = ascii_entries.iter().map(Option::as_deref).collect();
        let utf8_refs: Vec<Option<&str>> = utf8_entries.iter().map(Option::as_deref).collect();

        let ascii_fc = encode_front_coded_test_utf8(&ascii_refs);
        let utf8_fc = encode_front_coded_test_utf8(&utf8_refs);

        let obj_ascii = ObjectIdentity::from_path("tenant/l1-ascii.vortex", None);
        let obj_utf8 = ObjectIdentity::from_path("tenant/l1-utf8.vortex", None);
        let id_ascii = SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: obj_ascii,
            segment_id: 11,
        };
        let id_utf8 = SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: obj_utf8,
            segment_id: 12,
        };
        let tag_fc = |arr: vortex::array::ArrayRef,
                      seg_id: SegmentIdentity,
                      path_str: &str,
                      ctx: &mut vortex::array::ExecutionCtx| {
            let vbv = arr.execute::<VarBinViewArray>(ctx).expect("encoded vbv");
            let path_hash = path_hash_of(path_str);
            let tagged_views = SegmentExternalOwner::tag_buffer(
                vbv.views_handle().to_host_sync(),
                seg_id,
                path_hash,
            );
            let tagged_data: Arc<[BufferHandle]> = vbv
                .data_buffers()
                .iter()
                .map(|h| {
                    BufferHandle::new_host(SegmentExternalOwner::tag_buffer(
                        h.to_host_sync(),
                        seg_id,
                        path_hash,
                    ))
                })
                .collect();
            VarBinViewArray::new_handle(
                BufferHandle::new_host(tagged_views),
                tagged_data,
                vbv.dtype().clone(),
                vbv.validity().expect("validity").clone(),
            )
            .into_array()
        };
        let tagged_ascii = tag_fc(ascii_fc, id_ascii, "tenant/l1-ascii.vortex", &mut exec_ctx);
        let tagged_utf8 = tag_fc(utf8_fc, id_utf8, "tenant/l1-utf8.vortex", &mut exec_ctx);

        let pool = RecordingMemoryPool::new(32 * 1024 * 1024);
        let file_cache = Arc::new(ImmutableFileCache::new(4 * 1024 * 1024, None));
        let attempt = VortexAttemptContext::new();
        attempt.bind(None, Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
        attempt.bind_length_only_cols([
            (701, FrontCodedLengthDemand::ByteLengthsAndEmptiness),
            (702, FrontCodedLengthDemand::CharLengthsAndEmptiness),
        ]);
        let dict_slices = Arc::new(RwLock::new(HashMap::from([
            ((obj_ascii, 11), (701, 0)),
            ((obj_utf8, 12), (702, 0)),
        ])));
        let cache = Arc::new(FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            Arc::clone(&attempt),
            Arc::clone(&dict_slices),
        ));

        let decodes_before =
            FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        let decoded_ascii = cache
            .decode_front_coded(tagged_ascii.clone(), &mut exec_ctx)
            .expect("decode ASCII front-coded lengths");
        let decoded_utf8 = cache
            .decode_front_coded(tagged_utf8.clone(), &mut exec_ctx)
            .expect("decode UTF-8 front-coded lengths");
        let decodes_after =
            FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            decodes_after - decodes_before,
            2,
            "both length-only dictionaries must run demand-specific length decode"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            0,
            "length-only decode must perform zero full FlatDict string expansions"
        );
        assert!(
            extract_retained_flat_dict_any(&decoded_ascii).is_none()
                && extract_retained_flat_dict_any(&decoded_utf8).is_none(),
            "length-only decoded arrays must not carry expanded FlatDict payloads"
        );

        let ascii_lens = extract_front_coded_lengths(&decoded_ascii)
            .expect("ASCII array must expose CachedFrontCodedLengths");
        assert!(
            ascii_lens.is_ascii(),
            "pure ASCII dictionary must use zero-copy byte_lengths for char_lengths"
        );
        assert!(
            Arc::ptr_eq(ascii_lens.byte_lengths(), ascii_lens.char_lengths()),
            "ASCII char_lengths must share byte_lengths Arc zero-copy"
        );
        assert_eq!(ascii_lens.empty_code(), Some(0));
        assert_eq!(ascii_lens.empty_count(), 1);
        for (idx, expected) in ascii_refs.iter().enumerate() {
            match expected {
                None => {
                    assert!(
                        !ascii_lens
                            .validity()
                            .expect("nullable ASCII mask")
                            .value(idx),
                        "ASCII slot {idx} must be NULL"
                    );
                    assert_eq!(ascii_lens.byte_lengths()[idx], 0);
                    assert_eq!(ascii_lens.char_lengths()[idx], 0);
                }
                Some(s) => {
                    assert!(
                        ascii_lens
                            .validity()
                            .expect("nullable ASCII mask")
                            .value(idx),
                        "ASCII slot {idx} must be valid"
                    );
                    assert_eq!(ascii_lens.byte_lengths()[idx] as usize, s.len());
                    assert_eq!(ascii_lens.char_lengths()[idx] as usize, s.chars().count());
                }
            }
        }

        let utf8_lens = extract_front_coded_lengths(&decoded_utf8)
            .expect("UTF-8 array must expose CachedFrontCodedLengths");
        assert!(
            !utf8_lens.is_ascii(),
            "multi-byte UTF-8 dictionary must compute distinct char_lengths"
        );
        assert_eq!(utf8_lens.empty_code(), Some(0));
        assert_eq!(utf8_lens.empty_count(), 1);
        for (idx, expected) in utf8_refs.iter().enumerate() {
            match expected {
                None => {
                    assert!(
                        !utf8_lens
                            .validity()
                            .expect("nullable UTF-8 mask")
                            .value(idx),
                        "UTF-8 slot {idx} must be NULL"
                    );
                    assert_eq!(utf8_lens.byte_lengths()[idx], 0);
                    assert_eq!(utf8_lens.char_lengths()[idx], 0);
                }
                Some(s) => {
                    assert!(
                        utf8_lens
                            .validity()
                            .expect("nullable UTF-8 mask")
                            .value(idx),
                        "UTF-8 slot {idx} must be valid"
                    );
                    assert_eq!(utf8_lens.byte_lengths()[idx] as usize, s.len());
                    assert_eq!(utf8_lens.char_lengths()[idx] as usize, s.chars().count());
                }
            }
        }

        // Concurrent async calls for the same key hit lengths_cache with 0 extra decodes.
        let (r1, r2) = tokio::join!(
            cache.decode_front_coded_async(tagged_utf8.clone(), &session),
            cache.decode_front_coded_async(tagged_utf8.clone(), &session),
        );
        let r1 = r1.expect("async warm hit 1");
        let r2 = r2.expect("async warm hit 2");
        assert_eq!(
            FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            decodes_after,
            "warm async length-only calls must reuse cached lengths with 0 re-decodes"
        );
        assert!(Arc::ptr_eq(
            extract_front_coded_lengths(&r1)
                .expect("r1 lengths")
                .byte_lengths(),
            utf8_lens.byte_lengths(),
        ));
        assert!(Arc::ptr_eq(
            extract_front_coded_lengths(&r2)
                .expect("r2 lengths")
                .byte_lengths(),
            utf8_lens.byte_lengths(),
        ));

        // SharedDictEvalRegistry consumes CachedFrontCodedLengths zero-copy.
        let eval_pool: Arc<dyn MemoryPool> = RecordingMemoryPool::new(16 * 1024 * 1024);
        let shared_eval = SharedDictEvalRegistry::new(&eval_pool);
        let reg_bytes = shared_eval
            .get_or_compute_byte_lengths(&decoded_utf8, &mut exec_ctx)
            .expect("registry byte_lengths")
            .expect("some byte_lengths");
        let reg_chars = shared_eval
            .get_or_compute_char_lengths(&decoded_utf8, &mut exec_ctx)
            .expect("registry char_lengths")
            .expect("some char_lengths");
        assert!(Arc::ptr_eq(reg_bytes.lengths(), utf8_lens.byte_lengths()));
        assert!(Arc::ptr_eq(reg_chars.lengths(), utf8_lens.char_lengths()));

        drop(reg_bytes);
        drop(reg_chars);
        drop(shared_eval);
        assert_eq!(
            eval_pool.reserved(),
            0,
            "SharedDictEvalRegistry pool must settle to 0"
        );

        drop(r1);
        drop(r2);
        drop(ascii_lens);
        drop(utf8_lens);
        drop(decoded_ascii);
        drop(decoded_utf8);
        drop(cache);
        assert_eq!(
            pool.reserved(),
            0,
            "query pool must settle to 0 after dropping length-only cache and views"
        );

        // Forced memory-pool refusal: tiny pool refuses BEFORE allocating lengths, 0 FlatDict builds.
        let tight_pool = RecordingMemoryPool::new(64);
        let tight_attempt = VortexAttemptContext::new();
        tight_attempt.bind(None, Some(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>));
        tight_attempt
            .bind_length_only_cols([(701, FrontCodedLengthDemand::ByteLengthsAndEmptiness)]);
        let tight_cache = FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            tight_attempt,
            Arc::clone(&dict_slices),
        );
        let refusal = tight_cache.decode_front_coded(tagged_ascii, &mut exec_ctx);
        assert!(
            refusal.is_err(),
            "constrained memory pool must refuse front-coded length allocation"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "refused length decode must leak 0 bytes"
        );
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            0,
            "refused length decode must not trigger full FlatDict expansion"
        );

        // --- Part 2: End-to-end Q27-shaped VortexAggregateExec SQL parity over real front-coded files ---
        let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
            Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id("counter_id", DataType::Int64, false, 801),
            field_with_id("url_ascii", DataType::Utf8, true, 802),
            field_with_id("url_utf8", DataType::Utf8, true, 803),
        ]));
        let make_batch = |offset: usize, len: usize| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(
                        (0..len)
                            .map(|i| {
                                let g = (i + offset) % 12;
                                // Mix dense and sparse CounterIDs (> 131,072 span).
                                i64::try_from(g * 50_003 + 17).expect("i64")
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| match (i + offset) % 40 {
                                0 => None,
                                1 => Some(String::new()),
                                k => Some(format!("{long_ascii_prefix}k-{k:02}/v-{}", k % 7)),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        (0..len)
                            .map(|i| match (i + offset) % 40 {
                                0 => None,
                                1 => Some(String::new()),
                                k if k % 4 == 0 => Some(format!("{long_utf8_prefix}🚀-{k:02}")),
                                k if k % 3 == 0 => Some(format!("{long_utf8_prefix}日本語-{k:02}")),
                                k => Some(format!("{long_utf8_prefix}café-{k:02}")),
                            })
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .expect("q27 batch")
        };

        let batches = vec![make_batch(0, 8_192), make_batch(8_192, 8_192)];
        let storage = storage_schema(&schema);
        let vx_session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_row_block_size(8_192)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(8_192)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(8_192),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&vx_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut dtype_opt = None;
        let mut v_batches = Vec::with_capacity(batches.len());
        for b in &batches {
            let arr = vx_session
                .arrow()
                .from_arrow_record_batch(b.clone(), &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = vx_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push batch");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-front-coded-length-only".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path_str = "warehouse/front-coded-length-only.vortex".to_owned();
        warehouse
            .storage()
            .objects()
            .put(
                &object_store::path::Path::from(path_str.as_str()),
                file_bytes.clone().into(),
            )
            .await
            .expect("put vortex file");
        let wh_file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache enabled");

        let ref_ctx = datafusion::prelude::SessionContext::new();
        ref_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                        .expect("memtable"),
                ),
            )
            .expect("register ref table");

        let zero_expansion_queries = [
            "SELECT counter_id, AVG(octet_length(url_ascii)) AS l, COUNT(*) AS c FROM t WHERE url_ascii <> '' GROUP BY counter_id ORDER BY counter_id",
            "SELECT counter_id, AVG(length(url_ascii)) AS l, COUNT(*) AS c FROM t WHERE url_ascii <> '' GROUP BY counter_id ORDER BY counter_id",
            "SELECT counter_id, AVG(length(url_utf8)) AS cl, COUNT(*) AS c FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id",
            "SELECT counter_id, AVG(octet_length(url_utf8)) AS bl, COUNT(*) AS c FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id",
            "SELECT counter_id, COUNT(*) AS c FROM t WHERE url_ascii = '' GROUP BY counter_id ORDER BY counter_id",
            "SELECT counter_id, SUM(bit_length(url_ascii)) AS bits FROM t GROUP BY counter_id ORDER BY counter_id",
        ];

        let sql_decodes_before =
            FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        for (q_idx, sql) in zero_expansion_queries.iter().enumerate() {
            let expected = ref_ctx
                .sql(sql)
                .await
                .expect("ref sql")
                .collect()
                .await
                .expect("ref collect");
            let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                .expect("format expected")
                .to_string();

            let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let actual = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path_str.clone(),
                file_bytes.len(),
                (*sql).to_owned(),
                Arc::clone(&q_pool),
            )
            .await;
            let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format actual")
                .to_string();
            assert_eq!(
                actual_str, expected_str,
                "length-only query {q_idx} must match DataFusion SQL exactly"
            );
            assert_eq!(
                q_pool.reserved(),
                0,
                "length-only query {q_idx} must settle pool.reserved() == 0"
            );
            let stats = wh_file_cache.dict_hot_path_stats();
            assert_eq!(
                stats.flat_dict_builds, 0,
                "length-only query {q_idx} must perform ZERO full FlatDict string expansions"
            );
            assert_eq!(
                stats.legacy_dict_fallbacks, 0,
                "length-only query {q_idx} must have 0 legacy dictionary fallbacks"
            );
        }
        let sql_decodes_after =
            FRONT_CODED_LENGTHS_DECODE_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            sql_decodes_after > sql_decodes_before,
            "Q27-shaped SQL queries must execute demand-specific front-coded length decoding"
        );

        // Mixed byte + character length query over non-ASCII UTF-8 must fall
        // back cleanly to full decode and produce exact SQL parity with 0 leaks.
        let mixed_sql = "SELECT counter_id, SUM(length(url_utf8)) AS cl, SUM(bit_length(url_utf8)) AS bits FROM t WHERE url_utf8 <> '' GROUP BY counter_id ORDER BY counter_id";
        let expected_mixed = ref_ctx
            .sql(mixed_sql)
            .await
            .expect("ref mixed sql")
            .collect()
            .await
            .expect("ref mixed collect");
        let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let actual_mixed = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            path_str,
            file_bytes.len(),
            mixed_sql.to_owned(),
            Arc::clone(&q_pool),
        )
        .await;
        assert_eq!(
            arrow::util::pretty::pretty_format_batches(&actual_mixed)
                .expect("format actual mixed")
                .to_string(),
            arrow::util::pretty::pretty_format_batches(&expected_mixed)
                .expect("format expected mixed")
                .to_string(),
            "mixed Unicode length + bit_length query must preserve exact SQL parity"
        );
        assert_eq!(
            q_pool.reserved(),
            0,
            "mixed Unicode length + bit_length query must settle pool.reserved() == 0"
        );
    }

    /// Deterministic realistic-scale Q27 test verifying that:
    /// 1. `SELECT counter_id, AVG(OCTET_LENGTH(url)), COUNT(*) FROM t WHERE url <> ''
    ///    GROUP BY counter_id HAVING COUNT(*) > 10 ORDER BY ... LIMIT 25` (and its
    ///    `LENGTH(url)` Unicode variant) matches DataFusion SQL exactly on a
    ///    front-coded dictionary `url` column with wide sparse `counter_id`,
    ///    empty strings, and `NULL`s;
    /// 2. `DictByteLengthKernel` / `DictCharLengthKernel` fire directly on
    ///    `Dict(codes, values)` even when `values.len() > codes.len()` (where
    ///    Vortex's built-in scalar-fn pushdown declines), with zero full
    ///    `FlatDict` string expansion (`flat_dict_builds == 0`) and
    ///    `pool.reserved() == 0`;
    /// 3. `pack_fixed_col_into_u128` and `resolve_{i64,u64,f64}_segment`
    ///    hoisted `ArrowFallback` slice fast paths match expected values for
    ///    both non-null and nullable primitive Arrow arrays.
    #[tokio::test]
    async fn q27_dict_length_lane_avoids_varbinview_expansion_and_u128_packing() {
        use arrow::array::{Float64Array, Int32Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use vortex::array::VortexSessionExecute as _;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        use crate::oracle::vortex_engine::key_layout::FixedKeyCol;
        use crate::oracle::vortex_engine::vector::{
            DecodedSegment, DictValuesCache, PackColMode, VortexColumn, pack_fixed_col_into_u128,
            resolve_f64_segment, resolve_i64_segment, resolve_u64_segment,
        };
        use crate::vortex::storage_schema;

        let schema = Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("url", DataType::Utf8, true),
        ]));

        // 2,400 distinct URLs (including ASCII, multi-byte UTF-8, and empty
        // string) so dictionary cardinality exceeds a 2,048-row batch slice
        // while still compressing cleanly as a front-coded dictionary.
        let mut dict_pool: Vec<Option<String>> = Vec::with_capacity(2_402);
        dict_pool.push(Some(String::new()));
        dict_pool.push(None);
        for d in 0..2_400usize {
            let url = if d.is_multiple_of(5) {
                format!("https://shop.example.com/caf\u{00e9}/item/{d:05}/slug-\u{2603}")
            } else {
                format!(
                    "https://news.example.com/2026/article/{d:05}/page-{}",
                    d % 17
                )
            };
            dict_pool.push(Some(url));
        }

        // 20 batches x 2,048 rows = 40,960 rows across 400 wide sparse
        // CounterIDs (spanning > 10M, well beyond dense u32 range).
        let mut batches = Vec::with_capacity(20);
        for b in 0..20usize {
            let mut cids = Vec::with_capacity(2_048);
            let mut urls = Vec::with_capacity(2_048);
            for r in 0..2_048usize {
                let g = b * 2_048 + r;
                let group = i32::try_from(g % 400).expect("group fits");
                cids.push(100_000 + group * 25_013);
                let url_idx = if g.is_multiple_of(13) {
                    0 // empty string ""
                } else if g.is_multiple_of(19) {
                    1 // NULL
                } else {
                    2 + ((g * 37 + b * 13) % 2_400)
                };
                urls.push(dict_pool[url_idx].as_deref());
            }
            batches.push(
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int32Array::from(cids)),
                        Arc::new(StringArray::from(urls)),
                    ],
                )
                .expect("q27 batch"),
            );
        }

        let vx_session = oracle_vortex_session();
        let storage = storage_schema(&schema);
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_row_block_size(2_048)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(2_048)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 8_192,
                },
                probe_len: 8_192,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(40_960),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&vx_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut dtype_opt = None;
        let mut v_batches = Vec::with_capacity(batches.len());
        for b in &batches {
            let arr = vx_session
                .arrow()
                .from_arrow_record_batch(b.clone(), &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = vx_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push batch");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-q27-dict-length-lane".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path_str = "warehouse/q27-dict-length-lane.vortex".to_owned();
        warehouse
            .storage()
            .objects()
            .put(
                &object_store::path::Path::from(path_str.as_str()),
                file_bytes.clone().into(),
            )
            .await
            .expect("put vortex file");
        let wh_file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache enabled");

        let ref_ctx = datafusion::prelude::SessionContext::new();
        ref_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                        .expect("memtable"),
                ),
            )
            .expect("register ref table");

        let queries = [
            "SELECT counter_id, AVG(OCTET_LENGTH(url)) AS l, COUNT(*) AS c \
             FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 10 \
             ORDER BY l DESC, counter_id ASC LIMIT 25",
            "SELECT counter_id, AVG(LENGTH(url)) AS l, COUNT(*) AS c \
             FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 10 \
             ORDER BY l DESC, counter_id ASC LIMIT 25",
        ];

        for (q_idx, sql) in queries.iter().enumerate() {
            let expected = ref_ctx
                .sql(sql)
                .await
                .expect("ref sql")
                .collect()
                .await
                .expect("ref collect");
            let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                .expect("format expected")
                .to_string();

            let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let actual = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path_str.clone(),
                file_bytes.len(),
                (*sql).to_owned(),
                Arc::clone(&q_pool),
            )
            .await;
            let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format actual")
                .to_string();
            assert_eq!(
                actual_str, expected_str,
                "Q27 query {q_idx} must match DataFusion SQL exactly"
            );
            assert_eq!(
                q_pool.reserved(),
                0,
                "Q27 query {q_idx} must settle pool.reserved() == 0"
            );
            let stats = wh_file_cache.dict_hot_path_stats();
            assert_eq!(
                stats.flat_dict_builds, 0,
                "Q27 query {q_idx} must perform ZERO full FlatDict string expansions"
            );
            assert_eq!(
                stats.legacy_dict_fallbacks, 0,
                "Q27 query {q_idx} must have 0 legacy dictionary fallbacks"
            );
        }

        // Verify DictByteLengthKernel and DictCharLengthKernel fire directly
        // on `oracle_vortex_session()` when `values.len() > codes.len()`
        // (the ClickBench Q27 regime where Vortex's built-in scalar-fn
        // dictionary pushdown declines).
        {
            use vortex::array::IntoArray as _;
            use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
            use vortex::array::validity::Validity;
            use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};

            let mut exec_ctx = vx_session.create_execution_ctx();
            let values_vec: Vec<Option<&str>> = dict_pool.iter().map(Option::as_deref).collect();
            let values_arr = VarBinViewArray::from_iter_nullable_str(values_vec).into_array();
            // 512 codes < 2,402 dictionary values -> values.len() > codes.len().
            let codes_vec: Vec<u32> = (0..512u32)
                .map(|r| (r * 17) % u32::try_from(dict_pool.len()).expect("fits"))
                .collect();
            let codes_arr = PrimitiveArray::new(
                vortex::buffer::Buffer::from(codes_vec.clone()),
                Validity::from_iter((0..512usize).map(|r| !r.is_multiple_of(31))),
            )
            .into_array();
            let dict_arr = DictArray::try_new(codes_arr, values_arr)
                .expect("dict array")
                .into_array();

            let hits_before = dict_length_kernel_hits();
            let bl_prim = dict_arr
                .clone()
                .apply(&byte_length(root()))
                .expect("apply byte_length")
                .execute::<PrimitiveArray>(&mut exec_ctx)
                .expect("execute byte_length");
            let cl_prim = dict_arr
                .clone()
                .apply(&char_length(root()))
                .expect("apply char_length")
                .execute::<PrimitiveArray>(&mut exec_ctx)
                .expect("execute char_length");
            let hits_after = dict_length_kernel_hits();
            assert!(
                hits_after >= hits_before + 2,
                "DictByteLengthKernel and DictCharLengthKernel must both fire when values.len() > codes.len()"
            );

            let bl_mask = bl_prim
                .validity()
                .expect("bl validity")
                .execute_mask(512, &mut exec_ctx)
                .expect("bl mask");
            let cl_mask = cl_prim
                .validity()
                .expect("cl validity")
                .execute_mask(512, &mut exec_ctx)
                .expect("cl mask");
            let bl_slice = bl_prim.as_slice::<u64>();
            let cl_slice = cl_prim.as_slice::<u64>();
            for (r, &code) in codes_vec.iter().enumerate() {
                let code_valid = !r.is_multiple_of(31);
                let expected = if code_valid {
                    dict_pool[code as usize].as_deref()
                } else {
                    None
                };
                match expected {
                    None => {
                        assert!(!bl_mask.value(r), "row {r} byte_length must be NULL");
                        assert!(!cl_mask.value(r), "row {r} char_length must be NULL");
                    }
                    Some(s) => {
                        assert!(bl_mask.value(r), "row {r} byte_length must be valid");
                        assert!(cl_mask.value(r), "row {r} char_length must be valid");
                        assert_eq!(bl_slice[r], s.len() as u64, "row {r} byte_length mismatch");
                        assert_eq!(
                            cl_slice[r],
                            s.chars().count() as u64,
                            "row {r} char_length mismatch"
                        );
                    }
                }
            }

            // Verify memory-pool admission, lifetime binding, and OOM rejection
            // for DictByteLengthKernel, DictCharLengthKernel, and VarBinByteLengthKernel.
            {
                use vortex::array::arrays::VarBinArray;

                let charged_pool = RecordingMemoryPool::new(1024 * 1024);
                let charged_attempt = Arc::new(VortexAttemptContext::new());
                charged_attempt.bind(
                    None,
                    Some(Arc::clone(&charged_pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let charged_session = vx_session
                    .fork()
                    .with_some(VortexAttemptSession(Arc::clone(&charged_attempt)));
                let mut charged_ctx = charged_session.create_execution_ctx();

                let charged_bl = dict_arr
                    .clone()
                    .apply(&byte_length(root()))
                    .expect("apply charged dict byte_length")
                    .execute::<PrimitiveArray>(&mut charged_ctx)
                    .expect("execute charged dict byte_length");
                assert!(
                    charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
                    "DictByteLengthKernel must retain reservation until output buffer drops"
                );
                let charged_bl_clone = charged_bl.clone();
                drop(charged_bl);
                assert!(
                    charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
                    "cloned DictByteLengthKernel output must keep reservation alive"
                );
                drop(charged_bl_clone);
                assert_eq!(
                    charged_pool.reserved(),
                    0,
                    "dropping last DictByteLengthKernel output must release reservation"
                );

                let charged_cl = dict_arr
                    .clone()
                    .apply(&char_length(root()))
                    .expect("apply charged dict char_length")
                    .execute::<PrimitiveArray>(&mut charged_ctx)
                    .expect("execute charged dict char_length");
                assert!(
                    charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
                    "DictCharLengthKernel must retain reservation until output buffer drops"
                );
                let charged_cl_clone = charged_cl.clone();
                drop(charged_cl);
                assert!(
                    charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
                    "cloned DictCharLengthKernel output must keep reservation alive"
                );
                drop(charged_cl_clone);
                assert_eq!(
                    charged_pool.reserved(),
                    0,
                    "dropping last DictCharLengthKernel output must release reservation"
                );

                let vb_vals: Vec<Option<String>> = (0..256usize)
                    .map(|i| (!i.is_multiple_of(11)).then(|| format!("val-{i:04}")))
                    .collect();
                let vb_arr = VarBinArray::from_nullable_strs(
                    vb_vals.iter().map(Option::as_deref).collect::<Vec<_>>(),
                )
                .into_array();
                let charged_vb = vb_arr
                    .clone()
                    .apply(&byte_length(root()))
                    .expect("apply charged varbin byte_length")
                    .execute::<PrimitiveArray>(&mut charged_ctx)
                    .expect("execute charged varbin byte_length");
                assert!(
                    charged_pool.reserved() >= 256 * std::mem::size_of::<u64>(),
                    "VarBinByteLengthKernel must retain reservation until output buffer drops"
                );
                drop(charged_vb);
                assert_eq!(
                    charged_pool.reserved(),
                    0,
                    "dropping VarBinByteLengthKernel output must release reservation"
                );

                // Tight rejecting pool must fail both kernels cleanly with 0 leaked bytes.
                let tiny_pool = RecordingMemoryPool::new(128);
                let tiny_attempt = Arc::new(VortexAttemptContext::new());
                tiny_attempt.bind(
                    None,
                    Some(Arc::clone(&tiny_pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let tiny_session = vx_session
                    .fork()
                    .with_some(VortexAttemptSession(Arc::clone(&tiny_attempt)));
                let mut tiny_ctx = tiny_session.create_execution_ctx();

                let dict_bl_oom = dict_arr
                    .clone()
                    .apply(&byte_length(root()))
                    .expect("apply oom dict byte_length")
                    .execute::<PrimitiveArray>(&mut tiny_ctx);
                assert!(
                    dict_bl_oom.is_err(),
                    "DictByteLengthKernel must reject allocation exceeding query memory pool"
                );
                assert_eq!(
                    tiny_pool.reserved(),
                    0,
                    "DictByteLengthKernel OOM must leave pool.reserved() == 0"
                );

                let dict_cl_oom = dict_arr
                    .apply(&char_length(root()))
                    .expect("apply oom dict char_length")
                    .execute::<PrimitiveArray>(&mut tiny_ctx);
                assert!(
                    dict_cl_oom.is_err(),
                    "DictCharLengthKernel must reject allocation exceeding query memory pool"
                );
                assert_eq!(
                    tiny_pool.reserved(),
                    0,
                    "DictCharLengthKernel OOM must leave pool.reserved() == 0"
                );

                let vb_oom = vb_arr
                    .apply(&byte_length(root()))
                    .expect("apply oom varbin byte_length")
                    .execute::<PrimitiveArray>(&mut tiny_ctx);
                assert!(
                    vb_oom.is_err(),
                    "VarBinByteLengthKernel must reject allocation exceeding query memory pool"
                );
                assert_eq!(
                    tiny_pool.reserved(),
                    0,
                    "VarBinByteLengthKernel OOM must leave pool.reserved() == 0"
                );

                // FastLanes BitPacked dictionary codes on a pool large enough
                // for mask + output (8 * 512 + mask_bytes) but NOT large enough
                // for the FastLanes unpack scratch reservation must fail cleanly
                // with 0 leaked bytes, and succeed with exact parity on a
                // sufficient pool.
                let prim_codes = PrimitiveArray::new(
                    vortex::buffer::Buffer::from(codes_vec.clone()),
                    Validity::NonNullable,
                );
                let packed_codes = vortex::encodings::fastlanes::BitPackedData::encode(
                    &prim_codes.into_array(),
                    12,
                    &mut exec_ctx,
                )
                .expect("bitpack codes")
                .into_array();
                let packed_dict = DictArray::try_new(
                    packed_codes,
                    VarBinViewArray::from_iter_nullable_str(
                        dict_pool.iter().map(Option::as_deref).collect::<Vec<_>>(),
                    )
                    .into_array(),
                )
                .expect("packed dict")
                .into_array();

                // Budget fits mask + 8 * 512 output (~4.5 KiB) but not the
                // >= 4 KiB FastLanes unpack scratch reservation on top.
                let tight_unpack_pool = RecordingMemoryPool::new(512 * 8 + 1024);
                let tight_unpack_attempt = Arc::new(VortexAttemptContext::new());
                tight_unpack_attempt.bind(
                    None,
                    Some(Arc::clone(&tight_unpack_pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let tight_unpack_session = vx_session
                    .fork()
                    .with_some(VortexAttemptSession(Arc::clone(&tight_unpack_attempt)));
                let mut tight_unpack_ctx = tight_unpack_session.create_execution_ctx();
                let packed_oom = packed_dict
                    .clone()
                    .apply(&byte_length(root()))
                    .expect("apply packed dict byte_length")
                    .execute::<PrimitiveArray>(&mut tight_unpack_ctx);
                assert!(
                    packed_oom.is_err(),
                    "DictByteLengthKernel must reject FastLanes unpack scratch exceeding pool"
                );
                assert_eq!(
                    tight_unpack_pool.reserved(),
                    0,
                    "FastLanes unpack scratch OOM must leave pool.reserved() == 0"
                );

                let packed_ok = packed_dict
                    .apply(&byte_length(root()))
                    .expect("apply packed dict byte_length charged")
                    .execute::<PrimitiveArray>(&mut charged_ctx)
                    .expect("execute packed dict byte_length charged");
                assert!(
                    charged_pool.reserved() >= 512 * std::mem::size_of::<u64>(),
                    "packed DictByteLengthKernel must retain output reservation"
                );
                drop(packed_ok);
                assert_eq!(
                    charged_pool.reserved(),
                    0,
                    "dropping packed DictByteLengthKernel output must settle pool.reserved() == 0"
                );
            }
        }

        // Direct parity check for hoisted ArrowFallback fast paths in
        // `pack_fixed_col_into_u128` and `resolve_{i64,u64,f64}_segment`.
        let mut exec_ctx = vx_session.create_execution_ctx();
        let mut dict_cache = DictValuesCache::default();
        let i32_arr: arrow::array::ArrayRef = Arc::new(Int32Array::from(vec![
            Some(-7),
            None,
            Some(42),
            Some(1_000_003),
        ]));
        let i64_arr: arrow::array::ArrayRef = Arc::new(Int64Array::from(vec![10, 20, 30, 40]));
        let f64_arr: arrow::array::ArrayRef = Arc::new(Float64Array::from(vec![
            Some(1.5),
            None,
            Some(3.25),
            Some(4.0),
        ]));
        let seg = DecodedSegment {
            len: 3,
            columns: vec![
                VortexColumn::ArrowFallback {
                    array: Arc::clone(&i32_arr),
                    offset: 1,
                    len: 3,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::clone(&i64_arr),
                    offset: 1,
                    len: 3,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::clone(&f64_arr),
                    offset: 1,
                    len: 3,
                },
            ],
        };
        let key_col = FixedKeyCol {
            proj_col: 0,
            data_type: DataType::Int32,
            nullable: true,
            bit_offset: 0,
            bit_width: 32,
            null_bit: None,
        };
        let mut packed = Vec::new();
        let mut valid = Vec::new();
        let has_nulls = pack_fixed_col_into_u128(
            &seg,
            &key_col,
            PackColMode {
                is_first: true,
                canonicalize_floats: true,
            },
            &mut dict_cache,
            &mut exec_ctx,
            &mut packed,
            Some(&mut valid),
        )
        .expect("pack arrow i32");
        assert!(has_nulls);
        assert_eq!(packed, vec![0u128, 42u128, 1_000_003u128]);
        assert_eq!(valid, vec![0u8, 1, 1]);

        let mut i64_vals = Vec::new();
        let i64_nulls = resolve_i64_segment(
            &seg.columns[0],
            3,
            &mut dict_cache,
            &mut exec_ctx,
            &mut i64_vals,
            &mut valid,
        )
        .expect("resolve arrow i32");
        assert!(i64_nulls);
        assert_eq!(i64_vals, vec![0, 42, 1_000_003]);
        assert_eq!(valid, vec![0, 1, 1]);

        let mut u64_vals = Vec::new();
        let u64_nulls = resolve_u64_segment(
            &seg.columns[1],
            3,
            &mut dict_cache,
            &mut exec_ctx,
            &mut u64_vals,
            &mut valid,
        )
        .expect("resolve arrow i64 as u64");
        assert!(!u64_nulls);
        assert_eq!(u64_vals, vec![20, 30, 40]);

        let mut f64_vals = Vec::new();
        let f64_nulls = resolve_f64_segment(
            &seg.columns[2],
            3,
            &mut dict_cache,
            &mut exec_ctx,
            &mut f64_vals,
            &mut valid,
        )
        .expect("resolve arrow f64");
        assert!(f64_nulls);
        assert_eq!(f64_vals, vec![0.0, 3.25, 4.0]);
        assert_eq!(valid, vec![0, 1, 1]);
    }

    /// Verifies that:
    /// 1. `DictByteLengthKernel` and `DictCharLengthKernel` return
    ///    dictionary-encoded `DictArray(codes, Primitive(U64))` with exact
    ///    nullability across all four `(codes, values)` nullability
    ///    combinations, FastLanes `BitPacked` codes, and O(1) cached
    ///    `CachedFrontCodedLengths` reuse across segments, with `pool.reserved() == 0`
    ///    on both success and tight-pool OOM.
    /// 2. End-to-end Q27 SQL (`AVG(OCTET_LENGTH(url))` and `AVG(LENGTH(url))`)
    ///    with NULLs and multi-byte UTF-8 matches DataFusion exactly with
    ///    `pool.reserved() == 0`.
    /// 3. `ingest_fixed_plus_str_flat_dict_count_only` preserves exact Q16
    ///    parity under independent destination-stream RLE (`main` vs `es`) in
    ///    both L2 and scattered modes with interleaved empty strings, non-empty
    ///    strings, and NULLs, settling `pool.reserved() == 0` on success and OOM.
    ///
    /// # Panics
    ///
    /// Panics if any test fixture setup, SQL execution, memory-pool accounting,
    /// or parity assertion fails.
    #[tokio::test]
    async fn dict_length_kernel_returns_dict_array_and_composite_independent_rle_parity() {
        use arrow::array::{Int32Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::error::DataFusionError;
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::dict::DictArraySlotsExt as _;
        use vortex::array::arrays::{Dict, DictArray, Primitive, PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability, PType};
        use vortex::array::validity::Validity;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::expr::{ArrayExprExt as _, byte_length, char_length, root};
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        use crate::vortex::storage_schema;

        let vx_session = oracle_vortex_session();
        let dict_entries: Vec<Option<String>> = (0..2_400usize)
            .map(|i| match i {
                0 => Some(String::new()),
                1 => None,
                _ if i % 7 == 0 => Some(format!("https://ex.io/café/日本語/{i:04}")),
                _ => Some(format!("https://example.org/p/{i:04}/item")),
            })
            .collect();
        let non_null_entries: Vec<String> = (0..2_400usize)
            .map(|i| {
                if i == 0 {
                    String::new()
                } else if i % 7 == 0 {
                    format!("https://ex.io/café/日本語/{i:04}")
                } else {
                    format!("https://example.org/p/{i:04}/item")
                }
            })
            .collect();

        // 1,024 codes over 2,400 values: values.len() > codes.len() (so Vortex's
        // built-in pushdown declines and DictByteLengthKernel / DictCharLengthKernel
        // fire), while dict_len <= codes.len() * 4 (so both kernels return DictArray).
        let num_rows = 1_024usize;
        let codes_vec: Vec<u32> = (0..num_rows)
            .map(|r| u32::try_from((r * 29 + 3) % dict_entries.len()).expect("code fits"))
            .collect();

        let charged_pool = RecordingMemoryPool::new(4 * 1024 * 1024);
        let charged_attempt = Arc::new(VortexAttemptContext::new());
        charged_attempt.bind(
            None,
            Some(Arc::clone(&charged_pool)
                as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        );
        let charged_session = vx_session
            .fork()
            .with_some(VortexAttemptSession(Arc::clone(&charged_attempt)));
        let mut charged_ctx = charged_session.create_execution_ctx();

        // Test all 4 combinations of (codes_nullable, values_nullable), plus BitPacked codes.
        for &(codes_nullable, values_nullable, bitpack_codes) in &[
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, true, true),
        ] {
            let base_codes = PrimitiveArray::new(
                vortex::buffer::Buffer::from(codes_vec.clone()),
                if codes_nullable {
                    Validity::from_iter((0..num_rows).map(|r| !r.is_multiple_of(37)))
                } else {
                    Validity::NonNullable
                },
            )
            .into_array();
            let codes_arr = if bitpack_codes {
                vortex::encodings::fastlanes::BitPackedData::encode(
                    &base_codes,
                    12,
                    &mut charged_ctx,
                )
                .expect("bitpack codes")
                .into_array()
            } else {
                base_codes
            };
            let values_arr = if values_nullable {
                VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(Option::as_deref))
                    .into_array()
            } else {
                VarBinViewArray::from_iter_str(non_null_entries.iter().map(String::as_str))
                    .into_array()
            };
            let dict_arr = DictArray::try_new(codes_arr, values_arr)
                .expect("dict array")
                .into_array();

            let expected_nullability = if codes_nullable || values_nullable {
                Nullability::Nullable
            } else {
                Nullability::NonNullable
            };

            let hits_before = dict_length_kernel_hits();
            let bl_arr = dict_arr
                .clone()
                .apply(&byte_length(root()))
                .expect("apply byte_length")
                .execute::<vortex::array::ArrayRef>(&mut charged_ctx)
                .expect("execute byte_length");
            assert!(
                bl_arr.as_opt::<Dict>().is_some(),
                "DictByteLengthKernel must return DictArray (codes_null={codes_nullable}, vals_null={values_nullable}, bp={bitpack_codes})"
            );
            assert_eq!(
                bl_arr.dtype(),
                &DType::Primitive(PType::U64, expected_nullability),
                "DictByteLengthKernel dtype/nullability mismatch"
            );
            let bl_dict = bl_arr.as_opt::<Dict>().expect("bl dict");
            assert!(
                bl_dict.values().as_opt::<Primitive>().is_some(),
                "DictByteLengthKernel values must be Primitive(U64)"
            );
            assert_eq!(bl_dict.values().len(), dict_entries.len());
            assert!(
                charged_pool.reserved() >= dict_entries.len() * std::mem::size_of::<u64>(),
                "DictByteLengthKernel must retain dictionary-sized reservation"
            );

            let cl_arr = dict_arr
                .apply(&char_length(root()))
                .expect("apply char_length")
                .execute::<vortex::array::ArrayRef>(&mut charged_ctx)
                .expect("execute char_length");
            assert!(
                cl_arr.as_opt::<Dict>().is_some(),
                "DictCharLengthKernel must return DictArray"
            );
            assert_eq!(
                cl_arr.dtype(),
                &DType::Primitive(PType::U64, expected_nullability),
                "DictCharLengthKernel dtype/nullability mismatch"
            );
            assert!(
                dict_length_kernel_hits() >= hits_before + 2,
                "DictByteLengthKernel and DictCharLengthKernel must both fire"
            );

            // Verify exact row-by-row values and nullability parity.
            let bl_prim = bl_arr
                .clone()
                .execute::<PrimitiveArray>(&mut charged_ctx)
                .expect("canon bl");
            let cl_prim = cl_arr
                .clone()
                .execute::<PrimitiveArray>(&mut charged_ctx)
                .expect("canon cl");
            let bl_mask = bl_prim
                .validity()
                .expect("bl validity")
                .execute_mask(num_rows, &mut charged_ctx)
                .expect("bl mask");
            let cl_mask = cl_prim
                .validity()
                .expect("cl validity")
                .execute_mask(num_rows, &mut charged_ctx)
                .expect("cl mask");
            let bl_slice = bl_prim.as_slice::<u64>();
            let cl_slice = cl_prim.as_slice::<u64>();
            for (r, &code) in codes_vec.iter().enumerate() {
                let code_ok = !codes_nullable || !r.is_multiple_of(37);
                let expected = if !code_ok {
                    None
                } else if values_nullable {
                    dict_entries[code as usize].as_deref()
                } else {
                    Some(non_null_entries[code as usize].as_str())
                };
                match expected {
                    None => {
                        assert!(!bl_mask.value(r), "row {r} byte_length must be NULL");
                        assert!(!cl_mask.value(r), "row {r} char_length must be NULL");
                    }
                    Some(s) => {
                        assert!(bl_mask.value(r), "row {r} byte_length must be valid");
                        assert!(cl_mask.value(r), "row {r} char_length must be valid");
                        assert_eq!(bl_slice[r], s.len() as u64, "row {r} byte_length");
                        assert_eq!(cl_slice[r], s.chars().count() as u64, "row {r} char_length");
                    }
                }
            }

            drop(bl_prim);
            drop(cl_prim);
            drop(bl_arr);
            drop(cl_arr);
            assert_eq!(
                charged_pool.reserved(),
                0,
                "pool.reserved() must return to 0 after dropping DictArray length outputs"
            );
        }

        // Tight-pool OOM on DictArray return path must fail cleanly with 0 leaked bytes.
        {
            let tiny_pool = RecordingMemoryPool::new(512);
            let tiny_attempt = Arc::new(VortexAttemptContext::new());
            tiny_attempt.bind(
                None,
                Some(Arc::clone(&tiny_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let tiny_session = vx_session
                .fork()
                .with_some(VortexAttemptSession(Arc::clone(&tiny_attempt)));
            let mut tiny_ctx = tiny_session.create_execution_ctx();
            let codes_arr = PrimitiveArray::new(
                vortex::buffer::Buffer::from(codes_vec.clone()),
                Validity::NonNullable,
            )
            .into_array();
            let values_arr =
                VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(Option::as_deref))
                    .into_array();
            let dict_arr = DictArray::try_new(codes_arr, values_arr)
                .expect("oom dict")
                .into_array();

            assert!(
                dict_arr
                    .clone()
                    .apply(&byte_length(root()))
                    .expect("apply oom bl")
                    .execute::<vortex::array::ArrayRef>(&mut tiny_ctx)
                    .is_err(),
                "DictByteLengthKernel DictArray path must reject tight pool"
            );
            assert_eq!(tiny_pool.reserved(), 0, "bl OOM must leak 0 bytes");

            assert!(
                dict_arr
                    .apply(&char_length(root()))
                    .expect("apply oom cl")
                    .execute::<vortex::array::ArrayRef>(&mut tiny_ctx)
                    .is_err(),
                "DictCharLengthKernel DictArray path must reject tight pool"
            );
            assert_eq!(tiny_pool.reserved(), 0, "cl OOM must leak 0 bytes");
        }

        // Concurrent 2-reader tight-pool test on CachedFrontCodedLengths::get_or_build_u64_values:
        // pool budget fits only ONE u64 dictionary buffer (not two), proving cold-path
        // initialization is serialized and concurrent readers share the single reservation.
        {
            let dict_len = 2_048usize;
            let byte_lens: Arc<[u32]> = Arc::from(
                (0..dict_len)
                    .map(|i| u32::try_from(4 + (i % 64)).expect("len fits"))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            let cached_fc = Arc::new(CachedFrontCodedLengths {
                byte_lengths: byte_lens,
                char_lengths: None,
                validity: None,
                empty_code: None,
                empty_count: 0,
                byte_lengths_u64: std::sync::OnceLock::new(),
                char_lengths_u64: std::sync::OnceLock::new(),
                u64_init_lock: std::sync::Mutex::new(()),
                _reservation: None,
            });
            // Budget fits 1x (2_048 * 8 = 16,384 B) but strictly < 2x (32,768 B).
            let single_buf_pool = RecordingMemoryPool::new(dict_len * std::mem::size_of::<u64>());
            let single_attempt = Arc::new(VortexAttemptContext::new());
            single_attempt.bind(
                None,
                Some(Arc::clone(&single_buf_pool)
                    as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mut handles = Vec::with_capacity(2);
            for _ in 0..2 {
                let fc = Arc::clone(&cached_fc);
                let att = Arc::clone(&single_attempt);
                let bar = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    bar.wait();
                    fc.get_or_build_u64_values(DictLengthKind::Byte, false, Some(att.as_ref()))
                        .expect("serialized concurrent init must not double-reserve or OOM")
                }));
            }
            let out_a = handles.remove(0).join().expect("reader 1");
            let out_b = handles.remove(0).join().expect("reader 2");
            assert_eq!(out_a.len(), dict_len);
            assert_eq!(out_b.len(), dict_len);
            assert_eq!(
                single_buf_pool.reserved(),
                dict_len * std::mem::size_of::<u64>(),
                "concurrent readers must charge exactly one u64 buffer reservation"
            );
            drop(out_a);
            drop(out_b);
            drop(cached_fc);
            assert_eq!(
                single_buf_pool.reserved(),
                0,
                "dropping cached front-coded lengths and outputs must release reservation to 0"
            );
        }

        // End-to-end Q27 SQL parity over front-coded Vortex file (verifying O(1)
        // CachedFrontCodedLengths DictArray reuse across segments + 0 flat_dict_builds).
        {
            let schema = Arc::new(Schema::new(vec![
                Field::new("counter_id", DataType::Int32, false),
                Field::new("url", DataType::Utf8, true),
            ]));
            let mut batches = Vec::with_capacity(8);
            for b in 0..8usize {
                let mut cids = Vec::with_capacity(2_048);
                let mut urls = Vec::with_capacity(2_048);
                for r in 0..2_048usize {
                    let g = b * 2_048 + r;
                    cids.push(i32::try_from(100_000 + (g % 64) * 997).expect("cid"));
                    urls.push(dict_entries[(g * 31 + b) % dict_entries.len()].as_deref());
                }
                batches.push(
                    RecordBatch::try_new(
                        Arc::clone(&schema),
                        vec![
                            Arc::new(Int32Array::from(cids)),
                            Arc::new(StringArray::from(urls)),
                        ],
                    )
                    .expect("q27 batch"),
                );
            }
            let storage = storage_schema(&schema);
            let strategy = WriteStrategyBuilder::from_session(&vx_session)
                .with_row_block_size(2_048)
                .with_data_block_target_bytes(None)
                .with_segment_row_multiple(2_048)
                .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
                .with_dict_options(DictLayoutOptions {
                    constraints: DictLayoutConstraints {
                        max_bytes: 64 << 20,
                        max_len: 4_096,
                    },
                    probe_len: 4_096,
                    strings_only: true,
                    max_ndv_ratio: Some(0.65),
                    max_rows: Some(16_384),
                    sort_values: true,
                })
                .with_btrblocks_builder(
                    BtrBlocksCompressorBuilder::from_session(&vx_session)
                        .with_compact()
                        .exclude_zstd(),
                )
                .build();
            let mut dtype_opt = None;
            let mut v_batches = Vec::with_capacity(batches.len());
            for b in &batches {
                let arr = vx_session
                    .arrow()
                    .from_arrow_record_batch(b.clone(), &storage)
                    .expect("arrow to vortex");
                if dtype_opt.is_none() {
                    dtype_opt = Some(arr.dtype().clone());
                }
                v_batches.push(arr);
            }
            let mut sink = Vec::new();
            let mut writer = vx_session
                .write_options()
                .include_nested_statistics()
                .with_strategy(strategy)
                .writer(&mut sink, dtype_opt.expect("dtype"));
            for arr in v_batches {
                writer.push(arr).await.expect("push batch");
            }
            let seal = crate::vortex::VortexSeal::new(
                &schema,
                "test-dict-return-q27".to_owned(),
                *FIXTURE_TENANT,
                None,
            );
            let _ = writer
                .finish_with_metadata(seal.segments().expect("seal segments"))
                .await
                .expect("finish");
            let file_bytes = Bytes::from(sink);

            let dir = tempfile::tempdir().expect("tempdir");
            let log = Arc::new(ReadLog::default());
            let warehouse = logged_warehouse(dir.path(), &log);
            let path_str = "warehouse/dict-return-q27.vortex".to_owned();
            warehouse
                .storage()
                .objects()
                .put(
                    &object_store::path::Path::from(path_str.as_str()),
                    file_bytes.clone().into(),
                )
                .await
                .expect("put vortex file");
            let wh_file_cache = warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable_file_cache enabled");

            let ref_ctx = datafusion::prelude::SessionContext::new();
            ref_ctx
                .register_table(
                    "t",
                    Arc::new(
                        datafusion::datasource::MemTable::try_new(
                            Arc::clone(&schema),
                            vec![batches],
                        )
                        .expect("memtable"),
                    ),
                )
                .expect("register ref table");

            for sql in [
                "SELECT counter_id, AVG(OCTET_LENGTH(url)) AS l, COUNT(*) AS c \
                 FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
                 ORDER BY l DESC, counter_id ASC LIMIT 25",
                "SELECT counter_id, AVG(LENGTH(url)) AS l, COUNT(*) AS c \
                 FROM t WHERE url <> '' GROUP BY counter_id HAVING COUNT(*) > 5 \
                 ORDER BY l DESC, counter_id ASC LIMIT 25",
            ] {
                let expected = ref_ctx
                    .sql(sql)
                    .await
                    .expect("ref sql")
                    .collect()
                    .await
                    .expect("ref collect");
                let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                    .expect("format expected")
                    .to_string();
                let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
                let actual = run_front_coded_test_sql(
                    Arc::clone(&warehouse),
                    Arc::clone(&schema),
                    path_str.clone(),
                    file_bytes.len(),
                    sql.to_owned(),
                    Arc::clone(&q_pool),
                )
                .await;
                let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                    .expect("format actual")
                    .to_string();
                assert_eq!(actual_str, expected_str, "Q27 parity mismatch for {sql}");
                assert_eq!(q_pool.reserved(), 0, "Q27 must settle pool.reserved() == 0");
            }
            assert_eq!(
                wh_file_cache.dict_hot_path_stats().flat_dict_builds,
                0,
                "Q27 DictArray length path must perform 0 FlatDict string expansions"
            );
        }

        // Q16 independent destination-stream RLE parity on `ingest_fixed_plus_str_flat_dict_count_only`
        // across both L2-only and scattered modes with interleaved empty/non-empty/NULL rows.
        {
            let schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, false),
                Field::new("phrase", DataType::Utf8, true),
            ]));
            let phrases = ["alpha-query", "beta-search", "gamma-hit", "delta-café"];

            // Build L2-scale batch (interleaved empty + non-empty runs that stay in L2)
            // and scattered-scale batches (> 16,384 groups in both `main` and `es`).
            let build_q16_batches = |scattered: bool| -> Vec<RecordBatch> {
                let mut batches = Vec::new();
                let num_batches = if scattered { 2 } else { 1 };
                for b in 0..num_batches {
                    let mut uids = Vec::new();
                    let mut phs: Vec<Option<&str>> = Vec::new();

                    // Interleaved pattern: (U1, ""), (U2, "alpha"), (U1, ""), (U2, "alpha")
                    // specifically exercising independent `main` vs `es` RLE coalescing!
                    for rep in 0..200i64 {
                        let base_uid = 42_000 + (rep % 5);
                        for _ in 0..4 {
                            uids.push(base_uid);
                            phs.push(Some(""));
                            uids.push(base_uid + 10_000);
                            phs.push(if rep % 11 == 0 {
                                None
                            } else {
                                Some(phrases[usize::try_from(rep).expect("pos") % phrases.len()])
                            });
                        }
                    }

                    if scattered {
                        // Overflow both `main` and `es` past INGEST_L2_MAX_ENTRIES (16,384).
                        for g in 0..10_000i64 {
                            let global_g = i64::from(b) * 10_000 + g;
                            let main_uid = 1_000_000 + global_g * 997;
                            let es_uid = 500_000_000 + global_g * 1_009;
                            let p = if g % 19 == 0 {
                                None
                            } else {
                                Some(phrases[usize::try_from(g).expect("pos") % phrases.len()])
                            };
                            // Interleave es and main rows so each stream maintains its own run.
                            uids.push(es_uid);
                            phs.push(Some(""));
                            uids.push(main_uid);
                            phs.push(p);
                            uids.push(es_uid);
                            phs.push(Some(""));
                            uids.push(main_uid);
                            phs.push(p);
                        }
                    }

                    batches.push(
                        RecordBatch::try_new(
                            Arc::clone(&schema),
                            vec![
                                Arc::new(Int64Array::from(uids)),
                                Arc::new(StringArray::from(phs)),
                            ],
                        )
                        .expect("q16 batch"),
                    );
                }
                batches
            };

            let q16_sql = "SELECT user_id, phrase, COUNT(*) AS c \
                           FROM t GROUP BY user_id, phrase \
                           ORDER BY c DESC, user_id ASC, phrase ASC NULLS FIRST LIMIT 50";

            for scattered in [false, true] {
                let batches = build_q16_batches(scattered);
                let ref_ctx = datafusion::prelude::SessionContext::new();
                ref_ctx
                    .register_table(
                        "t",
                        Arc::new(
                            datafusion::datasource::MemTable::try_new(
                                Arc::clone(&schema),
                                vec![batches.clone()],
                            )
                            .expect("q16 ref memtable"),
                        ),
                    )
                    .expect("register q16 ref");
                let expected = ref_ctx
                    .sql(q16_sql)
                    .await
                    .expect("q16 ref sql")
                    .collect()
                    .await
                    .expect("q16 ref collect");
                let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
                    .expect("format q16 expected")
                    .to_string();

                let storage = storage_schema(&schema);
                let strategy = WriteStrategyBuilder::from_session(&vx_session)
                    .with_row_block_size(4_096)
                    .with_data_block_target_bytes(None)
                    .with_segment_row_multiple(4_096)
                    .with_flat_strategy(Arc::new(
                        FlatLayoutStrategy::default().with_zstd_wrap(true),
                    ))
                    .with_dict_options(DictLayoutOptions {
                        constraints: DictLayoutConstraints {
                            max_bytes: 64 << 20,
                            max_len: 4_096,
                        },
                        probe_len: 4_096,
                        strings_only: true,
                        max_ndv_ratio: Some(0.65),
                        max_rows: Some(128_000),
                        sort_values: true,
                    })
                    .with_btrblocks_builder(
                        BtrBlocksCompressorBuilder::from_session(&vx_session)
                            .with_compact()
                            .exclude_zstd(),
                    )
                    .build();
                let mut dtype_opt = None;
                let mut v_batches = Vec::with_capacity(batches.len());
                for b in &batches {
                    let arr = vx_session
                        .arrow()
                        .from_arrow_record_batch(b.clone(), &storage)
                        .expect("q16 arrow to vortex");
                    if dtype_opt.is_none() {
                        dtype_opt = Some(arr.dtype().clone());
                    }
                    v_batches.push(arr);
                }
                let mut sink = Vec::new();
                let mut writer = vx_session
                    .write_options()
                    .include_nested_statistics()
                    .with_strategy(strategy)
                    .writer(&mut sink, dtype_opt.expect("dtype"));
                for arr in v_batches {
                    writer.push(arr).await.expect("push q16 batch");
                }
                let seal = crate::vortex::VortexSeal::new(
                    &schema,
                    format!("test-q16-rle-{scattered}"),
                    *FIXTURE_TENANT,
                    None,
                );
                let _ = writer
                    .finish_with_metadata(seal.segments().expect("seal segments"))
                    .await
                    .expect("finish q16");
                let file_bytes = Bytes::from(sink);

                let dir = tempfile::tempdir().expect("tempdir");
                let log = Arc::new(ReadLog::default());
                let warehouse = logged_warehouse(dir.path(), &log);
                let path_str = format!("warehouse/q16-rle-{scattered}.vortex");
                warehouse
                    .storage()
                    .objects()
                    .put(
                        &object_store::path::Path::from(path_str.as_str()),
                        file_bytes.clone().into(),
                    )
                    .await
                    .expect("put q16 file");

                let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
                let actual = run_front_coded_test_sql(
                    Arc::clone(&warehouse),
                    Arc::clone(&schema),
                    path_str.clone(),
                    file_bytes.len(),
                    q16_sql.to_owned(),
                    Arc::clone(&q_pool),
                )
                .await;
                let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                    .expect("format q16 actual")
                    .to_string();
                assert_eq!(
                    actual_str, expected_str,
                    "Q16 independent RLE parity mismatch (scattered={scattered})"
                );
                assert_eq!(
                    q_pool.reserved(),
                    0,
                    "Q16 must settle pool.reserved() == 0 (scattered={scattered})"
                );

                if scattered {
                    // Tight-pool OOM on scattered Q16 must fail cleanly with 0 leaked bytes.
                    let oom_pool = RecordingMemoryPool::new(64 * 1024);
                    let err = run_front_coded_test_sql_result(
                        Arc::clone(&warehouse),
                        *FIXTURE_TENANT,
                        Arc::clone(&schema),
                        path_str,
                        file_bytes.len(),
                        q16_sql.to_owned(),
                        Arc::clone(&oom_pool),
                    )
                    .await
                    .expect_err("64 KiB pool must trigger ResourcesExhausted");
                    assert!(
                        matches!(err, DataFusionError::ResourcesExhausted(_))
                            || err.to_string().contains("Resources exhausted"),
                        "expected ResourcesExhausted, got: {err}"
                    );
                    assert_eq!(
                        oom_pool.reserved(),
                        0,
                        "Q16 OOM must settle pool.reserved() == 0"
                    );
                }
            }
        }
    }

    /// Verifies Wave S5 end-to-end across the full owner boundary:
    ///
    /// - **Part 1 (Cross-query `Fp128` cache):** 2 consecutive queries sharing
    ///   one [`ImmutableFileCache`] across `D` `FlatDict` + `NullableFlatDict`
    ///   entries perform `D` builds on query 1 and `0` builds on query 2,
    ///   `RetainedFlatDict::Uncached` / `UncachedNullable` charge the query
    ///   `MemoryPool`, CLOCK eviction + `ImmutableFileCache::clear()` release
    ///   100% of reservations (`reserved == 0`) and rebuild cleanly (`1` build),
    ///   and tight-pool refusal returns `ResourcesExhausted` with `0` leaked
    ///   bytes.
    /// - **Part 2 (Shared, pool-governed cross-query `DecodeBufferDepot`):**
    ///   budget derivation scales strictly proportionally with configured
    ///   `managed_memory_bytes`, `ORACLE_VORTEX_SESSION` keeps `0` global
    ///   retained bytes, 16 parallel workers decoding 16 × 65,536-row
    ///   PCO/BitPacked/OnPair chunks across consecutive forked sessions achieve
    ///   `backing_alloc_calls == 0` after warmup with
    ///   `retained_bytes <= derived_budget`, parked buffers are continuously
    ///   governed mid-scan and post-guard-drop, dropping all external resource
    ///   handles without calling `trim()`/`clear()` breaks any cycle and frees
    ///   100% of backing allocations, and both Oracle warehouse and Scribe-only
    ///   staged followers reuse warm buffers across queries and auto-trim under
    ///   memory pressure before OOM.
    #[tokio::test]
    async fn test_wave_s5_cross_query_fp128_cache_and_budget_derived_recycler() {
        use std::sync::Barrier;

        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::buffer::{BitBuffer, Buffer};
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::session::SessionExt as _;

        use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
        use crate::storage::file_cache::{FlatDictFp128Table, flat_dict_fp128_builds};

        const D: usize = 4;
        const DICT_ENTRIES: usize = 4_096;
        const WORKERS: usize = 16;
        const CHUNK_ROWS: usize = 65_536;

        // =====================================================================
        // Part 1: Cross-Query Fp128 Cache on FlatDict & NullableFlatDict
        // =====================================================================
        let oracle = crate::resources::OracleResources::for_test();
        let oracle_used = || {
            oracle
                .snapshot()
                .expect("oracle snapshot")
                .oracle_memory_used_bytes
        };
        let idle_oracle = oracle_used();
        let cache = Arc::new(ImmutableFileCache::new(64 << 20, Some(oracle.metadata())));
        let tenant = *FIXTURE_TENANT;
        let obj = ObjectIdentity::from_path("warehouse/wave_s5/part-000.vortex", None);

        let build_flat =
            |prefix: &str, count: usize, nullable: bool| -> (FlatDict, Option<BitBuffer>) {
                let mut offsets = Vec::with_capacity(count + 1);
                let mut bytes = Vec::new();
                let mut valid_bits = Vec::with_capacity(count);
                offsets.push(0u32);
                for i in 0..count {
                    if nullable && i % 17 == 0 {
                        valid_bits.push(false);
                    } else {
                        valid_bits.push(true);
                        let s = format!("https://example.org/{prefix}/entry-{i:05}");
                        bytes.extend_from_slice(s.as_bytes());
                    }
                    offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
                }
                let flat = FlatDict {
                    offsets: Buffer::from(offsets),
                    bytes,
                    is_sorted: !nullable,
                    empty_code: None,
                    is_binary: false,
                };
                let validity = nullable.then(|| BitBuffer::from_iter(valid_bits));
                (flat, validity)
            };

        let expected_fp_bytes = DICT_ENTRIES * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

        // Admit 2 all-valid FlatDicts + 2 NullableFlatDicts into ImmutableFileCache.
        let mut keys = Vec::with_capacity(D);
        let mut retained_dicts = Vec::with_capacity(D);
        for d in 0..D {
            let key = FlatDictKey {
                tenant_id: tenant,
                object: obj,
                col_id: u32::try_from(100 + d).expect("col_id"),
                dict_slice_id: 0,
            };
            keys.push(key);
            let nullable = d >= 2;
            let (flat, validity) = build_flat(&format!("col{d}"), DICT_ENTRIES, nullable);
            let retained = if nullable {
                let nfd = NullableFlatDict { flat, validity };
                let est = nfd.retained_bytes();
                match cache
                    .get_or_insert_nullable_flat_dict_cancellable(key, est, None, || {
                        Ok::<_, ()>(nfd)
                    })
                    .expect("admit nullable flat dict")
                {
                    CacheOutcome::Cached(entry) => RetainedFlatDict::CachedNullable(entry),
                    CacheOutcome::Uncached(_) => panic!("expected CachedNullable"),
                }
            } else {
                let est = flat.retained_bytes();
                match cache
                    .get_or_insert_flat_dict(key, est, || Ok::<_, ()>(flat))
                    .expect("admit flat dict")
                {
                    CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
                    CacheOutcome::Uncached(_) => panic!("expected Cached"),
                }
            };
            retained_dicts.push(retained);
        }

        let oracle_after_dicts = oracle_used();
        let accounted_after_dicts = cache.flat_dicts_accounted_bytes().0;
        assert!(
            oracle_after_dicts > idle_oracle,
            "admitted FlatDict entries must charge OracleMetadataResources"
        );

        // Query 1: 4 concurrent workers per dict share single-flight Fp128 build -> D builds total.
        let q1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let q1_reg = SharedBorrowedDictRegistry::new(&q1_pool, false);
        let mut q1_ctx = oracle_vortex_session().create_execution_ctx();
        let before_q1_builds = flat_dict_fp128_builds();
        let mut q1_fps: Vec<Arc<FlatDictFp128Table>> = Vec::with_capacity(D);
        for (d, retained) in retained_dicts.iter().enumerate() {
            let dtype = DType::Utf8(if retained.has_nulls() {
                Nullability::Nullable
            } else {
                Nullability::NonNullable
            });
            let vb_arr = varbin_array_from_retained_flat_dict(retained.clone(), dtype);
            let (slot, decoded) = q1_reg
                .get_or_decode_varbinview(&vb_arr, &mut q1_ctx)
                .expect("q1 register dict");
            let barrier = Barrier::new(4);
            let worker_fps: Vec<Arc<FlatDictFp128Table>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(4);
                for _ in 0..4 {
                    let reg_ref = &q1_reg;
                    let dec_ref = &decoded;
                    let bar_ref = &barrier;
                    handles.push(scope.spawn(move || {
                        bar_ref.wait();
                        reg_ref
                            .entry_fp128_for_decoded(slot, dec_ref)
                            .expect("q1 single-flight entry_fp128_for_decoded")
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("q1 worker join"))
                    .collect()
            });
            for other in &worker_fps[1..] {
                assert!(
                    Arc::ptr_eq(&worker_fps[0], other),
                    "dict {d}: concurrent workers must share one Arc<FlatDictFp128Table>"
                );
            }
            assert_eq!(worker_fps[0].len(), DICT_ENTRIES);
            assert_eq!(
                worker_fps[0].capacity(),
                DICT_ENTRIES,
                "dict {d}: Fp128 Vec must be exact capacity (zero 2x conversion peak)"
            );
            assert_eq!(
                retained.entry_fp128_bytes(),
                expected_fp_bytes,
                "dict {d}: cached Fp128 byte charge must match exact Vec footprint"
            );
            // Spot-check fingerprint accuracy against canonical fp128_bytes.
            for probe in [0usize, 1, 17, 100, DICT_ENTRIES - 1] {
                let code = u32::try_from(probe).expect("code");
                let raw = retained.flat().get_bytes(code).unwrap_or(&[]);
                assert_eq!(
                    worker_fps[0][probe],
                    fp128_bytes(raw),
                    "dict {d} code {probe}: fp128 mismatch"
                );
            }
            q1_fps.push(Arc::clone(&worker_fps[0]));
        }
        let query1_fp128_builds = flat_dict_fp128_builds() - before_q1_builds;
        assert_eq!(
            query1_fp128_builds,
            u64::try_from(D).expect("D"),
            "query 1 must build Fp128 exactly D times across FlatDict + NullableFlatDict"
        );
        assert_eq!(
            cache.flat_dicts_accounted_bytes().0 - accounted_after_dicts,
            D * expected_fp_bytes,
            "lazy Fp128 tables must charge exact secondary weight to ImmutableFileCache"
        );
        let oracle_after_q1_fp = oracle_used();
        assert_eq!(
            oracle_after_q1_fp - oracle_after_dicts,
            D * expected_fp_bytes,
            "query 1 cached Fp128 tables must charge exact bytes to OracleMetadataResources"
        );
        drop(q1_reg);
        assert_eq!(
            q1_pool.reserved(),
            0,
            "query 1 MemoryPool must drain to 0 while Fp128 tables stay cached"
        );

        // Query 2: fresh pool & registry over the SAME ImmutableFileCache -> 0 Fp128 builds!
        let q2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let q2_reg = SharedBorrowedDictRegistry::new(&q2_pool, false);
        let mut q2_ctx = oracle_vortex_session().create_execution_ctx();
        let before_q2_builds = flat_dict_fp128_builds();
        for (d, key) in keys.iter().enumerate() {
            let retained = if d >= 2 {
                match cache
                    .get_or_insert_nullable_flat_dict_cancellable(*key, 0, None, || {
                        Err::<NullableFlatDict, ()>(())
                    })
                    .expect("warm nullable dict hit")
                {
                    CacheOutcome::Cached(entry) => RetainedFlatDict::CachedNullable(entry),
                    CacheOutcome::Uncached(_) => panic!("expected warm CachedNullable hit"),
                }
            } else {
                RetainedFlatDict::Cached(cache.get_flat_dict(key).expect("warm flat dict hit"))
            };
            let dtype = DType::Utf8(if retained.has_nulls() {
                Nullability::Nullable
            } else {
                Nullability::NonNullable
            });
            let vb_arr = varbin_array_from_retained_flat_dict(retained, dtype);
            let (slot, decoded) = q2_reg
                .get_or_decode_varbinview(&vb_arr, &mut q2_ctx)
                .expect("q2 register dict");
            let fps = q2_reg
                .entry_fp128_for_decoded(slot, &decoded)
                .expect("q2 warm fp128 hit");
            assert!(
                Arc::ptr_eq(&q1_fps[d], &fps),
                "dict {d}: query 2 must reuse the exact Arc<Vec<[u64; 2]>> from query 1"
            );
        }
        let query2_fp128_builds = flat_dict_fp128_builds() - before_q2_builds;
        assert_eq!(
            query2_fp128_builds, 0,
            "query 2 over warm ImmutableFileCache must perform 0 Fp128 builds"
        );
        drop(q2_reg);
        assert_eq!(q2_pool.reserved(), 0, "query 2 MemoryPool must drain to 0");

        // Uncached RetainedFlatDict (both all-valid and nullable): charged to query MemoryPool.
        let uncached_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let uncached_reg = SharedBorrowedDictRegistry::new(&uncached_pool, false);
        let mut u_ctx = oracle_vortex_session().create_execution_ctx();
        let (u_flat, _) = build_flat("uncached", DICT_ENTRIES, false);
        let (u_nflat, u_nval) = build_flat("uncached_null", DICT_ENTRIES, true);
        let u_retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: u_flat,
            reservation: None,
        }));
        let u_nretained =
            RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
                dict: NullableFlatDict {
                    flat: u_nflat,
                    validity: u_nval,
                },
                reservation: None,
            }));
        let before_uncached = flat_dict_fp128_builds();
        let u_arr =
            varbin_array_from_retained_flat_dict(u_retained, DType::Utf8(Nullability::NonNullable));
        let (u_slot, u_dec) = uncached_reg
            .get_or_decode_varbinview(&u_arr, &mut u_ctx)
            .expect("register uncached dict");
        let u_before_res = uncached_pool.reserved();
        let u_fps = uncached_reg
            .entry_fp128_for_decoded(u_slot, &u_dec)
            .expect("uncached fp128");
        assert_eq!(u_fps.len(), DICT_ENTRIES);
        assert_eq!(
            uncached_pool.reserved() - u_before_res,
            expected_fp_bytes,
            "RetainedFlatDict::Uncached must charge exact Fp128 bytes to query MemoryPool"
        );
        let un_arr =
            varbin_array_from_retained_flat_dict(u_nretained, DType::Utf8(Nullability::Nullable));
        let (un_slot, un_dec) = uncached_reg
            .get_or_decode_varbinview(&un_arr, &mut u_ctx)
            .expect("register uncached nullable dict");
        let un_before_res = uncached_pool.reserved();
        let un_fps = uncached_reg
            .entry_fp128_for_decoded(un_slot, &un_dec)
            .expect("uncached nullable fp128");
        assert_eq!(un_fps.len(), DICT_ENTRIES);
        assert_eq!(
            uncached_pool.reserved() - un_before_res,
            expected_fp_bytes,
            "RetainedFlatDict::UncachedNullable must charge exact Fp128 bytes to query MemoryPool"
        );
        assert_eq!(flat_dict_fp128_builds() - before_uncached, 2);
        drop(u_fps);
        drop(un_fps);
        drop(u_dec);
        drop(un_dec);
        drop(uncached_reg);
        assert_eq!(
            uncached_pool.reserved(),
            0,
            "dropping uncached registry must drain query MemoryPool to 0"
        );

        // Tight-pool refusal on RetainedFlatDict::Uncached -> ResourcesExhausted, 0 builds, reserved == 0.
        let (t_flat, _) = build_flat("tight", DICT_ENTRIES, false);
        let t_retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: t_flat,
            reservation: None,
        }));
        let tight_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(expected_fp_bytes.saturating_sub(1)));
        let before_tight = flat_dict_fp128_builds();
        let err = t_retained
            .entry_fp128(&tight_pool, None)
            .expect_err("tight query pool must refuse uncached Fp128");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            flat_dict_fp128_builds() - before_tight,
            0,
            "refused Fp128 must perform 0 builds"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "refused Fp128 must leave pool.reserved() == 0"
        );

        // Borrower-held reservation invariant: holding `pinned_fp` across `cache.clear()`
        // keeps its `MetadataReservation` alive until the final `Arc<FlatDictFp128Table>` drops.
        let pinned_fp = Arc::clone(&q1_fps[0]);
        drop(q1_fps);
        drop(retained_dicts);
        let evicted = cache.evict_bytes(1);
        assert!(evicted > 0, "CLOCK eviction must evict at least one entry");
        assert!(
            oracle_used() < oracle_after_q1_fp,
            "CLOCK eviction must release evicted entry + Fp128 MetadataReservation"
        );
        cache.clear();
        assert_eq!(
            cache.flat_dicts_accounted_bytes().0,
            0,
            "ImmutableFileCache::clear() must zero accounted resident bytes"
        );
        assert_eq!(
            oracle_used(),
            idle_oracle + expected_fp_bytes,
            "Arc<FlatDictFp128Table> must retain its MetadataReservation while any borrower holds it"
        );
        drop(pinned_fp);
        assert_eq!(
            oracle_used(),
            idle_oracle,
            "dropping final Arc<FlatDictFp128Table> must release 100% of reservations"
        );

        // Unpooled tight-budget CLOCK eviction + refusal for secondary Fp128 growth:
        // verifies ImmutableFileCache enforces its unified ceiling even when `resources = None`.
        {
            let (f1, _) = build_flat("cap1", DICT_ENTRIES, false);
            let (f2, _) = build_flat("cap2", DICT_ENTRIES, false);
            let d1_bytes = f1.retained_bytes();
            let d2_bytes = f2.retained_bytes();
            // Ceiling fits both dicts together, or 1 dict + its Fp128, but NOT both dicts + Fp128.
            let tight_cache_budget = (d1_bytes + d2_bytes).max(d2_bytes + expected_fp_bytes);
            let unpooled_cache = ImmutableFileCache::new(tight_cache_budget, None);
            let k1 = FlatDictKey {
                tenant_id: tenant,
                object: obj,
                col_id: 901,
                dict_slice_id: 0,
            };
            let k2 = FlatDictKey {
                tenant_id: tenant,
                object: obj,
                col_id: 902,
                dict_slice_id: 0,
            };
            let _e1 = match unpooled_cache
                .get_or_insert_flat_dict(k1, d1_bytes, || Ok::<_, ()>(f1))
                .expect("admit e1")
            {
                CacheOutcome::Cached(e) => e,
                CacheOutcome::Uncached(_) => panic!("expected e1 cached"),
            };
            let e2 = match unpooled_cache
                .get_or_insert_flat_dict(k2, d2_bytes, || Ok::<_, ()>(f2))
                .expect("admit e2")
            {
                CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
                CacheOutcome::Uncached(_) => panic!("expected e2 cached"),
            };
            let _fp2 = e2
                .entry_fp128(&q1_pool, None)
                .expect("secondary Fp128 must trigger CLOCK eviction of e1 to fit");
            assert!(
                unpooled_cache.flat_dicts_accounted_bytes().0 <= tight_cache_budget,
                "resident bytes after secondary Fp128 must stay <= cache budget"
            );
            assert!(
                unpooled_cache.get_flat_dict(&k1).is_none(),
                "cold entry e1 must be CLOCK-evicted when e2 builds secondary Fp128"
            );
            assert!(
                unpooled_cache.get_flat_dict(&k2).is_some(),
                "target entry e2 must stay resident after building its own Fp128"
            );

            // Ceiling smaller than `d2_bytes + expected_fp_bytes` refuses secondary Fp128.
            let (f3, _) = build_flat("cap3", DICT_ENTRIES, false);
            let d3_bytes = f3.retained_bytes();
            let too_small_cache =
                ImmutableFileCache::new(d3_bytes + expected_fp_bytes.saturating_sub(1), None);
            let e3 = match too_small_cache
                .get_or_insert_flat_dict(k1, d3_bytes, || Ok::<_, ()>(f3))
                .expect("admit e3")
            {
                CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
                CacheOutcome::Uncached(_) => panic!("expected e3 cached"),
            };
            let before_refused_cap = flat_dict_fp128_builds();
            let cap_err = e3.entry_fp128(&q1_pool, None).expect_err(
                "secondary Fp128 exceeding cache ceiling must return ResourcesExhausted",
            );
            assert!(matches!(cap_err, DataFusionError::ResourcesExhausted(_)));
            assert_eq!(flat_dict_fp128_builds() - before_refused_cap, 0);
            assert_eq!(too_small_cache.flat_dicts_accounted_bytes().0, d3_bytes);

            // Entry-identity isolation across `clear()`: retain entry A -> `clear()` ->
            // admit replacement entry B under the exact same key -> build A's Fp128 ->
            // B's accounted weight and B's own Fp128 build must be completely unaffected.
            let id_cache = ImmutableFileCache::new(64 << 20, None);
            let (fa, _) = build_flat("entry_a", DICT_ENTRIES, false);
            let (fb, _) = build_flat("entry_b", DICT_ENTRIES, false);
            let fa_bytes = fa.retained_bytes();
            let fb_bytes = fb.retained_bytes();
            let entry_a = match id_cache
                .get_or_insert_flat_dict(k1, fa_bytes, || Ok::<_, ()>(fa))
                .expect("admit entry A")
            {
                CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
                CacheOutcome::Uncached(_) => panic!("expected entry A cached"),
            };
            id_cache.clear();
            let entry_b = match id_cache
                .get_or_insert_flat_dict(k1, fb_bytes, || Ok::<_, ()>(fb))
                .expect("admit replacement entry B")
            {
                CacheOutcome::Cached(e) => RetainedFlatDict::Cached(e),
                CacheOutcome::Uncached(_) => panic!("expected entry B cached"),
            };
            assert_eq!(id_cache.flat_dicts_accounted_bytes().0, fb_bytes);
            let fp_a = entry_a
                .entry_fp128(&q1_pool, None)
                .expect("retained pre-clear entry A builds Fp128");
            assert_eq!(
                id_cache.flat_dicts_accounted_bytes().0,
                fb_bytes,
                "pre-clear entry A Fp128 build must never charge replacement entry B's weight"
            );
            let fp_b = entry_b
                .entry_fp128(&q1_pool, None)
                .expect("replacement entry B builds its own Fp128");
            assert!(!Arc::ptr_eq(&fp_a, &fp_b));
            assert_eq!(
                id_cache.flat_dicts_accounted_bytes().0,
                fb_bytes + expected_fp_bytes,
                "replacement entry B must account only its own base + Fp128 bytes"
            );
        }

        // Rebuild cleanly after clear -> builds == 1.
        let (re_flat, _) = build_flat("rebuilt", DICT_ENTRIES, false);
        let re_est = re_flat.retained_bytes();
        let re_entry = match cache
            .get_or_insert_flat_dict(keys[0], re_est, || Ok::<_, ()>(re_flat))
            .expect("re-admit flat dict")
        {
            CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
            CacheOutcome::Uncached(_) => panic!("expected Cached"),
        };
        let before_rebuild = flat_dict_fp128_builds();
        let re_fps = re_entry
            .entry_fp128(&q1_pool, None)
            .expect("rebuild fp128 after clear");
        assert_eq!(re_fps.len(), DICT_ENTRIES);
        assert_eq!(
            flat_dict_fp128_builds() - before_rebuild,
            1,
            "re-admitted FlatDict after clear must rebuild Fp128 exactly once"
        );
        drop(re_fps);
        drop(re_entry);
        cache.clear();
        assert_eq!(
            oracle_used(),
            idle_oracle,
            "clear after rebuild must return Oracle metadata reservations to 0"
        );

        // Tight metadata pool refusal on RetainedFlatDict::Cached -> ResourcesExhausted, 0 builds, reserved == 0.
        let (tm_flat, _) = build_flat("tight_meta", DICT_ENTRIES, false);
        let tm_est = tm_flat.retained_bytes();
        let tm_entry = match cache
            .get_or_insert_flat_dict(keys[1], tm_est, || Ok::<_, ()>(tm_flat))
            .expect("admit tight_meta flat dict")
        {
            CacheOutcome::Cached(entry) => RetainedFlatDict::Cached(entry),
            CacheOutcome::Uncached(_) => panic!("expected Cached"),
        };
        let snap = oracle.snapshot().expect("snapshot");
        let remaining = snap
            .plan
            .managed_memory_bytes
            .saturating_sub(snap.oracle_memory_used_bytes);
        let hold_bytes = remaining.saturating_sub(expected_fp_bytes.saturating_sub(1));
        let filler = oracle
            .metadata()
            .try_reserve_metadata(hold_bytes)
            .expect("pin metadata headroom");
        let before_tm = flat_dict_fp128_builds();
        let tm_err = tm_entry
            .entry_fp128(&q1_pool, None)
            .expect_err("tight metadata pool must refuse cached Fp128");
        assert!(
            matches!(tm_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted on tight metadata pool, got {tm_err:?}"
        );
        assert_eq!(
            flat_dict_fp128_builds() - before_tm,
            0,
            "refused cached Fp128 must perform 0 builds"
        );
        drop(filler);
        drop(tm_entry);
        cache.clear();
        assert_eq!(
            oracle_used(),
            idle_oracle,
            "post-refusal clear must return Oracle metadata reservations to 0"
        );

        // =====================================================================
        // Part 2: Shared, Pool-Governed Cross-Query DecodeBufferDepot
        // =====================================================================
        // 2a. Budget derivation scales strictly proportionally (zero hardcoded cap).
        assert_eq!(crate::resources::derive_decode_depot_budget(0), 0);
        let b_256m = crate::resources::derive_decode_depot_budget(256 << 20);
        let b_1g = crate::resources::derive_decode_depot_budget(1 << 30);
        let b_4g = crate::resources::derive_decode_depot_budget(4 << 30);
        let b_16g = crate::resources::derive_decode_depot_budget(16 << 30);
        assert!(b_256m > 0);
        assert_eq!(b_1g, b_256m * 4, "1 GiB budget must be 4x 256 MiB budget");
        assert_eq!(b_4g, b_1g * 4, "4 GiB budget must be 4x 1 GiB budget");
        assert_eq!(b_16g, b_4g * 4, "16 GiB budget must be 4x 4 GiB budget");

        // 2b. ORACLE_VORTEX_SESSION keeps zero global recycler state.
        assert!(
            oracle_vortex_session()
                .get_opt::<VortexDecodeDepotSession>()
                .is_none(),
            "ORACLE_VORTEX_SESSION must remain free of any global decode depot"
        );

        // 2c. 16 parallel workers decoding 16 x 65,536-row PCO / BitPacked / OnPair chunks
        //     against a shared, budget-derived DecodeBufferDepot.
        let bench_oracle = crate::resources::BifrostRuntimeResources::composed_for_test(
            4 << 30,
            1 << 30,
            [crate::resources::BifrostRole::Oracle],
        )
        .oracle()
        .expect("4 GiB oracle resources");
        let depot = bench_oracle.metadata().decode_depot();
        let derived_budget = crate::resources::derive_decode_depot_budget(4 << 30);
        assert_eq!(depot.max_retained_bytes(), derived_budget);
        let query_session =
            attach_decode_buffer_depot(oracle_vortex_session().fork(), depot.clone());

        // Encode 16 PCO, 16 BitPacked, and 16 OnPair chunks using a separate build session
        // so encoding allocations never pollute the depot counters.
        let mut build_ctx = oracle_vortex_session().create_execution_ctx();
        let mut pco_chunks = Vec::with_capacity(WORKERS);
        let mut bitpacked_chunks = Vec::with_capacity(WORKERS);
        let mut onpair_chunks = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let base = i64::try_from(w * CHUNK_ROWS).expect("base");
            let pco_prim = PrimitiveArray::from_iter(
                (0..CHUNK_ROWS).map(|i| base + i64::try_from(i).expect("row fits i64")),
            );
            let pco = vortex::encodings::pco::Pco::from_primitive(
                pco_prim.as_view(),
                3,
                4096,
                &mut build_ctx,
            )
            .expect("encode PCO chunk");
            pco_chunks.push(pco.into_array());

            let bp_arr = PrimitiveArray::new(
                Buffer::from_iter((0..CHUNK_ROWS).map(|i| u32::try_from((i + w) & 0x3FF).unwrap())),
                Validity::NonNullable,
            )
            .into_array();
            let bp =
                vortex::encodings::fastlanes::BitPackedData::encode(&bp_arr, 10, &mut build_ctx)
                    .expect("encode BitPacked chunk");
            bitpacked_chunks.push(bp.into_array());

            let strings: Vec<String> = (0..CHUNK_ROWS)
                .map(|i| {
                    format!(
                        "https://example.org/worker-{w:02}/bucket-{:02}/row-{:04}",
                        i % 16,
                        i % 256
                    )
                })
                .collect();
            let vbv = VarBinViewArray::from_iter_str(strings.iter().map(String::as_str));
            let op = vortex_onpair::onpair_compress(
                &vbv.into_array(),
                vortex_onpair::DEFAULT_CONFIG,
                &mut build_ctx,
            )
            .expect("encode OnPair chunk");
            onpair_chunks.push(op.into_array());
        }

        // Deterministic warmup pass across all 16 parallel workers: every worker holds its
        // decoded PCO + BitPacked + OnPair working set across `hold_barrier` before releasing
        // into the depot, so all 16 concurrent buffer sets are guaranteed populated regardless
        // of OS thread scheduling.
        let warmup_start = Barrier::new(WORKERS);
        let warmup_hold = Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(WORKERS);
            for w in 0..WORKERS {
                let sess = query_session.clone();
                let pco = pco_chunks[w].clone();
                let bp = bitpacked_chunks[w].clone();
                let op = onpair_chunks[w].clone();
                let start = &warmup_start;
                let hold = &warmup_hold;
                handles.push(scope.spawn(move || {
                    let mut ctx = sess.create_execution_ctx();
                    start.wait();
                    let d_pco = pco
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("warmup PCO decode");
                    assert_eq!(d_pco.len(), CHUNK_ROWS);
                    let d_bp = bp
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("warmup BitPacked decode");
                    assert_eq!(d_bp.len(), CHUNK_ROWS);
                    let d_op = op
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("warmup OnPair decode");
                    assert_eq!(d_op.len(), CHUNK_ROWS);
                    hold.wait();
                    drop(d_op);
                    drop(d_bp);
                    drop(d_pco);
                }));
            }
            for h in handles {
                h.join().expect("warmup worker join");
            }
        });
        let warmup_stats = depot.stats();
        assert!(
            warmup_stats.retained_bytes > 0 && warmup_stats.retained_bytes <= derived_budget,
            "warmup retained_bytes ({}) must be in (0..={derived_budget}]",
            warmup_stats.retained_bytes
        );

        // Dropping query 1's session keeps parked buffers warm under the
        // active depot's governed reservation.
        drop(query_session);
        assert_eq!(
            depot.reserved_bytes(),
            derived_budget,
            "active depot must reserve its full configured budget in ResourceState and process ledger"
        );
        assert_eq!(
            bench_oracle.metadata().process_memory_used_bytes(),
            u64::try_from(derived_budget).expect("u64"),
            "active depot reservation must be charged to the process memory ledger"
        );

        // Steady-state pass on a BRAND-NEW forked query 2 session sharing the same depot:
        // 16 parallel workers decode 16 x 65,536-row chunks with ZERO backing allocations!
        let query2_session =
            attach_decode_buffer_depot(oracle_vortex_session().fork(), depot.clone());
        depot.reset_stats();
        let steady_barrier = Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(WORKERS);
            for w in 0..WORKERS {
                let sess = query2_session.clone();
                let pco = pco_chunks[w].clone();
                let bp = bitpacked_chunks[w].clone();
                let op = onpair_chunks[w].clone();
                let bar = &steady_barrier;
                handles.push(scope.spawn(move || {
                    let mut ctx = sess.create_execution_ctx();
                    bar.wait();
                    let d_pco = pco
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("steady PCO decode");
                    assert_eq!(d_pco.len(), CHUNK_ROWS);
                    drop(d_pco);
                    let d_bp = bp
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("steady BitPacked decode");
                    assert_eq!(d_bp.len(), CHUNK_ROWS);
                    drop(d_bp);
                    let d_op = op
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("steady OnPair decode");
                    assert_eq!(d_op.len(), CHUNK_ROWS);
                    drop(d_op);
                }));
            }
            for h in handles {
                h.join().expect("steady worker join");
            }
        });
        let steady = depot.stats();
        assert_eq!(
            steady.backing_alloc_calls, 0,
            "16-worker parallel 65K-row PCO/BitPacked/OnPair decode on query 2 must achieve 0 backing allocations after warmup (got {steady:?})"
        );
        assert!(
            steady.pool_hits > 0,
            "steady-state decode must hit the shared decode depot"
        );
        assert!(
            steady.retained_bytes <= derived_budget,
            "retained_bytes ({}) must never exceed derived_budget ({derived_budget})",
            steady.retained_bytes
        );
        drop(query2_session);

        // Trim suspends parking, frees 100% of parked buffers, and releases
        // the governed reservation from both ResourceState and process ledger.
        depot.trim();
        assert_eq!(depot.stats().retained_bytes, 0);
        assert_eq!(depot.reserved_bytes(), 0);
        assert_eq!(
            bench_oracle.metadata().process_memory_used_bytes(),
            0,
            "trim must return process memory ledger charge to 0"
        );
        assert_eq!(
            bench_oracle
                .snapshot()
                .expect("bench snapshot")
                .oracle_memory_used_bytes,
            0
        );

        // Fresh un-reset lifecycle: verify suspended start (0 process ledger),
        // activation charge in ResourceState + process ledger, hold-buffer ->
        // exhaust shared cap (pressure trim) -> drop held buffer (0 parking!),
        // and owner drop WITHOUT trim()/clear() (zero Arc cycle).
        let lifecycle_oracle = crate::resources::OracleResources::for_test();
        let lifecycle_meta = lifecycle_oracle.metadata();
        let lifecycle_depot = lifecycle_meta.decode_depot();
        let lifecycle_cap = lifecycle_depot.max_retained_bytes();
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            0,
            "newly initialized depot must start suspended with 0 reserved bytes"
        );
        assert_eq!(
            lifecycle_meta.process_memory_used_bytes(),
            0,
            "suspended depot must hold 0 bytes in the process memory ledger"
        );
        let lifecycle_session =
            attach_decode_buffer_depot(oracle_vortex_session().fork(), lifecycle_depot.clone());
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            lifecycle_cap,
            "scan attach must activate depot and reserve its configured capacity"
        );
        assert_eq!(
            lifecycle_meta.process_memory_used_bytes(),
            u64::try_from(lifecycle_cap).expect("u64"),
            "activated depot must charge its capacity to the process memory ledger"
        );
        assert_eq!(
            lifecycle_oracle
                .snapshot()
                .expect("activated snapshot")
                .governed_memory_used_bytes,
            lifecycle_cap,
            "activated depot capacity must appear in governor snapshot"
        );

        // Hold an in-flight decode buffer while exhausting the shared Bifrost cap:
        // pressure trim must suspend the depot (`set_max_retained_bytes(0)`) and
        // release its reservation from both ResourceState and process ledger, and
        // dropping the held buffer afterward must free directly to Global with
        // retained_bytes == 0!
        let held_across_pressure = {
            let mut ctx = lifecycle_session.create_execution_ctx();
            let d_pco = pco_chunks[0]
                .clone()
                .execute::<PrimitiveArray>(&mut ctx)
                .expect("lifecycle PCO decode");
            drop(d_pco);
            assert!(
                lifecycle_depot.stats().retained_bytes > 0,
                "active depot must park freed decode buffers"
            );
            onpair_chunks[0]
                .clone()
                .execute::<VarBinViewArray>(&mut ctx)
                .expect("lifecycle OnPair decode")
        };
        drop(lifecycle_session);
        let snap_pre_pressure = lifecycle_oracle
            .snapshot()
            .expect("snapshot before pressure");
        let free_room = snap_pre_pressure
            .plan
            .managed_memory_bytes
            .saturating_sub(snap_pre_pressure.governed_memory_used_bytes);
        let room_filler = lifecycle_meta
            .try_reserve_metadata(free_room)
            .expect("fill remaining managed room");
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            lifecycle_cap,
            "filling free room must not suspend depot prematurely"
        );
        // Requesting `lifecycle_cap` now requires pressure-trimming the depot!
        let cap_stealer = lifecycle_meta
            .try_reserve_metadata(lifecycle_cap)
            .expect("pressure trim must reclaim depot capacity before OOM");
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            0,
            "pressure trim must release depot reservation to 0"
        );
        assert_eq!(
            lifecycle_depot.stats().retained_bytes,
            0,
            "pressure trim must immediately clear parked buffers"
        );
        // Now drop the in-flight buffer held across the pressure trim: because
        // `set_max_retained_bytes(0)` suspended parking, it must NOT park!
        drop(held_across_pressure);
        let post_held_drop = lifecycle_depot.stats();
        assert_eq!(
            post_held_drop.retained_bytes, 0,
            "in-flight buffer dropped after pressure trim must not park past shared cap (got {post_held_drop:?})"
        );
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            0,
            "depot reservation must remain 0 after post-trim in-flight drop"
        );
        assert_eq!(
            post_held_drop.backing_dealloc_calls, post_held_drop.backing_alloc_calls,
            "every backing allocation must be freed when in-flight buffer drops after pressure trim"
        );
        drop(cap_stealer);
        drop(room_filler);
        assert_eq!(
            lifecycle_meta.process_memory_used_bytes(),
            0,
            "releasing all reservations must return process memory ledger to 0"
        );

        // Re-activate, warm up, and drop ALL external resource handles WITHOUT
        // calling trim() or clear(): proves zero Arc cycle between governor and depot.
        let owner_drop_session =
            attach_decode_buffer_depot(oracle_vortex_session().fork(), lifecycle_depot.clone());
        {
            let mut ctx = owner_drop_session.create_execution_ctx();
            let d_pco = pco_chunks[0]
                .clone()
                .execute::<PrimitiveArray>(&mut ctx)
                .expect("owner-drop PCO decode");
            drop(d_pco);
        }
        drop(owner_drop_session);
        assert!(lifecycle_depot.stats().retained_bytes > 0);
        drop(lifecycle_meta);
        drop(lifecycle_oracle);
        let owner_drop_stats = lifecycle_depot.stats();
        assert_eq!(
            owner_drop_stats.retained_bytes, 0,
            "dropping all external resource handles without trim() must release 100% of parked buffers (zero Arc cycle)"
        );
        assert_eq!(
            lifecycle_depot.reserved_bytes(),
            0,
            "dropping all external resource handles must leave reserved_bytes == 0"
        );
        assert!(owner_drop_stats.backing_alloc_calls > 0);
        assert_eq!(
            owner_drop_stats.backing_dealloc_calls, owner_drop_stats.backing_alloc_calls,
            "dropping all external resource handles without trim() must deallocate every backing allocation"
        );

        // Simulated mid-scan cancellation across 16 workers: parked buffers return to depot,
        // and trim() releases 100% of them with zero leaks.
        let cancel_oracle = crate::resources::OracleResources::for_test();
        let cancel_depot = cancel_oracle.metadata().decode_depot();
        let cancel_session =
            attach_decode_buffer_depot(oracle_vortex_session().fork(), cancel_depot.clone());
        let cancel_token = CancellationToken::new();
        let cancel_barrier = Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(WORKERS);
            for w in 0..WORKERS {
                let sess = cancel_session.clone();
                let pco = pco_chunks[w].clone();
                let op = onpair_chunks[w].clone();
                let tok = cancel_token.clone();
                let bar = &cancel_barrier;
                handles.push(scope.spawn(move || {
                    let mut ctx = sess.create_execution_ctx();
                    bar.wait();
                    let d_pco = pco
                        .execute::<PrimitiveArray>(&mut ctx)
                        .expect("cancel PCO decode");
                    drop(d_pco);
                    if w == 0 {
                        tok.cancel();
                    }
                    if tok.is_cancelled() {
                        return;
                    }
                    let d_op = op
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("cancel OnPair decode");
                    drop(d_op);
                }));
            }
            for h in handles {
                h.join().expect("cancel worker join");
            }
        });
        assert!(cancel_token.is_cancelled());
        drop(cancel_session);
        assert!(cancel_depot.stats().retained_bytes > 0);
        assert_eq!(
            cancel_depot.reserved_bytes(),
            cancel_depot.max_retained_bytes()
        );
        cancel_depot.trim();
        let cancel_after = cancel_depot.stats();
        assert_eq!(
            cancel_after.retained_bytes, 0,
            "trim after mid-scan cancellation must release 100% of retained buffers"
        );
        assert_eq!(cancel_depot.reserved_bytes(), 0);
        assert_eq!(
            cancel_after.backing_dealloc_calls, cancel_after.backing_alloc_calls,
            "trim after mid-scan cancellation must deallocate every backing allocation"
        );

        // =====================================================================
        // Part 3: Production Entry Points (Hot + Staged + Distributed),
        //         Cross-Query Warm Reuse, Pressure-Triggered Auto-Trim, &
        //         Real Mid-Stream Production Scan Cancellation
        // =====================================================================
        let dir = tempfile::tempdir().expect("wave_s5 tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let storage = warehouse.storage();
        let warehouse_depot = storage
            .metadata_resources()
            .expect("warehouse metadata resources")
            .decode_depot();
        let prod_schema = Arc::new(arrow::datatypes::Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("val", DataType::Int64, false),
        ]));

        // 3a. Verify tenant_reads() attaches the shared DecodeBufferDepot on:
        //     - HotObjects::Warehouse (hot file scan)
        //     - bind_warehouse_source (distributed stage follower)
        //     - HotObjects::Staged (Scribe staged scan)
        let warehouse_managed = storage
            .metadata_resources()
            .expect("warehouse metadata resources")
            .snapshot()
            .expect("warehouse snapshot")
            .plan
            .managed_memory_bytes;
        let expected_warehouse_budget =
            crate::resources::derive_decode_depot_budget(warehouse_managed);
        let hot_source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &prod_schema,
            true,
            Some(1),
        );
        let hot_vx = hot_source
            .downcast_ref::<VortexSource>()
            .expect("hot VortexSource");
        let hot_depot_session = hot_vx
            .vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .expect("HotObjects::Warehouse must attach shared DecodeBufferDepot");
        assert_eq!(
            hot_depot_session.depot.max_retained_bytes(),
            expected_warehouse_budget,
            "warehouse depot cap must match derived managed_memory_bytes budget"
        );
        drop(hot_depot_session);

        let dist_source = bind_warehouse_source(hot_vx, &warehouse, tenant);
        let dist_vx = dist_source
            .downcast_ref::<VortexSource>()
            .expect("distributed VortexSource");
        let dist_depot_session = dist_vx
            .vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .expect("bind_warehouse_source must attach shared DecodeBufferDepot");
        assert_eq!(
            dist_depot_session.depot.max_retained_bytes(),
            expected_warehouse_budget
        );
        drop(dist_depot_session);

        let staged_runtime = crate::resources::BifrostRuntimeResources::composed_for_test(
            512 << 20,
            512 << 20,
            [crate::resources::BifrostRole::Scribe],
        );
        let staged_depot = staged_runtime
            .scribe()
            .expect("staged scribe resources")
            .decode_depot();
        let staged_source = vortex_source_with_options(
            &HotObjects::Staged {
                lease: None,
                decode_depot: Some(staged_depot.clone()),
            },
            tenant,
            &prod_schema,
            false,
            Some(1),
        );
        let staged_vx = staged_source
            .downcast_ref::<VortexSource>()
            .expect("staged VortexSource");
        let staged_depot_session = staged_vx
            .vortex_session()
            .get_opt::<VortexDecodeDepotSession>()
            .expect("HotObjects::Staged must attach shared DecodeBufferDepot");
        assert_eq!(
            staged_depot_session.depot.max_retained_bytes(),
            crate::resources::derive_decode_depot_budget(512 << 20),
            "staged depot cap must match derived managed_memory_bytes budget"
        );
        drop(staged_depot_session);
        drop(staged_source);
        drop(dist_source);
        drop(hot_source);
        assert!(
            oracle_vortex_session()
                .get_opt::<VortexDecodeDepotSession>()
                .is_none(),
            "tenant_reads must never mutate ORACLE_VORTEX_SESSION"
        );

        // 3b. Real consecutive composite GROUP BY queries through production SQL +
        //     tenant_reads() + ImmutableFileCache -> query 2 performs 0 Fp128 builds.
        let prod_rows = 8_192usize;
        let k_arr = Arc::new(arrow::array::Int64Array::from_iter_values(
            (0..prod_rows).map(|i| i64::try_from(i % 64).expect("i64")),
        ));
        let url_arr = Arc::new(arrow::array::StringArray::from_iter_values(
            (0..prod_rows).map(|i| {
                format!(
                    "https://prod.example.org/region-{:02}/path-{:03}",
                    i % 8,
                    i % 128
                )
            }),
        ));
        let val_arr = Arc::new(arrow::array::Int64Array::from_iter_values(
            (0..prod_rows).map(|i| i64::try_from(i).expect("i64")),
        ));
        let batch = arrow::array::RecordBatch::try_new(
            Arc::clone(&prod_schema),
            vec![k_arr, url_arr, val_arr],
        )
        .expect("prod batch");
        let prod_vx_session = oracle_vortex_session();
        let prod_storage_schema = crate::vortex::storage_schema(&prod_schema);
        let vx_arr = prod_vx_session
            .arrow()
            .from_arrow_record_batch(batch, &prod_storage_schema)
            .expect("arrow to vortex");
        let vx_dtype = vx_arr.dtype().clone();
        let prod_strategy = vortex::file::WriteStrategyBuilder::from_session(&prod_vx_session)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(4_096)
            .with_flat_strategy(Arc::new(
                vortex::layout::layouts::flat::writer::FlatLayoutStrategy::default()
                    .with_zstd_wrap(true),
            ))
            .with_dict_options(vortex::layout::layouts::dict::writer::DictLayoutOptions {
                constraints: vortex::layout::layouts::dict::writer::DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: 4_096,
                },
                probe_len: 4_096,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(128_000),
                sort_values: true,
            })
            .with_btrblocks_builder(
                vortex::compressor::BtrBlocksCompressorBuilder::from_session(&prod_vx_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut sink = Vec::new();
        let mut writer = prod_vx_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(prod_strategy)
            .writer(&mut sink, vx_dtype);
        writer.push(vx_arr).await.expect("push prod batch");
        let seal =
            crate::vortex::VortexSeal::new(&prod_schema, "wave-s5-prod".to_owned(), tenant, None);
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish prod vortex");
        let file_bytes = Bytes::from(sink);
        let path_str = "warehouse/wave_s5/prod_group.vortex".to_owned();
        storage
            .objects()
            .put(&Path::from(path_str.as_str()), file_bytes.clone().into())
            .await
            .expect("put prod vortex file");

        let sql = "SELECT k, url, COUNT(*) AS c, SUM(val) AS s FROM t GROUP BY k, url ORDER BY c DESC, k, url LIMIT 10";
        let prod_file_cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache");
        let before_prod_q1_flat = flat_dict_fp128_builds();
        let before_prod_q1_fp = prod_file_cache
            .dict_hot_path_stats()
            .fingerprint_only_builds;
        let prod_q1_pool = RecordingMemoryPool::new(64 << 20);
        let prod_q1 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&prod_schema),
            path_str.clone(),
            file_bytes.len(),
            sql.to_owned(),
            Arc::clone(&prod_q1_pool),
        )
        .await;
        let prod_q1_flat_builds = flat_dict_fp128_builds() - before_prod_q1_flat;
        let prod_q1_fp_builds = prod_file_cache
            .dict_hot_path_stats()
            .fingerprint_only_builds
            - before_prod_q1_fp;
        assert_eq!(prod_q1_pool.reserved(), 0);

        let before_prod_q2_flat = flat_dict_fp128_builds();
        let before_prod_q2_fp = prod_file_cache
            .dict_hot_path_stats()
            .fingerprint_only_builds;
        let prod_q2_pool = RecordingMemoryPool::new(64 << 20);
        let prod_q2 = run_front_coded_test_sql(
            Arc::clone(&warehouse),
            Arc::clone(&prod_schema),
            path_str.clone(),
            file_bytes.len(),
            sql.to_owned(),
            Arc::clone(&prod_q2_pool),
        )
        .await;
        let prod_q2_flat_builds = flat_dict_fp128_builds() - before_prod_q2_flat;
        let prod_q2_fp_builds = prod_file_cache
            .dict_hot_path_stats()
            .fingerprint_only_builds
            - before_prod_q2_fp;
        assert_eq!(prod_q2_pool.reserved(), 0);
        assert_eq!(
            arrow::util::pretty::pretty_format_batches(&prod_q1)
                .expect("fmt q1")
                .to_string(),
            arrow::util::pretty::pretty_format_batches(&prod_q2)
                .expect("fmt q2")
                .to_string(),
            "consecutive production SQL queries must return identical results"
        );
        assert_eq!(
            prod_q1_flat_builds, 0,
            "front-coded composite GROUP BY must not expand FlatDict for Fp128 (got {prod_q1_flat_builds})"
        );
        assert!(
            prod_q1_fp_builds >= 1,
            "cold production composite GROUP BY must build compact Fp128 at least once (got {prod_q1_fp_builds})"
        );
        assert_eq!(
            prod_q2_flat_builds + prod_q2_fp_builds,
            0,
            "warm production composite GROUP BY over shared ImmutableFileCache must perform 0 Fp128 builds"
        );

        // Write a multi-chunk 131,072-row (2 x 65,536) Vortex file for parts 3c/3d/3e.
        let multi_total_rows = 2 * VORTEX_EXECUTION_BATCH_ROWS;
        let multi_k = Arc::new(arrow::array::Int64Array::from_iter_values(
            (0..multi_total_rows).map(|i| i64::try_from(i % 64).expect("i64")),
        ));
        let multi_url = Arc::new(arrow::array::StringArray::from_iter_values(
            (0..multi_total_rows).map(|i| {
                format!(
                    "https://cancel.example.org/region-{:02}/path-{:03}",
                    i % 8,
                    i % 128
                )
            }),
        ));
        let multi_val = Arc::new(arrow::array::Int64Array::from_iter_values(
            (0..multi_total_rows).map(|i| i64::try_from(i).expect("i64")),
        ));
        let multi_batch = arrow::array::RecordBatch::try_new(
            Arc::clone(&prod_schema),
            vec![multi_k, multi_url, multi_val],
        )
        .expect("multi batch");
        let multi_vx_arr = prod_vx_session
            .arrow()
            .from_arrow_record_batch(multi_batch, &prod_storage_schema)
            .expect("multi arrow to vortex");
        let multi_vx_dtype = multi_vx_arr.dtype().clone();
        let mut multi_sink = Vec::new();
        let mut multi_writer = prod_vx_session
            .write_options()
            .include_nested_statistics()
            .writer(&mut multi_sink, multi_vx_dtype);
        multi_writer
            .push(multi_vx_arr)
            .await
            .expect("push multi batch");
        let multi_seal =
            crate::vortex::VortexSeal::new(&prod_schema, "wave-s5-multi".to_owned(), tenant, None);
        let _ = multi_writer
            .finish_with_metadata(multi_seal.segments().expect("multi seal segments"))
            .await
            .expect("finish multi vortex");
        let multi_file_bytes = Bytes::from(multi_sink);
        let multi_path = "warehouse/wave_s5/prod_multi.vortex".to_owned();
        storage
            .objects()
            .put(
                &Path::from(multi_path.as_str()),
                multi_file_bytes.clone().into(),
            )
            .await
            .expect("put multi vortex file");

        // 3c. Cross-query warm buffer reuse through real tenant_reads() scans:
        //     Scan 1 warms the shared DecodeBufferDepot; Scan 2 (brand-new VortexSource
        //     + DataSourceExec) achieves 0 backing allocations and >0 pool hits!
        warehouse_depot.trim();
        warehouse_depot.reset_stats();
        let run_full_scan = || {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                tenant,
                &prod_schema,
                true,
                Some(1),
            );
            let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
                datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
                source,
            )
            .with_file(PartitionedFile::new(
                multi_path.clone(),
                u64::try_from(multi_file_bytes.len()).expect("len"),
            ))
            .build();
            DataSourceExec::from_data_source(config)
        };
        let q1_exec: Arc<dyn ExecutionPlan> = run_full_scan();
        let q1_batches = datafusion::physical_plan::collect(
            Arc::clone(&q1_exec),
            datafusion::prelude::SessionContext::new().task_ctx(),
        )
        .await
        .expect("full scan 1");
        assert_eq!(
            q1_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
            multi_total_rows
        );
        drop(q1_batches);
        drop(q1_exec);
        let q1_stats = warehouse_depot.stats();
        assert!(
            q1_stats.backing_alloc_calls > 0 && q1_stats.retained_bytes > 0,
            "cold scan 1 must populate shared DecodeBufferDepot (got {q1_stats:?})"
        );
        assert_eq!(
            warehouse_depot.reserved_bytes(),
            warehouse_depot.max_retained_bytes(),
            "active warehouse depot must reserve its full configured capacity"
        );

        warehouse_depot.reset_stats();
        let q2_exec: Arc<dyn ExecutionPlan> = run_full_scan();
        let q2_batches = datafusion::physical_plan::collect(
            Arc::clone(&q2_exec),
            datafusion::prelude::SessionContext::new().task_ctx(),
        )
        .await
        .expect("full scan 2");
        assert_eq!(
            q2_batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
            multi_total_rows
        );
        drop(q2_batches);
        drop(q2_exec);
        let q2_stats = warehouse_depot.stats();
        assert_eq!(
            q2_stats.backing_alloc_calls, 0,
            "warm scan 2 over shared DecodeBufferDepot must perform 0 backing allocations (got {q2_stats:?})"
        );
        assert!(
            q2_stats.pool_hits > 0,
            "warm scan 2 must reuse parked decode buffers from DecodeBufferDepot (got {q2_stats:?})"
        );
        assert_eq!(
            warehouse_depot.reserved_bytes(),
            warehouse_depot.max_retained_bytes(),
            "scan 2 drop must keep depot capacity reservation active"
        );

        // 3d. Automatic pressure-triggered trim BEFORE OOM: with warm decode
        //     buffers parked in warehouse_depot, exhaust remaining Oracle
        //     headroom so the next try_reserve_metadata only fits if the
        //     resource governor auto-trims the depot!
        let warehouse_meta = storage
            .metadata_resources()
            .expect("warehouse metadata resources");
        let parked_before_pressure = warehouse_depot.reserved_bytes();
        assert!(parked_before_pressure > 0);
        let snap_before = warehouse_meta
            .snapshot()
            .expect("warehouse snapshot before pressure");
        let managed_cap = snap_before.plan.managed_memory_bytes;
        let headroom = managed_cap.saturating_sub(snap_before.governed_memory_used_bytes);
        let squeeze_filler = if headroom > 0 {
            Some(
                warehouse_meta
                    .try_reserve_metadata(headroom)
                    .expect("reserve remaining governed headroom"),
            )
        } else {
            None
        };
        assert_eq!(
            warehouse_depot.reserved_bytes(),
            parked_before_pressure,
            "filling free headroom must not trim the decode depot prematurely"
        );
        // Requesting `parked_before_pressure` now exceeds oracle_cap unless the
        // governor trims the parked decode depot before returning OOM.
        let pressure_res = warehouse_meta
            .try_reserve_metadata(parked_before_pressure)
            .expect("pressure-triggered auto-trim must reclaim parked depot buffers before OOM");
        assert_eq!(
            warehouse_depot.stats().retained_bytes,
            0,
            "auto-trim under memory pressure must release parked decode buffers"
        );
        assert_eq!(
            warehouse_depot.reserved_bytes(),
            0,
            "auto-trim under memory pressure must release depot MetadataReservation"
        );
        drop(pressure_res);
        drop(squeeze_filler);

        // 3e. Real unfinished mid-stream production scan cancellation: open a
        //     real DataSourceExec stream through tenant_reads(), pull 1 batch so
        //     unread rows remain in the file, assert nonzero depot allocations
        //     while the stream is live, drop the unfinished stream mid-scan so
        //     in-flight buffers return to the depot, then trim and verify 100%
        //     of backing allocations are freed.
        warehouse_depot.trim();
        warehouse_depot.reset_stats();
        let scan_source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &prod_schema,
            true,
            Some(1),
        );
        let scan_config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
            Arc::clone(&scan_source),
        )
        .with_file(PartitionedFile::new(
            multi_path,
            u64::try_from(multi_file_bytes.len()).expect("len"),
        ))
        .build();
        let scan_exec: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(scan_config);
        let task_ctx = datafusion::prelude::SessionContext::new().task_ctx();
        let mut stream = scan_exec.execute(0, task_ctx).expect("execute scan stream");
        let first_batch = stream
            .next()
            .await
            .expect("stream yields at least one batch")
            .expect("first batch ok");
        assert!(
            first_batch.num_rows() > 0 && first_batch.num_rows() < multi_total_rows,
            "mid-stream cancel must stop with unread rows remaining (got {} of {multi_total_rows})",
            first_batch.num_rows()
        );
        let live_stats = warehouse_depot.stats();
        assert!(
            live_stats.backing_alloc_calls > 0,
            "live production VortexSource stream must allocate decode buffers through the shared depot (got {live_stats:?})"
        );
        drop(first_batch);
        drop(stream);
        drop(scan_exec);
        drop(scan_source);
        let post_cancel_stats = warehouse_depot.stats();
        assert!(
            post_cancel_stats.retained_bytes > 0,
            "dropping unfinished scan must return in-flight decode buffers to the shared depot (stats={post_cancel_stats:?})"
        );
        assert_eq!(
            warehouse_depot.reserved_bytes(),
            warehouse_depot.max_retained_bytes(),
            "dropping unfinished scan must keep active depot capacity reservation governed"
        );
        warehouse_depot.trim();
        let prod_cancel_trimmed = warehouse_depot.stats();
        assert_eq!(
            prod_cancel_trimmed.retained_bytes, 0,
            "trimming shared depot after cancelled scan must release 100% of retained buffers (stats={prod_cancel_trimmed:?})"
        );
        assert_eq!(warehouse_depot.reserved_bytes(), 0);
        assert!(prod_cancel_trimmed.backing_alloc_calls > 0);
        assert_eq!(
            prod_cancel_trimmed.backing_dealloc_calls, prod_cancel_trimmed.backing_alloc_calls,
            "trimming shared depot after cancelled scan must deallocate every backing allocation"
        );

        // 3f. Scribe-only staged follower cross-query warm reuse: on a
        //     Scribe-only resource root (`oracle_enabled == false`), consecutive
        //     `HotObjects::Staged` scans must govern parked decode buffers under
        //     the shared cap and achieve 0 backing allocations on Query 2!
        let staged_file_path = dir.path().join("staged_scribe_only.vortex");
        std::fs::write(&staged_file_path, &multi_file_bytes).expect("write staged vortex file");
        let scribe_only_runtime = crate::resources::BifrostRuntimeResources::composed_for_test(
            512 << 20,
            512 << 20,
            [crate::resources::BifrostRole::Scribe],
        );
        let scribe_only_depot = scribe_only_runtime
            .scribe()
            .expect("scribe-only role")
            .decode_depot();
        let run_staged_scan = || -> Arc<dyn ExecutionPlan> {
            let source = vortex_source_with_options(
                &HotObjects::Staged {
                    lease: None,
                    decode_depot: Some(scribe_only_depot.clone()),
                },
                tenant,
                &prod_schema,
                false,
                Some(1),
            );
            let config = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
                datafusion::execution::object_store::ObjectStoreUrl::local_filesystem(),
                source,
            )
            .with_file(PartitionedFile::new(
                staged_file_path.to_string_lossy().into_owned(),
                u64::try_from(multi_file_bytes.len()).expect("len"),
            ))
            .build();
            DataSourceExec::from_data_source(config)
        };
        let staged_q1_exec = run_staged_scan();
        let staged_q1_batches = datafusion::physical_plan::collect(
            Arc::clone(&staged_q1_exec),
            datafusion::prelude::SessionContext::new().task_ctx(),
        )
        .await
        .expect("scribe-only staged scan 1");
        assert_eq!(
            staged_q1_batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            multi_total_rows
        );
        drop(staged_q1_batches);
        drop(staged_q1_exec);
        let staged_q1_stats = scribe_only_depot.stats();
        assert!(
            staged_q1_stats.backing_alloc_calls > 0 && staged_q1_stats.retained_bytes > 0,
            "Scribe-only staged scan 1 must populate shared depot without Oracle-role rejection (got {staged_q1_stats:?})"
        );
        assert_eq!(
            scribe_only_depot.reserved_bytes(),
            scribe_only_depot.max_retained_bytes(),
            "Scribe-only staged scan 1 must govern depot capacity on shared ledger"
        );

        scribe_only_depot.reset_stats();
        let staged_q2_exec = run_staged_scan();
        let staged_q2_batches = datafusion::physical_plan::collect(
            Arc::clone(&staged_q2_exec),
            datafusion::prelude::SessionContext::new().task_ctx(),
        )
        .await
        .expect("scribe-only staged scan 2");
        assert_eq!(
            staged_q2_batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            multi_total_rows
        );
        drop(staged_q2_batches);
        drop(staged_q2_exec);
        let staged_q2_stats = scribe_only_depot.stats();
        assert_eq!(
            staged_q2_stats.backing_alloc_calls, 0,
            "Scribe-only staged scan 2 must reuse warm depot buffers with 0 backing allocations (got {staged_q2_stats:?})"
        );
        assert!(
            staged_q2_stats.pool_hits > 0,
            "Scribe-only staged scan 2 must hit warm depot buffers (got {staged_q2_stats:?})"
        );
        drop(scribe_only_runtime);
        assert_eq!(
            scribe_only_depot.stats().retained_bytes,
            0,
            "dropping Scribe-only runtime without trim() must release all parked buffers"
        );
    }

    /// Encodes raw UTF-8 or binary dictionary values into Vortex's front-coded
    /// wire representation (32-entry restart blocks, single-byte `< 127` prefix
    /// or `[127][decimal][0x1F]` extended prefix, prefix reset on NULLs).
    fn encode_front_coded_test_bytes(
        values: &[Option<&[u8]>],
        is_binary: bool,
    ) -> vortex::array::ArrayRef {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(values.len());
        let mut prev: Option<&[u8]> = None;
        for (idx, val) in values.iter().enumerate() {
            let Some(cur) = val else {
                encoded.push(None);
                prev = None;
                continue;
            };
            if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                encoded.push(Some(cur.to_vec()));
            } else if let Some(p) = prev {
                let mut shared = p.iter().zip(cur.iter()).take_while(|(a, b)| a == b).count();
                if !is_binary {
                    let cur_str = std::str::from_utf8(cur).expect("valid utf8 test entry");
                    while shared > 0 && !cur_str.is_char_boundary(shared) {
                        shared -= 1;
                    }
                }
                let mut buf = Vec::new();
                if shared < 127 {
                    buf.push(u8::try_from(shared).expect("shared fits u8"));
                } else {
                    buf.push(127_u8);
                    buf.extend_from_slice(shared.to_string().as_bytes());
                    buf.push(0x1F_u8);
                }
                buf.extend_from_slice(&cur[shared..]);
                encoded.push(Some(buf));
            } else {
                let mut buf = Vec::with_capacity(cur.len() + 1);
                buf.push(0_u8);
                buf.extend_from_slice(cur);
                encoded.push(Some(buf));
            }
            prev = Some(cur);
        }

        let all_some = values.iter().all(Option::is_some);
        if is_binary {
            if all_some {
                VarBinViewArray::from_iter_bin(encoded.iter().map(|b| b.as_deref().expect("some")))
                    .into_array()
            } else {
                VarBinViewArray::from_iter_nullable_bin(encoded.iter().map(Option::as_deref))
                    .into_array()
            }
        } else if all_some {
            VarBinViewArray::from_iter_str(
                encoded.iter().map(|b| {
                    std::str::from_utf8(b.as_deref().expect("some")).expect("encoded utf8")
                }),
            )
            .into_array()
        } else {
            VarBinViewArray::from_iter_nullable_str(encoded.iter().map(|opt| {
                opt.as_deref()
                    .map(|b| std::str::from_utf8(b).expect("encoded utf8"))
            }))
            .into_array()
        }
    }

    /// Persists a real front-coded dictionary encoded with `OnPair` and `Pco`
    /// children (`codes`, `codes_offsets`, `uncompressed_lengths`) into a
    /// tagged Vortex buffer and scans it back, asserting the persisted encoding
    /// tree is `OnPair` with `Pco` children.
    async fn persist_front_coded_onpair_pco(
        session: &VortexSession,
        values: &[Option<&[u8]>],
        is_binary: bool,
        path_str: &'static str,
        seg_id: u32,
    ) -> vortex::array::ArrayRef {
        use futures_util::TryStreamExt as _;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::PrimitiveArray;
        use vortex::encodings::pco::Pco;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

        let mut build_ctx = session.create_execution_ctx();
        let fc_arr = encode_front_coded_test_bytes(values, is_binary);
        let onpair_raw =
            vortex_onpair::onpair_compress(&fc_arr, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
                .expect("compress front-coded dictionary with OnPair");
        let op = onpair_raw
            .as_opt::<OnPair>()
            .expect("compressed array must be OnPair");

        let codes_prim = op
            .codes()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("materialize OnPair codes");
        let offsets_prim = op
            .codes_offsets()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("materialize OnPair codes_offsets");
        let lengths_prim = op
            .uncompressed_lengths()
            .clone()
            .execute::<PrimitiveArray>(&mut build_ctx)
            .expect("materialize OnPair uncompressed_lengths");

        let pco_codes = Pco::from_primitive(codes_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("compress OnPair codes with PCO")
            .into_array();
        let pco_offsets = Pco::from_primitive(offsets_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("compress OnPair codes_offsets with PCO")
            .into_array();
        let pco_lengths = Pco::from_primitive(lengths_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("compress OnPair uncompressed_lengths with PCO")
            .into_array();

        let onpair_pco = OnPair::try_new(
            op.dtype().clone(),
            op.dict_bytes_handle().clone(),
            op.dict_offsets().clone(),
            pco_codes,
            pco_offsets,
            pco_lengths,
            op.array_validity().clone(),
        )
        .expect("build OnPair array with PCO children")
        .into_array();

        let mut buf = Vec::new();
        session
            .write_options()
            .with_strategy(Arc::new(FlatLayoutStrategy::default()))
            .write(&mut buf, onpair_pco.to_array_stream())
            .await
            .expect("persist OnPair+PCO front-coded dictionary");
        let tagged = SegmentExternalOwner::tag_buffer(
            ByteBuffer::from(buf),
            SegmentIdentity {
                tenant_id: *FIXTURE_TENANT,
                object: ObjectIdentity::from_path(path_str, None),
                segment_id: seg_id,
            },
            *blake3::hash(path_str.as_bytes()).as_bytes(),
        );
        let opened = session
            .open_options()
            .open_buffer(tagged)
            .expect("open persisted OnPair+PCO dictionary");
        let mut stream = opened
            .scan()
            .expect("scan persisted OnPair+PCO dictionary")
            .into_array_stream()
            .expect("stream persisted OnPair+PCO dictionary");
        let persisted = stream
            .try_next()
            .await
            .expect("read persisted OnPair+PCO chunk")
            .expect("persisted OnPair+PCO chunk present");

        let persisted_op = persisted
            .as_opt::<OnPair>()
            .expect("persisted front-coded dictionary must remain OnPair");
        assert!(
            persisted_op.codes().is::<Pco>(),
            "persisted OnPair codes child must be PCO"
        );
        assert!(
            persisted_op.codes_offsets().is::<Pco>(),
            "persisted OnPair codes_offsets child must be PCO"
        );
        assert!(
            persisted_op.uncompressed_lengths().is::<Pco>(),
            "persisted OnPair uncompressed_lengths child must be PCO"
        );
        persisted
    }

    /// Physical work budget gate for compressed (`OnPair` + `Pco`) front-coded
    /// restart-block resolution:
    /// - Persists real `OnPair`+`Pco` front-coded dictionaries (asserting the
    ///   actual encoding tree) at small (1,024) and large (65,536) cardinality
    ///   with identical target blocks.
    /// - Asserts `<= 32` decoded OnPair views per call and bounded Vortex
    ///   decode allocator bytes independent of dictionary cardinality (fails if
    ///   full-array `raw_encoded.execute()` is restored).
    /// - Exercises `K=10` and `K=1010` (`LIMIT 10 OFFSET 1000`) equal-count
    ///   lexical ASC/DESC ties across multiple persisted dictionaries through
    ///   the production `CompactHashBucketTable::resolve_exact_top_k_with_ctx`.
    /// - Covers NULL, empty string, and binary values plus `admit_scratch`
    ///   refusal before decode allocation with clean reservation release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compressed_restart_resolution_physical_work_budget() {
        use std::collections::HashMap;

        use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool};
        use vortex::array::memory::RecyclingBufferAllocator;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        use crate::oracle::fused::dictionary::countwalk::{
            CompactFingerprintCollector, CompactHashBucketTable, DictGroupAggKind, DictTopKSpec,
            DictValuesSlice,
        };
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::test_support::count_thread_allocation_stats;
        use crate::oracle::memory::TrackedReservation;

        const SMALL_N: usize = 1_024;
        const LARGE_N: usize = 65_536;

        let build_session = oracle_vortex_session();
        let make_url = |i: usize| -> String {
            format!(
                "https://news.example.org/section-{:03}/block-{:04}/article-{:05}?utm=fc_restart",
                i / 512,
                i / FRONT_CODE_BLOCK_SIZE,
                i,
            )
        };
        let small_owned: Vec<String> = (0..SMALL_N).map(make_url).collect();
        let large_owned: Vec<String> = (0..LARGE_N).map(make_url).collect();
        let small_refs: Vec<Option<&[u8]>> =
            small_owned.iter().map(|s| Some(s.as_bytes())).collect();
        let large_refs: Vec<Option<&[u8]>> =
            large_owned.iter().map(|s| Some(s.as_bytes())).collect();

        let small_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &small_refs,
            false,
            "warehouse/fc_restart/small_onpair_pco.vortex",
            1,
        )
        .await;
        let large_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &large_refs,
            false,
            "warehouse/fc_restart/large_onpair_pco.vortex",
            2,
        )
        .await;

        let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let pool = RecordingMemoryPool::new(128 << 20);
        let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
        let attempt = VortexAttemptContext::new();
        attempt.bind(None, Some(Arc::clone(&pool_dyn)));
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            attempt,
            Arc::new(RwLock::new(HashMap::new())),
        );

        let mut build_ctx = build_session.create_execution_ctx();
        let small_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&small_persisted, &mut build_ctx)
            .expect("build small compressed fingerprint entry");
        let large_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&large_persisted, &mut build_ctx)
            .expect("build large compressed fingerprint entry");

        // 1. Physical work budget: resolving identical cold restart blocks in
        //    small vs 64x-larger OnPair+PCO dictionaries must decode <= 32
        //    views per call and NOT scale linearly with dictionary cardinality
        //    under BOTH Vortex buffer allocation AND process global allocator
        //    accounting (which captures PCO Vec EOF padding and scratch).
        let cold_block_codes: [u32; 6] = [0, 33, 239, 527, 992, 1023];

        let small_alloc = RecyclingBufferAllocator::new(0);
        let mut small_ctx = build_session
            .fork()
            .with_allocator(small_alloc.as_allocator_ref())
            .create_execution_ctx();
        let mut scratch = Vec::with_capacity(256);
        let ((), small_proc_alloc) = count_thread_allocation_stats(|| {
            for &code in &cold_block_codes {
                let ok = small_entry
                    .resolve_entry_bytes_into(code, &mut scratch, &mut small_ctx, &mut |_| Ok(()))
                    .expect("resolve small cold target block");
                assert!(ok);
                assert_eq!(scratch.as_slice(), small_owned[code as usize].as_bytes());
            }
        });
        let small_stats = small_alloc.stats();

        let pool_before_large_cold = pool.reserved();
        let large_alloc = RecyclingBufferAllocator::new(0);
        let mut large_ctx = build_session
            .fork()
            .with_allocator(large_alloc.as_allocator_ref())
            .create_execution_ctx();
        scratch.clear();
        let ((), large_proc_alloc) = count_thread_allocation_stats(|| {
            for &code in &cold_block_codes {
                let ok = large_entry
                    .resolve_entry_bytes_into(code, &mut scratch, &mut large_ctx, &mut |_| Ok(()))
                    .expect("resolve large cold target block");
                assert!(ok);
                assert_eq!(scratch.as_slice(), large_owned[code as usize].as_bytes());
            }
        });
        let large_stats = large_alloc.stats();
        let large_memo_charged = large_entry.memo_charged_bytes();
        assert!(
            large_memo_charged > 0,
            "cold compressed block resolves must populate the durable restart-block memo"
        );
        assert_eq!(
            pool.reserved(),
            pool_before_large_cold.saturating_add(large_memo_charged),
            "retained memoized restart blocks must remain durably charged in the memory pool"
        );

        assert_eq!(small_entry.resolve_block_calls(), cold_block_codes.len());
        assert_eq!(large_entry.resolve_block_calls(), cold_block_codes.len());
        assert!(
            small_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
            "small OnPair+PCO resolve must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call, got {}",
            small_entry.max_decoded_compressed_views_per_call()
        );
        assert!(
            large_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
            "large OnPair+PCO resolve must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call, got {}",
            large_entry.max_decoded_compressed_views_per_call()
        );
        assert!(
            large_stats.requested_bytes <= small_stats.requested_bytes.saturating_mul(4),
            "64x larger OnPair+PCO dictionary Vortex decode bytes must not scale linearly with cardinality (small={small_stats:?}, large={large_stats:?})"
        );
        let small_proc_bytes = small_proc_alloc
            .allocated_bytes
            .saturating_add(small_proc_alloc.reallocated_bytes);
        let large_proc_bytes = large_proc_alloc
            .allocated_bytes
            .saturating_add(large_proc_alloc.reallocated_bytes);
        assert!(
            small_proc_bytes > 0 && large_proc_bytes > 0,
            "process allocator accounting must observe real OnPair+PCO decode work (small={small_proc_alloc:?}, large={large_proc_alloc:?})"
        );
        assert!(
            large_proc_bytes <= small_proc_bytes.saturating_mul(4),
            "64x larger OnPair+PCO dictionary process allocator bytes must not scale linearly with cardinality (small={small_proc_alloc:?}, large={large_proc_alloc:?})"
        );
        assert!(
            large_stats.backing_alloc_bytes < (LARGE_N as u64) * 16,
            "large OnPair+PCO resolve must stay far below a single full-dictionary VarBinView materialization (large={large_stats:?})"
        );

        // 1b. Bounded restart-block memoization: repeating the same codes AND
        //     resolving sibling codes inside already-decoded 32-entry restart
        //     blocks must perform 0 additional OnPair+PCO decodes, 0 Vortex
        //     buffer allocations, and 0 process heap allocations.
        let views_after_cold = large_entry.decoded_compressed_views();
        let repeat_alloc = RecyclingBufferAllocator::new(0);
        let mut repeat_ctx = build_session
            .fork()
            .with_allocator(repeat_alloc.as_allocator_ref())
            .create_execution_ctx();
        let repeat_and_sibling_codes: [u32; 12] =
            [0, 1, 15, 31, 32, 33, 47, 63, 224, 239, 255, 1023];
        let ((), repeat_proc_alloc) = count_thread_allocation_stats(|| {
            for &code in &repeat_and_sibling_codes {
                let ok = large_entry
                    .resolve_entry_bytes_into(code, &mut scratch, &mut repeat_ctx, &mut |_| Ok(()))
                    .expect("resolve memoized repeat/sibling code");
                assert!(ok);
                assert_eq!(scratch.as_slice(), large_owned[code as usize].as_bytes());
            }
        });
        assert_eq!(
            large_entry.decoded_compressed_views(),
            views_after_cold,
            "memoized repeat and sibling-in-block resolutions must decode 0 additional compressed views"
        );
        let repeat_vortex_stats = repeat_alloc.stats();
        assert_eq!(
            repeat_vortex_stats.backing_alloc_calls, 0,
            "memoized repeat and sibling resolutions must issue 0 Vortex decode allocations (got {repeat_vortex_stats:?})"
        );
        assert_eq!(
            repeat_proc_alloc.total_calls(),
            0,
            "memoized repeat and sibling resolutions with reusable scratch must perform 0 process heap allocations (got {repeat_proc_alloc:?})"
        );

        // Also verify late blocks near the middle and end of the 65,536-entry dictionary.
        for &late_code in &[32_768_u32, 32_799_u32, 65_504_u32, 65_535_u32] {
            let ok = large_entry
                .resolve_entry_bytes_into(late_code, &mut scratch, &mut large_ctx, &mut |_| Ok(()))
                .expect("resolve late large block");
            assert!(ok);
            assert_eq!(
                scratch.as_slice(),
                large_owned[late_code as usize].as_bytes()
            );
        }
        assert!(
            large_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
            "late large OnPair+PCO blocks must materialize <= {FRONT_CODE_BLOCK_SIZE} views per call"
        );

        // 2. K=10 and K=1010 (LIMIT 10 OFFSET 1000) equal-count lexical ASC/DESC
        //    tie resolution across multiple persisted OnPair+PCO dictionaries.
        let dict_a_owned: Vec<String> = (0..700)
            .map(|i| format!("https://tie.example.org/shared-a/key-{i:04}"))
            .collect();
        let dict_b_owned: Vec<String> = (0..700)
            .map(|i| {
                if i < 100 {
                    // Overlap first 100 keys with dict_a to exercise cross-dict aggregation.
                    dict_a_owned[i].clone()
                } else {
                    format!("https://tie.example.org/shared-b/key-{i:04}")
                }
            })
            .collect();
        let dict_a_refs: Vec<Option<&[u8]>> =
            dict_a_owned.iter().map(|s| Some(s.as_bytes())).collect();
        let dict_b_refs: Vec<Option<&[u8]>> =
            dict_b_owned.iter().map(|s| Some(s.as_bytes())).collect();
        let dict_a_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &dict_a_refs,
            false,
            "warehouse/fc_restart/tie_dict_a.vortex",
            3,
        )
        .await;
        let dict_b_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &dict_b_refs,
            false,
            "warehouse/fc_restart/tie_dict_b.vortex",
            4,
        )
        .await;
        let dict_a_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&dict_a_persisted, &mut build_ctx)
            .expect("build tie dict_a fingerprint entry");
        let dict_b_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&dict_b_persisted, &mut build_ctx)
            .expect("build tie dict_b fingerprint entry");

        let mut expected_counts: HashMap<Vec<u8>, u64> = HashMap::new();
        let mut codes_a = Vec::new();
        for (i, s) in dict_a_owned.iter().enumerate() {
            let reps: usize = if i < 5 { 5 } else { 2 };
            for _ in 0..reps {
                codes_a.push(u32::try_from(i).expect("code fits u32"));
            }
            *expected_counts.entry(s.as_bytes().to_vec()).or_insert(0) += reps as u64;
        }
        let mut codes_b = Vec::new();
        for (i, s) in dict_b_owned.iter().enumerate() {
            let reps: usize = if i < 100 { 1 } else { 2 };
            for _ in 0..reps {
                codes_b.push(u32::try_from(i).expect("code fits u32"));
            }
            *expected_counts.entry(s.as_bytes().to_vec()).or_insert(0) += reps as u64;
        }

        let aggs = vec![DictGroupAggKind::CountStar];
        let mut counter_a = SliceCodeCounter::default();
        counter_a.prepare_for_dict(dict_a_owned.len());
        counter_a
            .consume_tile(PrimitiveTile {
                values: &codes_a,
                validity: TileValidity::AllValid,
            })
            .expect("count dict_a codes");
        let mut counter_b = SliceCodeCounter::default();
        counter_b.prepare_for_dict(dict_b_owned.len());
        counter_b
            .consume_tile(PrimitiveTile {
                values: &codes_b,
                validity: TileValidity::AllValid,
            })
            .expect("count dict_b codes");

        let topk_pool = RecordingMemoryPool::new(64 << 20);
        let topk_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&topk_pool) as Arc<dyn MemoryPool>;
        let mut collector = CompactFingerprintCollector::new(&aggs, 1);
        let mut col_res = TrackedReservation::new("fc_restart_topk_col", &topk_pool_dyn);
        collector
            .consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_a_entry)),
                &counter_a,
                None,
                Some((&mut col_res, 0)),
            )
            .expect("collect dict_a");
        collector
            .consume_live_codes_with_reservation(
                DictValuesSlice::FrontCodedFingerprints(Arc::clone(&dict_b_entry)),
                &counter_b,
                None,
                Some((&mut col_res, 0)),
            )
            .expect("collect dict_b");
        let (reg, parts, _, _) = collector.into_parts();
        let regs = vec![reg];
        let chunks = vec![(0_u32, parts.into_iter().next().expect("part 0"))];
        let mut tbl = CompactHashBucketTable::new();
        let mut tbl_res = TrackedReservation::new("fc_restart_topk_tbl", &topk_pool_dyn);
        tbl.ingest_partition(&chunks, &mut tbl_res, 0, None)
            .expect("ingest multi-dict partition");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("cnt", DataType::Int64, false),
        ]));
        for (limit, key_desc) in [
            (10_usize, false),
            (10_usize, true),
            (1_010, false),
            (1_010, true),
        ] {
            dict_a_entry.reset_resolve_block_calls();
            dict_b_entry.reset_resolve_block_calls();
            let mut resolve_ctx = build_session.create_execution_ctx();
            let top_k_spec = DictTopKSpec {
                limit,
                count_agg_idx: 0,
                key_tie_break: Some((key_desc, false)),
            };
            let (cands, cands_res) = tbl
                .extract_top_k_candidates_with_ctx(
                    crate::oracle::fused::dictionary::countwalk::CompactCandidateExtractCtx {
                        part_chunks: &chunks,
                        workers: &regs,
                        spec: top_k_spec,
                        global_floor: None,
                        cancel: None,
                        pool: &topk_pool_dyn,
                        exec_ctx: Some(&mut resolve_ctx),
                        render_metrics: None,
                    },
                )
                .expect("extract exact top-k candidates");
            let mut out_res = TrackedReservation::new("fc_restart_topk_out", &topk_pool_dyn);
            let batch =
                crate::oracle::fused::dictionary::countwalk::reduce_and_emit_compact_top_k_candidates(
                    cands,
                    cands_res,
                    crate::oracle::fused::dictionary::countwalk::CompactLateReduceCtx {
                        workers: &regs,
                        opts: &crate::oracle::fused::dictionary::countwalk::CompactEmitOpts {
                            total_null_count: 0,
                            has_null_group: false,
                            aggs: &aggs,
                            top_k: top_k_spec,
                            output_schema: &out_schema,
                            key_output_type: &DataType::Utf8,
                        },
                        exec_ctx: Some(&mut resolve_ctx),
                        cancel: None,
                        pool: &topk_pool_dyn,
                        render_metrics: None,
                    },
                    &mut out_res,
                )
                .expect("reduce exact top-k ties");

            let mut expected: Vec<(Vec<u8>, u64)> = expected_counts
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect();
            expected.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| {
                    if key_desc {
                        b.0.cmp(&a.0)
                    } else {
                        a.0.cmp(&b.0)
                    }
                })
            });
            expected.truncate(limit);

            let key_col = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("utf8");
            let cnt_col = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let mut actual: Vec<(Vec<u8>, u64)> = (0..batch.num_rows())
                .map(|i| {
                    (
                        key_col.value(i).as_bytes().to_vec(),
                        u64::try_from(cnt_col.value(i)).expect("non-negative count"),
                    )
                })
                .collect();
            actual.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| {
                    if key_desc {
                        b.0.cmp(&a.0)
                    } else {
                        a.0.cmp(&b.0)
                    }
                })
            });
            assert_eq!(
                actual, expected,
                "exact top-K winners mismatch for limit={limit} key_desc={key_desc}"
            );
            assert!(
                dict_a_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
                "dict_a top-K resolution must decode <= {FRONT_CODE_BLOCK_SIZE} views per call"
            );
            assert!(
                dict_b_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE,
                "dict_b top-K resolution must decode <= {FRONT_CODE_BLOCK_SIZE} views per call"
            );
            drop(batch);
            drop(out_res);
        }
        drop(tbl);
        drop(tbl_res);
        drop(chunks);
        drop(regs);
        drop(col_res);
        assert_eq!(
            topk_pool.reserved(),
            0,
            "all top-K pool reservations must release cleanly"
        );

        // 3. NULL, empty string, and binary values in persisted OnPair+PCO
        //    front-coded dictionaries.
        let mut nullable_utf8_owned: Vec<Option<String>> = Vec::with_capacity(96);
        for i in 0..96 {
            let entry = match i {
                0 | 10 | 64 => None,
                1 | 32 | 65 => Some(String::new()),
                _ => Some(format!(
                    "https://nullable.example.org/p-{:02}/row-{i:03}",
                    i / 16
                )),
            };
            nullable_utf8_owned.push(entry);
        }
        let nullable_utf8_refs: Vec<Option<&[u8]>> = nullable_utf8_owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let nullable_utf8_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &nullable_utf8_refs,
            false,
            "warehouse/fc_restart/nullable_utf8_onpair_pco.vortex",
            5,
        )
        .await;
        let nullable_utf8_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&nullable_utf8_persisted, &mut build_ctx)
            .expect("build nullable utf8 fingerprint entry");
        for (i, expected) in nullable_utf8_owned.iter().enumerate() {
            let code = u32::try_from(i).expect("idx fits u32");
            let ok = nullable_utf8_entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
                .expect("resolve nullable utf8 entry");
            match expected {
                None => assert!(!ok, "NULL code {i} must resolve to Ok(false)"),
                Some(s) => {
                    assert!(ok, "valid code {i} must resolve to Ok(true)");
                    assert_eq!(scratch.as_slice(), s.as_bytes());
                }
            }
        }
        assert!(
            !nullable_utf8_entry
                .resolve_entry_bytes_into(999, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
                .expect("OOB code returns Ok(false)")
        );
        assert!(
            nullable_utf8_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE
        );

        let mut nullable_bin_owned: Vec<Option<Vec<u8>>> = Vec::with_capacity(96);
        for i in 0..96_u8 {
            let entry = match i {
                0 | 17 => None,
                1 | 32 => Some(Vec::new()),
                _ => Some(vec![0x00, 0xFF, 0xFE, 0x80, i / 8, i, 0x7F, 0x81]),
            };
            nullable_bin_owned.push(entry);
        }
        let nullable_bin_refs: Vec<Option<&[u8]>> =
            nullable_bin_owned.iter().map(Option::as_deref).collect();
        let nullable_bin_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &nullable_bin_refs,
            true,
            "warehouse/fc_restart/nullable_bin_onpair_pco.vortex",
            6,
        )
        .await;
        let nullable_bin_entry = fc_cache
            .decode_front_coded_fingerprints_sync(&nullable_bin_persisted, &mut build_ctx)
            .expect("build nullable binary fingerprint entry");
        for (i, expected) in nullable_bin_owned.iter().enumerate() {
            let code = u32::try_from(i).expect("idx fits u32");
            let ok = nullable_bin_entry
                .resolve_entry_bytes_into(code, &mut scratch, &mut build_ctx, &mut |_| Ok(()))
                .expect("resolve nullable binary entry");
            match expected {
                None => assert!(!ok, "NULL binary code {i} must resolve to Ok(false)"),
                Some(bytes) => {
                    assert!(ok, "valid binary code {i} must resolve to Ok(true)");
                    assert_eq!(scratch.as_slice(), bytes.as_slice());
                }
            }
        }
        assert!(
            nullable_bin_entry.max_decoded_compressed_views_per_call() <= FRONT_CODE_BLOCK_SIZE
        );

        // 4. `admit_scratch` refusal BEFORE compressed decode allocation with
        //    clean reservation release (use a cold unmemoized block).
        let cold_refusal_code: u32 = 10_015;
        let tight_pool = RecordingMemoryPool::new(64);
        let tight_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
        let tight_res =
            MemoryConsumer::new("fc_restart_refusal_before_decode").register(&tight_pool_dyn);
        let refusal_alloc = RecyclingBufferAllocator::new(0);
        let mut refusal_ctx = build_session
            .fork()
            .with_allocator(refusal_alloc.as_allocator_ref())
            .create_execution_ctx();
        let views_before = large_entry.decoded_compressed_views();
        let mut tight_scratch = Vec::new();
        let err = large_entry
            .resolve_entry_bytes_into(
                cold_refusal_code,
                &mut tight_scratch,
                &mut refusal_ctx,
                &mut |needed| {
                    tight_res
                        .try_resize(needed)
                        .map_err(|e| vortex::error::vortex_err!("{e}"))
                },
            )
            .expect_err("tight pool must refuse before compressed decode allocation");
        assert!(
            err.to_string().contains("Resources") || err.to_string().contains("Failed to allocate"),
            "unexpected refusal error: {err}"
        );
        let refusal_stats = refusal_alloc.stats();
        assert_eq!(
            refusal_stats.backing_alloc_calls, 0,
            "refusal must occur BEFORE any OnPair/PCO Vortex buffer allocation (got {refusal_stats:?})"
        );
        assert_eq!(
            refusal_stats.requested_bytes, 0,
            "refusal must occur BEFORE requesting any decode bytes (got {refusal_stats:?})"
        );
        assert_eq!(
            large_entry.decoded_compressed_views(),
            views_before,
            "refusal must not materialize compressed views"
        );
        drop(tight_res);
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool reservation must release cleanly on refusal"
        );

        // Confirm transient decode reservation shrinks back to `scratch.capacity()`
        // after a successful compressed resolve and releases to 0 on drop.
        let ok_pool = RecordingMemoryPool::new(1 << 20);
        let ok_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&ok_pool) as Arc<dyn MemoryPool>;
        let ok_res = MemoryConsumer::new("fc_restart_transient_shrink").register(&ok_pool_dyn);
        let mut ok_scratch = Vec::new();
        let ok = large_entry
            .resolve_entry_bytes_into(
                cold_refusal_code,
                &mut ok_scratch,
                &mut large_ctx,
                &mut |needed| {
                    ok_res
                        .try_resize(needed)
                        .map_err(|e| vortex::error::vortex_err!("{e}"))
                },
            )
            .expect("resolve with adequate pool");
        assert!(ok);
        assert_eq!(
            ok_res.size(),
            ok_scratch.capacity(),
            "transient compressed view reservation must shrink back to scratch capacity after resolve"
        );
        drop(ok_res);
        assert_eq!(ok_pool.reserved(), 0);

        // Verify all retained fingerprint table + durable restart-block memo
        // reservations release to 0 on drop.
        assert!(
            pool.reserved() > 0,
            "retained entries and restart-block memos must hold positive pool charge before drop"
        );
        drop(nullable_bin_entry);
        drop(nullable_utf8_entry);
        drop(dict_b_entry);
        drop(dict_a_entry);
        drop(large_entry);
        drop(small_entry);
        drop(fc_cache);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping all fingerprint entries and memos must release 100% of pool reservations"
        );

        // 5. Focused RestartBlockMemo accounting: FIFO eviction keeps
        //    collection capacity charged while shrinking only evicted block
        //    bytes, concurrent duplicate insertion releases duplicate block
        //    bytes, and post-reservation abort via PendingRestartBlockGuard
        //    releases pending_slots/pending_bytes cleanly.
        let memo_pool = RecordingMemoryPool::new(8 << 20);
        let memo_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&memo_pool) as Arc<dyn MemoryPool>;
        let memo_res = MemoryConsumer::new("fc_restart_memo_accounting").register(&memo_pool_dyn);
        let memo = std::sync::Mutex::new(RestartBlockMemo::with_reservation(Some(memo_res)));
        let make_block = |payload_len: usize| -> Arc<DecodedRestartBlock> {
            let bytes = vec![b'x'; payload_len].into_boxed_slice();
            let offsets =
                vec![0_u32, u32::try_from(payload_len).expect("len fits u32")].into_boxed_slice();
            let block_bytes = DecodedRestartBlock::block_bytes_for(payload_len, 1);
            Arc::new(DecodedRestartBlock {
                bytes,
                offsets,
                valid_mask: 1,
                block_bytes,
            })
        };

        // Fill to MAX_MEMOIZED_RESTART_BLOCKS + 4 to force 4 FIFO evictions.
        let total_inserts = u32::try_from(MAX_MEMOIZED_RESTART_BLOCKS + 4).expect("fits u32");
        for idx in 0..total_inserts {
            let blk = make_block(64);
            let guard = PendingRestartBlockGuard::try_reserve(&memo, idx, blk.block_bytes)
                .expect("reserve memo slot");
            guard.commit(idx, blk);
        }
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.blocks.len(), MAX_MEMOIZED_RESTART_BLOCKS);
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert!(m.get(0).is_none() && m.get(3).is_none());
            assert!(m.get(4).is_some() && m.get(total_inserts - 1).is_some());
            assert!(m.collection_bytes() > 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }

        // Simulate two concurrent misses racing on the same new block_idx:
        // second commit is a duplicate and must release its duplicate block_bytes.
        let dup_idx = total_inserts + 10;
        let blk_first = make_block(128);
        let blk_second = make_block(128);
        let g1 = PendingRestartBlockGuard::try_reserve(&memo, dup_idx, blk_first.block_bytes)
            .expect("reserve first concurrent miss");
        let g2 = PendingRestartBlockGuard::try_reserve(&memo, dup_idx, blk_second.block_bytes)
            .expect("reserve second concurrent miss");
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 2);
            assert_eq!(m.pending_bytes, blk_first.block_bytes * 2);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }
        g1.commit(dup_idx, blk_first);
        let reserved_after_first = memo_pool.reserved();
        g2.commit(dup_idx, Arc::clone(&blk_second));
        assert_eq!(
            memo_pool.reserved(),
            reserved_after_first.saturating_sub(blk_second.block_bytes),
            "duplicate concurrent commit must release duplicate block_bytes while keeping collection capacity charged"
        );
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }

        // Post-reservation abort: dropping PendingRestartBlockGuard without
        // commit must decrement pending_slots/pending_bytes and shrink pool.
        let abort_idx = total_inserts + 20;
        let abort_bytes = DecodedRestartBlock::block_bytes_for(256, 1);
        let reserved_before_abort = memo_pool.reserved();
        let abort_guard = PendingRestartBlockGuard::try_reserve(&memo, abort_idx, abort_bytes)
            .expect("reserve abortable miss");
        let reserved_with_active = memo_pool.reserved();
        assert!(reserved_with_active >= reserved_before_abort.saturating_add(abort_bytes));
        // Failing a second concurrent `try_reserve` (over byte cap) must NOT
        // drop a bogus guard or disturb the first active guard's pending state.
        assert!(
            PendingRestartBlockGuard::try_reserve(
                &memo,
                abort_idx + 1,
                MAX_MEMOIZED_RESTART_BLOCK_BYTES + 1,
            )
            .is_none()
        );
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 1);
            assert_eq!(m.pending_bytes, abort_bytes);
            assert_eq!(memo_pool.reserved(), reserved_with_active);
        }
        drop(abort_guard);
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }
        drop(memo);
        assert_eq!(
            memo_pool.reserved(),
            0,
            "dropping RestartBlockMemo must release 100% of block + collection capacity reservations"
        );
    }

    /// Verifies that persisted `OnPair`+`Pco` front-coded dictionaries with
    /// high cardinality, long shared prefixes, NULLs, and empty strings stay
    /// strictly on the 16-byte-per-code fingerprint path for eligible grouping
    /// SQL scans with zero `FlatDict` expansion, zero full-string fallback
    /// rows, one cold build + zero warm rebuilds across consecutive queries,
    /// exactly one rebuild per evicted identity after deliberate eviction,
    /// exact result parity (including predicate queries that require string
    /// bytes), and clean reservation settlement on success, cancellation, and
    /// memory-pool refusal.
    #[tokio::test]
    async fn front_coded_predicate_and_grouping_decode_each_dictionary_once() {
        const LONG_PREFIX: &str = "https://telemetry.wyrd.example.org/v1/workspaces/prod-us-east-1/segments/front-coded-shared-prefix/";
        const DIRECT_CARDINALITY: usize = 4_096;
        const SQL_ROWS_PER_SLICE: usize = 8_192;
        const SQL_SLICES: usize = 2;
        const SQL_TOTAL_ROWS: usize = SQL_ROWS_PER_SLICE * SQL_SLICES;
        const SQL_DISTINCT_NON_EMPTY: usize = 2_048;

        // 1. Direct persisted OnPair+PCO front-coded dictionary contract:
        //    16 B/code payload, 1 cold build, 0 warm rebuilds across
        //    independent sessions, 1 rebuild after deliberate eviction, and
        //    clean reservation settlement on success, cancellation, and refusal.
        let build_session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let direct_owned: Vec<Option<String>> = (0..DIRECT_CARDINALITY)
            .map(|i| match i {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("{LONG_PREFIX}direct-entry-{i:05}")),
            })
            .collect();
        let direct_refs: Vec<Option<&[u8]>> = direct_owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted_onpair_pco = persist_front_coded_onpair_pco(
            &build_session,
            &direct_refs,
            false,
            "warehouse/fc_fp_once/direct_onpair_pco.vortex",
            11,
        )
        .await;

        let direct_metadata = crate::resources::OracleResources::for_test().metadata();
        let direct_ledger_baseline = direct_metadata.process_memory_used_bytes();
        let direct_file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let direct_pool = RecordingMemoryPool::new(128 << 20);
        let direct_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&direct_pool) as Arc<dyn MemoryPool>;
        let mut dict_map = HashMap::new();
        dict_map.insert(
            (
                ObjectIdentity::from_path("warehouse/fc_fp_once/direct_onpair_pco.vortex", None),
                11_u32,
            ),
            (701_u32, 0_u32),
        );
        let shared_dict_map = Arc::new(RwLock::new(dict_map));

        let cold_attempt = VortexAttemptContext::new();
        cold_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let cold_fc = FrontCodedDictCache::new(
            Arc::clone(&direct_file_cache),
            cold_attempt,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let mut exec_ctx = build_session.create_execution_ctx();
        let cold_entry = cold_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("cold persisted OnPair+PCO fingerprint build");
        assert_eq!(cold_entry.table.len(), DIRECT_CARDINALITY);
        let expected_table_bytes = std::mem::size_of::<
            crate::storage::file_cache::DictFingerprintTable,
        >() + DIRECT_CARDINALITY * std::mem::size_of::<[u64; 2]>()
            + DIRECT_CARDINALITY.div_ceil(8);
        assert_eq!(
            cold_entry.table.retained_bytes(),
            expected_table_bytes,
            "fingerprint table payload must be exact 16 B/code plus 1-bit validity mask"
        );
        let expected_entry_bytes = FrontCodedFingerprintsStore::entry_charged_bytes(
            expected_table_bytes,
            usize::try_from(persisted_onpair_pco.nbytes()).unwrap_or(0),
        );
        let expected_resident_bytes =
            expected_entry_bytes.saturating_add(FrontCodedFingerprintsStore::map_capacity_bytes(8));
        assert_eq!(
            direct_file_cache
                .front_coded_fingerprints()
                .resident_bytes(),
            expected_resident_bytes,
            "governed cross-query fingerprint store must record exact entry + map capacity bytes"
        );
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes).expect("u64"),
            "OracleMetadataResources ledger must reflect exact resident entry + map capacity bytes"
        );
        assert!(!cold_entry.table.is_valid(0), "code 0 must remain NULL");
        assert_eq!(
            cold_entry.table.fp128(1),
            Some(fp128_bytes(b"")),
            "code 1 must hash empty string accurately"
        );
        assert_eq!(
            cold_entry.table.fp128(2_047),
            Some(fp128_bytes(
                direct_owned[2_047].as_deref().expect("entry").as_bytes()
            )),
            "high-cardinality shared-prefix entry must hash accurately"
        );
        drop(cold_entry);
        assert_eq!(
            direct_pool.reserved(),
            0,
            "cold fingerprint entry drop must settle query pool reservations to 0"
        );

        let direct_after_cold = direct_file_cache.dict_hot_path_stats();
        assert_eq!(direct_after_cold.fingerprint_only_builds, 1);
        assert_eq!(direct_after_cold.flat_dict_builds, 0);
        assert_eq!(direct_after_cold.direct_decode_payload_bytes, 0);
        assert_eq!(direct_after_cold.direct_decode_offset_bytes, 0);

        // Warm cross-query reuse with a brand-new FrontCodedDictCache session: 0 rebuilds.
        // Hold the warm borrower across deliberate eviction and prove its
        // MetadataReservation stays charged until the borrower itself drops.
        let warm_attempt = VortexAttemptContext::new();
        warm_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let warm_fc = FrontCodedDictCache::new(
            Arc::clone(&direct_file_cache),
            warm_attempt,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let warm_entry = warm_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("warm cross-query fingerprint reuse");
        assert_eq!(warm_entry.table.len(), DIRECT_CARDINALITY);
        assert_eq!(direct_pool.reserved(), 0);
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes).expect("u64"),
            "warm cross-query reuse must not add ledger charge"
        );
        let direct_after_warm = direct_file_cache.dict_hot_path_stats();
        assert_eq!(
            direct_after_warm.fingerprint_only_builds, 1,
            "warm cross-query reuse must perform 0 additional fingerprint builds"
        );
        assert_eq!(direct_after_warm.flat_dict_builds, 0);
        assert_eq!(direct_after_warm.direct_decode_payload_bytes, 0);
        assert_eq!(direct_after_warm.direct_decode_offset_bytes, 0);

        // Deliberate eviction while warm borrower is still alive:
        // map capacity is released, while the warm borrower keeps the entry's
        // MetadataReservation charged until `warm_entry` drops.
        direct_file_cache.front_coded_fingerprints().clear();
        assert_eq!(
            direct_file_cache
                .front_coded_fingerprints()
                .resident_bytes(),
            0,
            "invalidation must clear cache table immediately"
        );
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_entry_bytes).expect("u64"),
            "warm borrower must keep its entry MetadataReservation charged across eviction"
        );
        drop(warm_entry);
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "dropping last warm borrower must release 100% of OracleMetadataResources ledger bytes"
        );
        let rebuild_attempt = VortexAttemptContext::new();
        rebuild_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let rebuild_fc = FrontCodedDictCache::new(
            Arc::clone(&direct_file_cache),
            rebuild_attempt,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let rebuilt_entry = rebuild_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("rebuild after deliberate eviction");
        assert_eq!(rebuilt_entry.table.len(), DIRECT_CARDINALITY);
        drop(rebuilt_entry);
        assert_eq!(direct_pool.reserved(), 0);
        assert_eq!(
            direct_file_cache
                .dict_hot_path_stats()
                .fingerprint_only_builds,
            2,
            "deliberate eviction must trigger exactly 1 rebuild"
        );
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes).expect("u64"),
            "rebuild must restore exact OracleMetadataResources ledger charge"
        );

        // Cancellation and memory-pool refusal must settle reservations to 0.
        direct_file_cache.front_coded_fingerprints().clear();
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "post-rebuild invalidation must settle OracleMetadataResources ledger to baseline"
        );
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let cancel_attempt = VortexAttemptContext::new();
        cancel_attempt.bind(Some(cancelled_token), Some(Arc::clone(&direct_pool_dyn)));
        let cancel_fc = FrontCodedDictCache::new(
            Arc::clone(&direct_file_cache),
            cancel_attempt,
            Arc::clone(&shared_dict_map),
        );
        assert!(
            cancel_fc
                .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .is_err(),
            "cancelled fingerprint preparation must fail"
        );
        assert_eq!(direct_pool.reserved(), 0);

        let tiny_pool = RecordingMemoryPool::new(512);
        let refusal_attempt = VortexAttemptContext::new();
        refusal_attempt.bind(None, Some(Arc::clone(&tiny_pool) as Arc<dyn MemoryPool>));
        let refusal_fc = FrontCodedDictCache::new(
            Arc::clone(&direct_file_cache),
            refusal_attempt,
            Arc::clone(&shared_dict_map),
        );
        assert!(
            refusal_fc
                .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .is_err(),
            "tight pool must refuse fingerprint build cleanly"
        );
        assert_eq!(
            tiny_pool.reserved(),
            0,
            "refused fingerprint build must settle pool reservations to 0"
        );

        // Owner drop & clear() settlement: dropping ImmutableFileCache releases
        // 100% of resident fingerprint entries + map capacity deterministically
        // WITHOUT any subsequent cache operation.
        {
            let ephemeral_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
            let eph_attempt = VortexAttemptContext::new();
            eph_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
            let eph_fc = FrontCodedDictCache::new(
                Arc::clone(&ephemeral_cache),
                eph_attempt,
                Arc::clone(&shared_dict_map),
            )
            .with_metadata_resources(Some(direct_metadata.clone()));
            let eph_entry = eph_fc
                .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .expect("ephemeral build");
            drop(eph_entry);
            drop(eph_fc);
            assert_eq!(
                direct_metadata
                    .process_memory_used_bytes()
                    .saturating_sub(direct_ledger_baseline),
                u64::try_from(expected_resident_bytes).expect("u64"),
                "ephemeral owner must charge exact resident bytes before drop"
            );
            // First verify ImmutableFileCache::clear() settles immediately.
            ephemeral_cache.clear();
            assert_eq!(
                direct_metadata.process_memory_used_bytes(),
                direct_ledger_baseline,
                "ImmutableFileCache::clear must release 100% of resident fingerprint bytes"
            );
            // Re-populate and verify Drop settles immediately with zero further cache ops.
            let eph_attempt2 = VortexAttemptContext::new();
            eph_attempt2.bind(None, Some(Arc::clone(&direct_pool_dyn)));
            let eph_fc2 = FrontCodedDictCache::new(
                Arc::clone(&ephemeral_cache),
                eph_attempt2,
                Arc::clone(&shared_dict_map),
            )
            .with_metadata_resources(Some(direct_metadata.clone()));
            let eph_entry2 = eph_fc2
                .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .expect("ephemeral rebuild before drop");
            drop(eph_entry2);
            drop(eph_fc2);
            assert!(
                direct_metadata.process_memory_used_bytes() > direct_ledger_baseline,
                "repopulated ephemeral owner must be resident before drop"
            );
            drop(ephemeral_cache);
            assert_eq!(
                direct_metadata.process_memory_used_bytes(),
                direct_ledger_baseline,
                "dropping ImmutableFileCache must release 100% of resident fingerprint bytes immediately"
            );

            // Multi-owner isolation + independent owner-drop cleanup: two
            // independent ImmutableFileCache owners sharing the same
            // OracleMetadataResources must charge independently; dropping owner
            // A releases only owner A's exact bytes while owner B stays warm,
            // and dropping owner B settles the ledger to exact baseline.
            let owner_a = Arc::new(ImmutableFileCache::new(64 << 20, None));
            let owner_b = Arc::new(ImmutableFileCache::new(64 << 20, None));
            let attempt_a = VortexAttemptContext::new();
            attempt_a.bind(None, Some(Arc::clone(&direct_pool_dyn)));
            let fc_a = FrontCodedDictCache::new(
                Arc::clone(&owner_a),
                attempt_a,
                Arc::clone(&shared_dict_map),
            )
            .with_metadata_resources(Some(direct_metadata.clone()));
            let attempt_b = VortexAttemptContext::new();
            attempt_b.bind(None, Some(Arc::clone(&direct_pool_dyn)));
            let fc_b = FrontCodedDictCache::new(
                Arc::clone(&owner_b),
                attempt_b,
                Arc::clone(&shared_dict_map),
            )
            .with_metadata_resources(Some(direct_metadata.clone()));
            drop(
                fc_a.decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                    .expect("owner A build"),
            );
            drop(
                fc_b.decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                    .expect("owner B build"),
            );
            drop(fc_a);
            assert_eq!(
                direct_metadata
                    .process_memory_used_bytes()
                    .saturating_sub(direct_ledger_baseline),
                u64::try_from(expected_resident_bytes * 2).expect("u64"),
                "two independent owners must charge 2x exact resident bytes"
            );
            drop(owner_a);
            assert_eq!(
                direct_metadata
                    .process_memory_used_bytes()
                    .saturating_sub(direct_ledger_baseline),
                u64::try_from(expected_resident_bytes).expect("u64"),
                "dropping owner A must release only owner A's exact bytes"
            );
            assert_eq!(
                owner_b.front_coded_fingerprints().resident_count(),
                1,
                "owner B must remain warm after owner A drops"
            );
            drop(fc_b);
            drop(owner_b);
            assert_eq!(
                direct_metadata.process_memory_used_bytes(),
                direct_ledger_baseline,
                "dropping owner B must settle ledger to exact baseline"
            );
        }

        // Tight OracleMetadataResources pressure triggers LRU eviction cleanly:
        // leave room for 1 resident entry (+ map capacity) but NOT 2, then admit
        // a second dictionary and verify LRU eviction keeps exactly 1 resident
        // entry and settles to exact baseline on drop.
        {
            let second_persisted = persist_front_coded_onpair_pco(
                &build_session,
                &direct_refs,
                false,
                "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
                12,
            )
            .await;
            let mut lru_map = HashMap::new();
            lru_map.insert(
                (
                    ObjectIdentity::from_path(
                        "warehouse/fc_fp_once/direct_onpair_pco.vortex",
                        None,
                    ),
                    11_u32,
                ),
                (701_u32, 0_u32),
            );
            lru_map.insert(
                (
                    ObjectIdentity::from_path(
                        "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
                        None,
                    ),
                    12_u32,
                ),
                (701_u32, 1_u32),
            );
            let lru_dict_map = Arc::new(RwLock::new(lru_map));
            let lru_owner = Arc::new(ImmutableFileCache::new(64 << 20, None));
            let lru_attempt = VortexAttemptContext::new();
            lru_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
            let lru_fc =
                FrontCodedDictCache::new(Arc::clone(&lru_owner), lru_attempt, lru_dict_map)
                    .with_metadata_resources(Some(direct_metadata.clone()));

            // Admit first entry, then pin remaining ledger headroom so a second
            // entry can only fit by evicting the first via LRU.
            let first = lru_fc
                .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .expect("admit first lru entry");
            drop(first);
            assert_eq!(lru_owner.front_coded_fingerprints().resident_count(), 1);
            let snapshot = direct_metadata.snapshot().expect("resource snapshot");
            let oracle_cap = snapshot.plan.managed_memory_bytes;
            let used_now = snapshot.governed_memory_used_bytes;
            let free_room = oracle_cap.saturating_sub(used_now);
            let pressure_bytes = free_room.saturating_sub(expected_entry_bytes / 2);
            let pressure_hold = direct_metadata
                .try_reserve_metadata(pressure_bytes)
                .expect("pin oracle metadata headroom for LRU eviction test");

            let second = lru_fc
                .decode_front_coded_fingerprints_sync(&second_persisted, &mut exec_ctx)
                .expect("second entry triggers LRU eviction of first");
            drop(second);
            assert_eq!(
                lru_owner.front_coded_fingerprints().resident_count(),
                1,
                "tight OracleMetadataResources pressure must evict the LRU entry before admitting the new one"
            );
            drop(pressure_hold);
            drop(lru_fc);
            drop(lru_owner);
            assert_eq!(
                direct_metadata.process_memory_used_bytes(),
                direct_ledger_baseline,
                "dropping LRU owner + pressure reservation must settle ledger to exact baseline"
            );
        }

        // 2. End-to-end production SQL scans over a persisted two-slice
        //    front-coded Vortex file with high cardinality, long shared
        //    prefixes, NULLs, and empty strings.
        let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
            Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id("url", DataType::Utf8, true, 701),
            field_with_id("counter_id", DataType::Int64, false, 702),
        ]));
        let mut expected_counts: HashMap<Option<String>, i64> = HashMap::new();
        let mut expected_like_counts: HashMap<Option<String>, i64> = HashMap::new();
        let make_sql_batch =
            |slice_idx: usize,
             expected_counts: &mut HashMap<Option<String>, i64>,
             expected_like_counts: &mut HashMap<Option<String>, i64>| {
                let mut urls: Vec<Option<String>> = Vec::with_capacity(SQL_ROWS_PER_SLICE);
                let mut counters: Vec<i64> = Vec::with_capacity(SQL_ROWS_PER_SLICE);
                for row in 0..SQL_ROWS_PER_SLICE {
                    let global_row = slice_idx * SQL_ROWS_PER_SLICE + row;
                    let url_opt = if row < 320 {
                        None
                    } else if row < 760 {
                        Some(String::new())
                    } else if row < 1_400 {
                        Some(format!("{LONG_PREFIX}hot-shard-{:04}/landing", row % 8))
                    } else {
                        let key_id = (global_row - 1_400) % SQL_DISTINCT_NON_EMPTY;
                        Some(format!("{LONG_PREFIX}shard-{key_id:04}/page-view"))
                    };
                    *expected_counts.entry(url_opt.clone()).or_insert(0) += 1;
                    if url_opt
                        .as_deref()
                        .is_some_and(|s| s.contains("hot-shard-0003"))
                    {
                        *expected_like_counts.entry(url_opt.clone()).or_insert(0) += 1;
                    }
                    urls.push(url_opt);
                    counters.push(i64::try_from(global_row % 16).expect("counter fits i64"));
                }
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(StringArray::from(urls)),
                        Arc::new(Int64Array::from(counters)),
                    ],
                )
                .expect("sql batch")
            };

        let storage = storage_schema(&schema);
        let strategy = WriteStrategyBuilder::from_session(&build_session)
            .with_row_block_size(SQL_ROWS_PER_SLICE)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(SQL_ROWS_PER_SLICE)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: u32::try_from(SQL_ROWS_PER_SLICE).expect("slice len fits u32"),
                },
                probe_len: SQL_ROWS_PER_SLICE,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(SQL_ROWS_PER_SLICE),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&build_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();

        let mut v_batches = Vec::with_capacity(SQL_SLICES);
        let mut dtype_opt = None;
        for slice_idx in 0..SQL_SLICES {
            let batch = make_sql_batch(slice_idx, &mut expected_counts, &mut expected_like_counts);
            let arr = build_session
                .arrow()
                .from_arrow_record_batch(batch, &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = build_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push slice");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-front-coded-fp-once".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish vortex file");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = Arc::clone(
            warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable_file_cache"),
        );
        let path_str = "warehouse/fc_fp_once/sql_onpair_pco.vortex".to_owned();
        let sealed_len = file_bytes.len();
        warehouse
            .storage()
            .objects()
            .put(&Path::from(path_str.as_str()), file_bytes.into())
            .await
            .expect("put sealed file");

        let run_sql_with_plan = |sql: &str, pool: Arc<RecordingMemoryPool>| {
            let warehouse = Arc::clone(&warehouse);
            let schema = Arc::clone(&schema);
            let path_str = path_str.clone();
            let sql = sql.to_owned();
            async move {
                let df_ctx = datafusion::prelude::SessionContext::new();
                df_ctx
                    .register_table(
                        "t",
                        Arc::new(
                            datafusion::datasource::MemTable::try_new(
                                Arc::clone(&schema),
                                vec![Vec::new()],
                            )
                            .expect("memtable"),
                        ),
                    )
                    .expect("register");
                let opts = crate::resources::OracleSessionShape::for_test().config_options();
                let source = vortex_source_with_options(
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    *FIXTURE_TENANT,
                    &schema,
                    true,
                    None,
                );
                let base_scan = super::super::exec::hot_file_scan(
                    source,
                    vec![super::super::exec::HotFileSource {
                        location: path_str,
                        size_bytes: sealed_len,
                        row_count: Some(u64::try_from(SQL_TOTAL_ROWS).expect("row count fits u64")),
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    &HotObjects::Warehouse(warehouse),
                    &schema,
                    None,
                    &Arc::new(opts.clone()),
                    None,
                )
                .expect("base scan");
                let swapped = df_ctx
                    .sql(&sql)
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan")
                    .transform_up(|node| {
                        if !node.children().is_empty() {
                            return Ok(Transformed::no(node));
                        }
                        let cols = node
                            .schema()
                            .fields()
                            .iter()
                            .map(|f| {
                                let idx = schema.index_of(f.name()).expect("col");
                                datafusion::physical_expr::projection::ProjectionExpr::new(
                                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                                        f.name(),
                                        idx,
                                    )),
                                    f.name(),
                                )
                            })
                            .collect::<Vec<_>>();
                        Ok(Transformed::yes(Arc::new(
                            datafusion::physical_plan::projection::ProjectionExec::try_new(
                                cols,
                                Arc::clone(&base_scan),
                            )?,
                        )))
                    })
                    .expect("swap")
                    .data;
                let filtered =
                    datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
                        .optimize(swapped, &opts)
                        .expect("filter pushdown");
                let projected =
                    datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                        .optimize(filtered, &opts)
                        .expect("projection pushdown");
                let fused = super::super::fused::fuse_vortex_plans(projected);
                let grant = super::super::bindings::OracleExecutionGrant::for_test(
                    crate::oracle::QueryClass::Analytical,
                );
                bind_plan_attempt_context(
                    fused.as_ref(),
                    Some(grant.cancellation.clone()),
                    Some(Arc::clone(&pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let task_ctx = super::super::bindings::bind_test_session(
                    datafusion::prelude::SessionConfig::new(),
                    pool,
                    grant,
                );
                let batches = datafusion::physical_plan::collect(Arc::clone(&fused), task_ctx)
                    .await
                    .expect("collect sql");
                (fused, batches)
            }
        };

        let mut expected_top10: Vec<(Option<String>, i64)> = expected_counts.into_iter().collect();
        expected_top10.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_top10.truncate(10);

        let collect_url_counts = |batches: &[RecordBatch], url_col: usize, count_col: usize| {
            let mut out = Vec::new();
            for batch in batches {
                let urls = batch
                    .column(url_col)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("url utf8 column");
                let counts = batch
                    .column(count_col)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count i64 column");
                for row in 0..batch.num_rows() {
                    let key = (!urls.is_null(row)).then(|| urls.value(row).to_owned());
                    out.push((key, counts.value(row)));
                }
            }
            out
        };

        let find_fallback_rows = |plan: &Arc<dyn ExecutionPlan>| -> usize {
            let mut total = 0_usize;
            let mut stack = vec![Arc::clone(plan)];
            while let Some(node) = stack.pop() {
                if let Some(metrics) = node.metrics() {
                    for metric in metrics.iter() {
                        if metric.value().name() == "full_string_fallback_rows" {
                            total = total.saturating_add(metric.value().as_usize());
                        }
                    }
                }
                for child in node.children() {
                    stack.push(Arc::clone(child));
                }
            }
            total
        };

        let grouping_sql =
            "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
        let sql_pool = RecordingMemoryPool::new(128 << 20);

        // Cold eligible fingerprint-only grouping scan.
        let (cold_plan, cold_batches) =
            run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(
            collect_url_counts(&cold_batches, 0, 1),
            expected_top10,
            "cold eligible grouping must match exact ground truth including NULL and empty strings"
        );
        assert_eq!(
            find_fallback_rows(&cold_plan),
            0,
            "eligible fingerprint-only grouping must have 0 full-string fallback rows"
        );
        assert_eq!(
            sql_pool.reserved(),
            0,
            "cold grouping scan must settle all query reservations to 0"
        );
        let stats_after_cold = file_cache.dict_hot_path_stats();
        assert_eq!(
            stats_after_cold.fingerprint_only_builds, SQL_SLICES as u64,
            "cold eligible grouping must build exactly 1 fingerprint table per dictionary slice"
        );
        assert_eq!(
            stats_after_cold.flat_dict_builds, 0,
            "eligible fingerprint-only grouping must perform 0 FlatDict builds"
        );
        assert_eq!(
            stats_after_cold.direct_decode_payload_bytes, 0,
            "eligible fingerprint-only grouping must expand 0 FlatDict payload bytes"
        );
        assert_eq!(
            stats_after_cold.direct_decode_offset_bytes, 0,
            "eligible fingerprint-only grouping must expand 0 FlatDict offset bytes"
        );
        assert_eq!(
            file_cache.flat_dicts_accounted_bytes(),
            (0, 0),
            "eligible fingerprint-only grouping must admit 0 FlatDict bytes"
        );

        // Warm consecutive eligible grouping queries: 0 additional builds, 0 expansion bytes.
        let (warm_plan_1, warm_batches_1) =
            run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(collect_url_counts(&warm_batches_1, 0, 1), expected_top10);
        assert_eq!(find_fallback_rows(&warm_plan_1), 0);
        assert_eq!(sql_pool.reserved(), 0);

        let const_grouping_sql = "SELECT 1 AS k, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC, url ASC LIMIT 10";
        let (warm_plan_2, warm_batches_2) =
            run_sql_with_plan(const_grouping_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(collect_url_counts(&warm_batches_2, 1, 2), expected_top10);
        assert_eq!(find_fallback_rows(&warm_plan_2), 0);
        assert_eq!(sql_pool.reserved(), 0);

        let stats_after_warm = file_cache.dict_hot_path_stats();
        assert_eq!(
            stats_after_warm.fingerprint_only_builds, SQL_SLICES as u64,
            "consecutive warm eligible grouping queries must perform 0 additional fingerprint builds"
        );
        assert_eq!(stats_after_warm.flat_dict_builds, 0);
        assert_eq!(stats_after_warm.direct_decode_payload_bytes, 0);
        assert_eq!(stats_after_warm.direct_decode_offset_bytes, 0);

        // Deliberate cache eviction: verify exact OracleMetadataResources ledger
        // release, then next eligible query triggers exactly 1 rebuild per slice.
        let sql_metadata = warehouse
            .storage()
            .metadata_resources()
            .expect("warehouse metadata_resources");
        let resident_fp_bytes = file_cache.front_coded_fingerprints().resident_bytes();
        assert!(
            resident_fp_bytes > 0,
            "eligible grouping queries must retain governed resident fingerprint bytes"
        );
        let ledger_before_evict = sql_metadata.process_memory_used_bytes();
        file_cache.front_coded_fingerprints().clear();
        let ledger_after_evict = sql_metadata.process_memory_used_bytes();
        assert_eq!(
            ledger_before_evict.saturating_sub(ledger_after_evict),
            u64::try_from(resident_fp_bytes).expect("u64"),
            "deliberate eviction must release exact resident fingerprint bytes from OracleMetadataResources"
        );
        let (evict_plan, evict_batches) =
            run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(collect_url_counts(&evict_batches, 0, 1), expected_top10);
        assert_eq!(find_fallback_rows(&evict_plan), 0);
        assert_eq!(sql_pool.reserved(), 0);
        let stats_after_evict = file_cache.dict_hot_path_stats();
        assert_eq!(
            stats_after_evict.fingerprint_only_builds,
            (SQL_SLICES * 2) as u64,
            "deliberate eviction must trigger exactly 1 fingerprint rebuild per evicted slice"
        );
        assert_eq!(stats_after_evict.flat_dict_builds, 0);
        assert_eq!(stats_after_evict.direct_decode_payload_bytes, 0);
        assert_eq!(stats_after_evict.direct_decode_offset_bytes, 0);

        // Final cleanup releases all resident fingerprint bytes back to the ledger.
        let ledger_before_cleanup = sql_metadata.process_memory_used_bytes();
        let rebuilt_resident_bytes = file_cache.front_coded_fingerprints().resident_bytes();
        file_cache.front_coded_fingerprints().clear();
        assert_eq!(
            ledger_before_cleanup.saturating_sub(sql_metadata.process_memory_used_bytes()),
            u64::try_from(rebuilt_resident_bytes).expect("u64"),
            "cleanup invalidation must release 100% of rebuilt fingerprint bytes"
        );

        // Predicate + grouping scan that genuinely needs string bytes: exact parity,
        // each dictionary decoded once on cold miss and 0 rebuilds on warm repeat.
        let mut expected_like: Vec<(Option<String>, i64)> =
            expected_like_counts.into_iter().collect();
        expected_like.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let pred_sql = "SELECT url, COUNT(*) AS c FROM t WHERE url LIKE '%hot-shard-0003%' GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
        let (_pred_cold_plan, pred_cold_batches) =
            run_sql_with_plan(pred_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(
            collect_url_counts(&pred_cold_batches, 0, 1),
            expected_like,
            "predicate grouping scan must preserve exact string-predicate parity"
        );
        assert_eq!(sql_pool.reserved(), 0);
        let pred_cold_builds = file_cache.dict_hot_path_stats().flat_dict_builds;
        assert_eq!(
            pred_cold_builds, SQL_SLICES as u64,
            "predicate grouping scan must decode each dictionary slice once on cold miss"
        );

        let (_pred_warm_plan, pred_warm_batches) =
            run_sql_with_plan(pred_sql, Arc::clone(&sql_pool)).await;
        assert_eq!(collect_url_counts(&pred_warm_batches, 0, 1), expected_like);
        assert_eq!(sql_pool.reserved(), 0);
        assert_eq!(
            file_cache.dict_hot_path_stats().flat_dict_builds,
            pred_cold_builds,
            "warm predicate grouping scan must reuse cached FlatDict with 0 rebuilds"
        );
    }

    /// Verifies that front-coded dictionary consumers across
    /// `VortexAggregateExec` (`FixedPlusStr` narrow `U64` count-only, wide
    /// `U128` headers + non-count aggregates `SUM`/`AVG`, and emptiness
    /// predicates `<> ''`) and `FusedDictGroupExec` perform **0** full
    /// `FlatDict` string payload expansions (`flat_dict_builds == 0`), while
    /// full-payload consumers (real-byte predicates / `MIN(str)`) still
    /// materialize exact bytes, with exact NULLs, empty strings, forced
    /// collisions, representative lifetime across eviction, and zero leaked
    /// reservations.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn front_coded_consumers_materialize_only_required_dictionary_state() {
        use arrow::array::{Array as _, Float64Array, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::common::tree_node::{Transformed, TreeNode as _};
        use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinArray;
        use vortex::array::dtype::{DType, Nullability};
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::file::WriteStrategyBuilder;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

        const SLICES: usize = 2;
        const ROWS_PER_SLICE: usize = 640;
        const TOTAL_ROWS: usize = SLICES * ROWS_PER_SLICE;

        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("counter_id", DataType::Int64, false),
            Field::new("metric", DataType::Int64, false),
            Field::new("phrase", DataType::Utf8, true),
        ]));

        let mut expected_u64_counts: HashMap<(i64, Option<String>), i64> = HashMap::new();
        let mut expected_u64_nonempty: HashMap<(i64, Option<String>), i64> = HashMap::new();
        let mut expected_u128_aggs: HashMap<(i64, i64, Option<String>), (i64, i64)> =
            HashMap::new();
        let mut expected_dict_counts: HashMap<Option<String>, i64> = HashMap::new();
        let mut expected_like_counts: HashMap<(i64, Option<String>), i64> = HashMap::new();

        let make_batch = |slice_idx: usize,
                          u64_counts: &mut HashMap<(i64, Option<String>), i64>,
                          u64_nonempty: &mut HashMap<(i64, Option<String>), i64>,
                          u128_aggs: &mut HashMap<(i64, i64, Option<String>), (i64, i64)>,
                          dict_counts: &mut HashMap<Option<String>, i64>,
                          like_counts: &mut HashMap<(i64, Option<String>), i64>|
         -> RecordBatch {
            let mut uids = Vec::with_capacity(ROWS_PER_SLICE);
            let mut cids = Vec::with_capacity(ROWS_PER_SLICE);
            let mut metrics = Vec::with_capacity(ROWS_PER_SLICE);
            let mut phrases: Vec<Option<String>> = Vec::with_capacity(ROWS_PER_SLICE);
            for i in 0..ROWS_PER_SLICE {
                let uid = i64::try_from(i % 7).expect("uid");
                let cid = i64::try_from((i % 5) + 100).expect("cid");
                let metric = i64::try_from((i % 13) + 1).expect("metric");
                let phrase = match i % 16 {
                    0 => None,
                    1 => Some(String::new()),
                    2 => Some(format!(
                        "https://needle-match.example/s{slice_idx}/item-{}",
                        i % 4
                    )),
                    _ => Some(format!(
                        "https://search.example/s{slice_idx}/phrase-{:03}",
                        i % 24
                    )),
                };
                *u64_counts.entry((uid, phrase.clone())).or_insert(0) += 1;
                if phrase.as_deref().is_some_and(|s| !s.is_empty()) {
                    *u64_nonempty.entry((uid, phrase.clone())).or_insert(0) += 1;
                }
                let e = u128_aggs
                    .entry((uid, cid, phrase.clone()))
                    .or_insert((0, 0));
                e.0 += 1;
                e.1 += metric;
                *dict_counts.entry(phrase.clone()).or_insert(0) += 1;
                if phrase
                    .as_deref()
                    .is_some_and(|s| s.contains("needle-match"))
                {
                    *like_counts.entry((uid, phrase.clone())).or_insert(0) += 1;
                }
                uids.push(uid);
                cids.push(cid);
                metrics.push(metric);
                phrases.push(phrase);
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(Int64Array::from(cids)),
                    Arc::new(Int64Array::from(metrics)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("record batch")
        };

        let storage = storage_schema(&schema);
        let build_session = oracle_vortex_session();
        let strategy = WriteStrategyBuilder::from_session(&build_session)
            .with_row_block_size(ROWS_PER_SLICE)
            .with_data_block_target_bytes(None)
            .with_segment_row_multiple(ROWS_PER_SLICE)
            .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
            .with_dict_options(DictLayoutOptions {
                constraints: DictLayoutConstraints {
                    max_bytes: 64 << 20,
                    max_len: u32::try_from(ROWS_PER_SLICE).expect("slice len fits u32"),
                },
                probe_len: ROWS_PER_SLICE,
                strings_only: true,
                max_ndv_ratio: Some(0.65),
                max_rows: Some(ROWS_PER_SLICE),
                sort_values: true,
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&build_session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut v_batches = Vec::with_capacity(SLICES);
        let mut dtype_opt = None;
        for slice_idx in 0..SLICES {
            let batch = make_batch(
                slice_idx,
                &mut expected_u64_counts,
                &mut expected_u64_nonempty,
                &mut expected_u128_aggs,
                &mut expected_dict_counts,
                &mut expected_like_counts,
            );
            let arr = build_session
                .arrow()
                .from_arrow_record_batch(batch, &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            v_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = build_session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in v_batches {
            writer.push(arr).await.expect("push slice");
        }
        let seal = crate::vortex::VortexSeal::new(
            &schema,
            "test-front-coded-consumers-only-required".to_owned(),
            *FIXTURE_TENANT,
            None,
        );
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish vortex file");
        let file_bytes = Bytes::from(sink);

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = Arc::clone(
            warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable_file_cache"),
        );
        let path_str = "warehouse/fc_consumers/fixed_plus_str.vortex".to_owned();
        let sealed_len = file_bytes.len();
        warehouse
            .storage()
            .objects()
            .put(&Path::from(path_str.as_str()), file_bytes.into())
            .await
            .expect("put sealed file");

        let run_sql = |sql: &str, pool: Arc<RecordingMemoryPool>| {
            let warehouse = Arc::clone(&warehouse);
            let schema = Arc::clone(&schema);
            let path_str = path_str.clone();
            let sql = sql.to_owned();
            async move {
                let df_ctx = datafusion::prelude::SessionContext::new();
                df_ctx
                    .register_table(
                        "t",
                        Arc::new(
                            datafusion::datasource::MemTable::try_new(
                                Arc::clone(&schema),
                                vec![Vec::new()],
                            )
                            .expect("memtable"),
                        ),
                    )
                    .expect("register");
                let opts = crate::resources::OracleSessionShape::for_test().config_options();
                let source = vortex_source_with_options(
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    *FIXTURE_TENANT,
                    &schema,
                    true,
                    None,
                );
                let base_scan = super::super::exec::hot_file_scan(
                    source,
                    vec![super::super::exec::HotFileSource {
                        location: path_str,
                        size_bytes: sealed_len,
                        row_count: Some(u64::try_from(TOTAL_ROWS).expect("u64")),
                        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                        ),
                    }],
                    &HotObjects::Warehouse(warehouse),
                    &schema,
                    None,
                    &Arc::new(opts.clone()),
                    None,
                )
                .expect("base scan");
                let swapped = df_ctx
                    .sql(&sql)
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan")
                    .transform_up(|node| {
                        if !node.children().is_empty() {
                            return Ok(Transformed::no(node));
                        }
                        let cols = node
                            .schema()
                            .fields()
                            .iter()
                            .map(|f| {
                                let idx = schema.index_of(f.name()).expect("col");
                                datafusion::physical_expr::projection::ProjectionExpr::new(
                                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                                        f.name(),
                                        idx,
                                    )),
                                    f.name(),
                                )
                            })
                            .collect::<Vec<_>>();
                        Ok(Transformed::yes(Arc::new(
                            datafusion::physical_plan::projection::ProjectionExec::try_new(
                                cols,
                                Arc::clone(&base_scan),
                            )?,
                        )))
                    })
                    .expect("swap")
                    .data;
                let filtered =
                    datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
                        .optimize(swapped, &opts)
                        .expect("filter pushdown");
                let projected =
                    datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                        .optimize(filtered, &opts)
                        .expect("projection pushdown");
                let fused = super::super::fused::fuse_vortex_plans(projected);
                let grant = super::super::bindings::OracleExecutionGrant::for_test(
                    crate::oracle::QueryClass::Analytical,
                );
                bind_plan_attempt_context(
                    fused.as_ref(),
                    Some(grant.cancellation.clone()),
                    Some(Arc::clone(&pool)
                        as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
                );
                let task_ctx = super::super::bindings::bind_test_session(
                    datafusion::prelude::SessionConfig::new(),
                    pool,
                    grant,
                );
                let batches = datafusion::physical_plan::collect(Arc::clone(&fused), task_ctx)
                    .await
                    .expect("collect sql");
                (fused, batches)
            }
        };

        let sql_pool = RecordingMemoryPool::new(128 << 20);

        // 1. VortexAggregateExec FixedPlusStr narrow U64 COUNT(*): 0 FlatDict builds.
        let (plan_u64, batches_u64) = run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
            Arc::clone(&sql_pool),
        )
        .await;
        let plan_u64_str = datafusion::physical_plan::displayable(plan_u64.as_ref())
            .indent(true)
            .to_string();
        assert!(
            plan_u64_str.contains("VortexAggregateExec") && plan_u64_str.contains("FixedPlusStr"),
            "expected FixedPlusStr VortexAggregateExec:\n{plan_u64_str}"
        );
        let cmp_opt_nulls_last = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        let mut exp_u64: Vec<((i64, Option<String>), i64)> =
            expected_u64_counts.into_iter().collect();
        exp_u64.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.0.cmp(&b.0.0))
                .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
        });
        exp_u64.truncate(15);
        let mut got_u64 = Vec::new();
        for batch in &batches_u64 {
            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("uid");
            let ps = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("phrase");
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            for r in 0..batch.num_rows() {
                got_u64.push((
                    (
                        uids.value(r),
                        (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                    ),
                    cs.value(r),
                ));
            }
        }
        assert_eq!(got_u64, exp_u64, "narrow U64 FixedPlusStr exact parity");
        drop(plan_u64);
        drop(batches_u64);
        assert_eq!(sql_pool.reserved(), 0);

        // 2. VortexAggregateExec FixedPlusStr narrow U64 with emptiness predicate (`phrase <> ''`): 0 FlatDict builds.
        let (plan_ne, batches_ne) = run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase <> '' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
            Arc::clone(&sql_pool),
        )
        .await;
        let mut exp_ne: Vec<((i64, Option<String>), i64)> =
            expected_u64_nonempty.into_iter().collect();
        exp_ne.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.0.cmp(&b.0.0))
                .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
        });
        exp_ne.truncate(15);
        let mut got_ne = Vec::new();
        for batch in &batches_ne {
            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("uid");
            let ps = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("phrase");
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            for r in 0..batch.num_rows() {
                got_ne.push((
                    (
                        uids.value(r),
                        (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                    ),
                    cs.value(r),
                ));
            }
        }
        assert_eq!(
            got_ne, exp_ne,
            "FixedPlusStr with phrase <> '' exact parity"
        );
        drop(plan_ne);
        drop(batches_ne);
        assert_eq!(sql_pool.reserved(), 0);

        // 3. VortexAggregateExec FixedPlusStr wide U128 header (2x Int64 = 128 bits)
        //    + non-count aggregates (SUM + AVG): exercises ingest/mod.rs:1223 with 0 FlatDict builds.
        let (plan_u128, batches_u128) = run_sql(
            "SELECT user_id, counter_id, phrase, COUNT(*) AS c, SUM(metric) AS s, AVG(metric) AS a \
             FROM t GROUP BY user_id, counter_id, phrase ORDER BY c DESC, user_id ASC, counter_id ASC, phrase ASC LIMIT 15",
            Arc::clone(&sql_pool),
        )
        .await;
        let plan_u128_str = datafusion::physical_plan::displayable(plan_u128.as_ref())
            .indent(true)
            .to_string();
        assert!(
            plan_u128_str.contains("VortexAggregateExec") && plan_u128_str.contains("FixedPlusStr"),
            "expected wide U128 FixedPlusStr VortexAggregateExec:\n{plan_u128_str}"
        );
        let mut exp_u128: Vec<_> = expected_u128_aggs.into_iter().collect();
        exp_u128.sort_by(|a, b| {
            b.1.0
                .cmp(&a.1.0)
                .then_with(|| a.0.0.cmp(&b.0.0))
                .then_with(|| a.0.1.cmp(&b.0.1))
                .then_with(|| cmp_opt_nulls_last(&a.0.2, &b.0.2))
        });
        exp_u128.truncate(15);
        let mut got_u128 = Vec::new();
        for batch in &batches_u128 {
            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("uid");
            let cids = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cid");
            let ps = batch
                .column(2)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("phrase");
            let cs = batch
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            let ss = batch
                .column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("s");
            let avgs = batch
                .column(5)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("a");
            for r in 0..batch.num_rows() {
                let c = cs.value(r);
                let s = ss.value(r);
                assert!((avgs.value(r) - (s as f64 / c as f64)).abs() < 1e-9);
                got_u128.push((
                    (
                        uids.value(r),
                        cids.value(r),
                        (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                    ),
                    (c, s),
                ));
            }
        }
        assert_eq!(
            got_u128, exp_u128,
            "wide U128 FixedPlusStr + SUM/AVG exact parity"
        );
        drop(plan_u128);
        drop(batches_u128);
        assert_eq!(sql_pool.reserved(), 0);

        // 4. FusedDictGroupExec compact Top-K grouping: 0 FlatDict builds.
        let (plan_dict, batches_dict) = run_sql(
            "SELECT phrase, COUNT(*) AS c FROM t GROUP BY phrase ORDER BY c DESC, phrase ASC LIMIT 10",
            Arc::clone(&sql_pool),
        )
        .await;
        let mut exp_dict: Vec<(Option<String>, i64)> = expected_dict_counts.into_iter().collect();
        exp_dict.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_opt_nulls_last(&a.0, &b.0)));
        exp_dict.truncate(10);
        let mut got_dict = Vec::new();
        for batch in &batches_dict {
            let ps = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("phrase");
            let cs = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            for r in 0..batch.num_rows() {
                got_dict.push((
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                    cs.value(r),
                ));
            }
        }
        assert_eq!(got_dict, exp_dict, "FusedDictGroupExec exact parity");
        drop(plan_dict);
        drop(batches_dict);
        assert_eq!(sql_pool.reserved(), 0);

        // Zero FlatDict payload expansions across ALL fingerprint-only consumers!
        let stats_fp_only = file_cache.dict_hot_path_stats();
        assert_eq!(
            stats_fp_only.flat_dict_builds, 0,
            "VortexAggregateExec FixedPlusStr (U64/U128/non-count/emptiness) and FusedDictGroupExec must perform 0 FlatDict payload expansions"
        );
        assert_eq!(
            stats_fp_only.direct_decode_payload_bytes, 0,
            "0 FlatDict payload bytes may be expanded by fingerprint-only consumers"
        );
        assert!(
            stats_fp_only.fingerprint_only_builds >= SLICES as u64,
            "fingerprint-only consumers must populate FrontCodedFingerprintsStore"
        );

        // 5. Representative lifetime across cache eviction: pin a live borrower
        //    across FrontCodedFingerprintsStore::clear(), verify it stays valid
        //    and resolves exact bytes after eviction, and verify the metadata
        //    ledger releases its exact bytes only when the last borrower drops.
        let sql_metadata = warehouse
            .storage()
            .metadata_resources()
            .expect("warehouse metadata_resources");
        let resident_bytes = file_cache.front_coded_fingerprints().resident_bytes();
        assert!(resident_bytes > 0);
        let pinned_borrower: Arc<ResidentFrontCodedFingerprints> = {
            let guard = file_cache
                .front_coded_fingerprints()
                .state
                .lock()
                .expect("lock");
            Arc::clone(&guard.entries.values().next().expect("resident entry").entry)
        };
        let pinned_entry_bytes = pinned_borrower.charged_bytes;
        let ledger_before_clear = sql_metadata.process_memory_used_bytes();
        file_cache.front_coded_fingerprints().clear();
        let ledger_after_clear = sql_metadata.process_memory_used_bytes();
        assert!(
            ledger_after_clear
                > ledger_before_clear.saturating_sub(u64::try_from(resident_bytes).expect("u64")),
            "pinned borrower must keep its MetadataReservation alive across cache eviction"
        );
        // Borrower still resolves exact bytes after eviction.
        assert!(!pinned_borrower.table.is_empty());
        let mut evict_fc_entry_1 = Vec::new();
        evict_fc_entry_1.push(6_u8); // shared prefix "evict-"
        evict_fc_entry_1.extend_from_slice(b"survived");
        let evict_fc_arr = VarBinArray::from_iter(
            [
                Some(b"evict-first".as_slice()),
                Some(evict_fc_entry_1.as_slice()),
            ],
            DType::Utf8(Nullability::NonNullable),
        )
        .into_array();
        let evicted_cached_entry = CachedFrontCodedFingerprintsEntry {
            table: Arc::clone(&pinned_borrower.table),
            raw_encoded: evict_fc_arr,
            empty_code: pinned_borrower.empty_code,
            extra_empty_codes: pinned_borrower.extra_empty_codes.clone(),
            block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
            pool: Some(
                Arc::clone(&sql_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>
            ),
            _reservation: None,
            _resident: Some(Arc::clone(&pinned_borrower)),
            #[cfg(test)]
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
        };
        drop(pinned_borrower);
        let decoded_after_evict = evicted_cached_entry
            .with_resolved_entry_bytes(1, |opt| opt.map(<[u8]>::to_vec))
            .expect("pinned borrower must decode exact entry bytes after cache eviction");
        assert_eq!(
            decoded_after_evict.as_deref(),
            Some(b"evict-survived".as_slice()),
            "post-eviction lazy decode must reconstruct exact front-coded bytes"
        );
        assert_eq!(sql_pool.reserved(), 0);
        drop(evicted_cached_entry);
        let ledger_after_drop = sql_metadata.process_memory_used_bytes();
        assert_eq!(
            ledger_after_clear.saturating_sub(ledger_after_drop),
            u64::try_from(pinned_entry_bytes).expect("u64"),
            "dropping the last borrower must release its exact MetadataReservation bytes"
        );
        assert_eq!(
            ledger_before_clear.saturating_sub(ledger_after_drop),
            u64::try_from(resident_bytes).expect("u64"),
            "eviction + last borrower drop must settle 100% of resident fingerprint bytes"
        );

        // 6. Full-payload consumer (real-byte LIKE predicate) genuinely needs
        //    resident bytes: expands FlatDict and returns exact results.
        let (plan_like, batches_like) = run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase LIKE '%needle-match%' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
            Arc::clone(&sql_pool),
        )
        .await;
        let mut exp_like: Vec<((i64, Option<String>), i64)> =
            expected_like_counts.into_iter().collect();
        exp_like.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.0.cmp(&b.0.0))
                .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
        });
        exp_like.truncate(10);
        let mut got_like = Vec::new();
        for batch in &batches_like {
            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("uid");
            let ps = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("phrase");
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            for r in 0..batch.num_rows() {
                got_like.push((
                    (
                        uids.value(r),
                        (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                    ),
                    cs.value(r),
                ));
            }
        }
        assert_eq!(got_like, exp_like, "real-byte LIKE predicate exact parity");
        drop(plan_like);
        drop(batches_like);
        assert_eq!(sql_pool.reserved(), 0);
        assert!(
            file_cache.dict_hot_path_stats().flat_dict_builds >= SLICES as u64,
            "real-byte LIKE consumer must still materialize FlatDict bytes"
        );

        // 7. End-to-end FixedPlusStr forced 64-bit hash collision grouping on
        //    BorrowedDict::FrontCodedFingerprints + governed memory refusal
        //    before allocation.
        let mut fc_entry_1 = Vec::new();
        fc_entry_1.push(10_u8); // shared prefix "collision-"
        fc_entry_1.extend_from_slice(b"right-payload");
        let fc_arr = VarBinArray::from_iter(
            [
                Some(b"collision-left-payload".as_slice()),
                Some(fc_entry_1.as_slice()),
            ],
            DType::Utf8(Nullability::NonNullable),
        )
        .into_array();
        let coll_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
        );
        let coll_entry = Arc::new(
            CachedFrontCodedFingerprintsEntry::new_for_test(
                crate::storage::file_cache::DictFingerprintTable {
                    fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]]
                        .into_boxed_slice(),
                    validity: None,
                },
                fc_arr.clone(),
            )
            .with_pool_for_test(Arc::clone(&coll_pool)),
        );
        let reg = crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry::new(
            &coll_pool, false,
        );
        let slot = reg
            .register_front_coded_fingerprints(&fc_arr, Arc::clone(&coll_entry), &build_session)
            .expect("register front-coded fingerprints");
        let shared = reg.snapshot();
        let arena = crate::oracle::vortex_engine::german_str::StrArena::new();
        let store =
            crate::oracle::vortex_engine::german_str::StrStore::single(&shared, arena.as_slice());
        let k0 = crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey::new(
            42,
            crate::oracle::vortex_engine::german_str::GermanStr::from_fp128_dict_entry(slot, 0, 1),
            0xCAFE_BABE_u64,
        );
        let k1 = crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey::new(
            42,
            crate::oracle::vortex_engine::german_str::GermanStr::from_fp128_dict_entry(slot, 1, 2),
            0xCAFE_BABE_u64,
        );
        assert!(
            !<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey as crate::oracle::vortex_engine::key_layout::GroupKey>::eq_key(k0, k1, &store),
            "FixedPlusStr keys sharing fp_lo with distinct fp_hi must not coalesce"
        );
        // Aggregate colliding FixedPlusStr keys through WorkerKeyState and verify
        // exact 2 distinct groups with exact counts and lazy survivor decoding.
        let coll_aggs = [crate::oracle::vortex_engine::agg_state::AggKind::CountStar];
        let coll_scatter = crate::oracle::vortex_engine::agg_state::ScatterSpec::build(&coll_aggs);
        let mut coll_state = crate::oracle::vortex_engine::ingest::WorkerKeyState::<
            crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey,
        >::new_with_pool(&coll_aggs, &coll_scatter, Some(&coll_pool));
        coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 3, &coll_aggs, &shared, &arena);
        coll_state.ingest_count_only_run(k1, 0xCAFE_BABE_u64, 2, &coll_aggs, &shared, &arena);
        coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 4, &coll_aggs, &shared, &arena);
        let finished = coll_state.finish(0, &coll_aggs);
        let mut decoder = crate::oracle::vortex_engine::german_str::StrOutputDecoder::new();
        let mut coll_groups: std::collections::BTreeMap<(u64, Option<Vec<u8>>), u64> =
            std::collections::BTreeMap::new();
        for part_vec in &finished.flushed {
            for flushed in part_vec {
                for (i, &k) in flushed.keys.iter().enumerate() {
                    let s = decoder
                        .with_decoded_bytes(&store, k.str, |opt| opt.map(<[u8]>::to_vec))
                        .expect("decode colliding survivor");
                    let cnt = flushed.accs[i].lo;
                    *coll_groups.entry((k.fixed, s)).or_insert(0) += cnt;
                }
            }
        }
        assert_eq!(
            coll_groups.len(),
            2,
            "forced 64-bit collision must aggregate into 2 distinct FixedPlusStr groups"
        );
        assert_eq!(
            coll_groups.get(&(42, Some(b"collision-left-payload".to_vec()))),
            Some(&7)
        );
        assert_eq!(
            coll_groups.get(&(42, Some(b"collision-right-payload".to_vec()))),
            Some(&2)
        );
        drop(finished);
        drop(shared);
        drop(reg);
        drop(coll_entry);
        assert_eq!(coll_pool.reserved(), 0);

        // Governed memory refusal before allocation on tight pool (lazy resolve + registration).
        let zero_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8));
        let tight_entry = Arc::new(
            CachedFrontCodedFingerprintsEntry::new_for_test(
                crate::storage::file_cache::DictFingerprintTable {
                    fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]]
                        .into_boxed_slice(),
                    validity: None,
                },
                fc_arr.clone(),
            )
            .with_pool_for_test(Arc::clone(&zero_pool)),
        );
        assert!(
            tight_entry.with_resolved_entry_bytes(0, |_| ()).is_err(),
            "8-byte pool must refuse lazy front-coded resolve before growing scratch"
        );
        assert_eq!(zero_pool.reserved(), 0);
        let tight_reg = crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry::new(
            &zero_pool, false,
        );
        let reg_err = tight_reg
            .register_front_coded_fingerprints(&fc_arr, Arc::clone(&tight_entry), &build_session)
            .expect_err("8-byte pool must refuse slot vector growth before allocation");
        assert!(
            matches!(reg_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {reg_err:?}"
        );
        drop(tight_reg);
        assert_eq!(zero_pool.reserved(), 0);
    }
}
