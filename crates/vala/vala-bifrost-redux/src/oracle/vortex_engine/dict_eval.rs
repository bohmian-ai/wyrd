//! Generic dictionary-lifted expression evaluator and native Vortex kernel
//! dispatcher for [`super::VortexAggregateExec`].
//!
//! For any non-volatile DataFusion [`PhysicalExpr`] (e.g. `REGEXP_REPLACE`,
//! `octet_length`, `bit_length`, `date_part(to_timestamp_seconds(...))`,
//! `COALESCE`, arithmetic, casts):
//! - **Native Vortex kernel fast path:** `octet_length` / `byte_length` /
//!   `bit_length` over a [`VortexColumn::Dict`] invokes Vortex's native
//!   [`vortex::expr::byte_length`] kernel directly on `Dict.values`
//!   (`Shared(OnPair)`) with **zero string decompression**, cached per
//!   `(values_ptr_eq, expr_idx)` in [`DictEvalCache`].
//! - **Generic dictionary lifting:** Any other single-column non-volatile
//!   `PhysicalExpr` over `VortexColumn::Dict` is evaluated once per unique
//!   dictionary on a 1-column Arrow `RecordBatch` of `Dict.values`, cached per
//!   `(values_ptr_eq, expr_idx)`.
//! - **SQL soundness by construction:**
//!   - Sparsity gate: skips full-dictionary evaluation on tiny sparse segments
//!     (`seg.len * 4 < dict_len`) when not already cached.
//!   - Fallible expressions (e.g. `CAST(str AS INT)` with an invalid filtered-out
//!     dict entry): if full-dictionary evaluation returns `Err`, falls back
//!     cleanly to segment-level row-wise evaluation so unreferenced dict entries
//!     never fail the query.
//!   - Null-code mapping (e.g. `COALESCE(col, 'default')`): pre-evaluates `expr`
//!     on a 1-row `NULL` batch once at plan time; if `NULL` maps to a non-null
//!     scalar and a segment has null codes, falls back to exact segment evaluation.
//! - **Non-dict / multi-column expressions:** Materializes the referenced input
//!   columns for the segment and evaluates `expr.evaluate(&batch)` directly.

use std::any::Any;
use std::sync::{Arc, Condvar, Mutex};

use arrow::array::{ArrayRef, new_null_array};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::logical_expr::ColumnarValue;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::builders::{ArrayBuilder as _, VarBinViewBuilder};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::{ArrowSessionExt as _, ExecuteArrowExt as _};
use vortex::buffer::BufferAllocatorRef;
use vortex::dtype::{DType, Nullability, PType};
use vortex::expr::{ArrayExprExt as _, byte_length, root};
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex_onpair::OnPair;

use super::german_str::{
    BYTE_HASHER_SEED, CompressedOnPairDict, SharedBorrowedDictRegistry, TokenDelimMeta, table_hash,
    varbinview_bytes_at,
};
use super::key_layout::{is_str_or_bin_type, vortex_col_to_arrow_slice};
use super::vector::{DecodedSegment, DictCodes, VortexColumn};
use crate::storage::DecodedOnPairCache;

/// Maximum cached `(dict_values, expr_idx)` entries per worker in [`DictEvalCache`].
const MAX_DICT_EVAL_CACHE_ENTRIES: usize = 64;

/// Minimum dictionary length eligible for automatic GROUP BY key compaction.
const MIN_COMPACT_DICT_LEN: usize = 256;

/// Sentinel compacted dictionary ID representing a SQL `NULL` value.
pub(crate) const COMPACT_NULL_ID: u32 = u32::MAX;

/// Deduplicated representation of a dictionary-lifted GROUP BY key column.
///
/// Built when a dict-lifted GROUP BY key expression evaluates over a dictionary
/// of length `N >= 256` and yields `unique_len * 2 <= N` distinct non-null
/// values. Maps each raw dictionary code `0..N` to a compacted ID in
/// `0..unique_values.len()` or [`COMPACT_NULL_ID`] for `NULL`.
#[derive(Clone)]
pub(crate) struct CompactedDict {
    /// Raw code -> compacted unique index (`0..unique_values.len()`) or [`COMPACT_NULL_ID`].
    pub(crate) remap: Arc<Vec<u32>>,
    /// Deduplicated non-null dictionary values (`unique_len * 2 <= raw_len`).
    pub(crate) unique_values: VortexArrayRef,
}

impl CompactedDict {
    /// Estimates heap bytes retained by the remap table and compacted values array.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.remap
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(usize::try_from(self.unique_values.nbytes()).unwrap_or(0))
    }
}

/// Anchored URL-host `regexp_replace` pattern evaluated directly over
/// compressed `OnPair` dictionaries via prefix-only token expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrefixDelimPattern {
    /// When `true`, strips an optional leading `"www."` prefix from the host
    /// (`^https?://(?:www\.)?([^/]+)/.*$`), backtracking to keep `"www."` when
    /// it is the entire host (`http://www./...`).
    pub(crate) strip_www: bool,
}

/// UTC time-of-day component extracted natively from Unix epoch seconds via
/// exact Euclidean arithmetic (valid for both positive and negative timestamps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimePart {
    /// Seconds within minute (`0..60`).
    Second,
    /// Minutes within hour (`0..60`).
    Minute,
    /// Hours within day (`0..24`).
    Hour,
}

impl TimePart {
    /// Extracts this UTC time component from Unix epoch seconds `ts`.
    #[inline]
    fn extract_seconds(self, ts: i64) -> i32 {
        let v = match self {
            Self::Second => ts.rem_euclid(60),
            Self::Minute => ts.div_euclid(60).rem_euclid(60),
            Self::Hour => ts.div_euclid(3600).rem_euclid(24),
        };
        i32::try_from(v).expect("time-of-day component fits in i32")
    }
}

/// Native kernel that executes directly on Vortex columns without an Arrow
/// `RecordBatch` round-trip (or without decompressing `OnPair` strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeKernel {
    /// `octet_length(x)` or `byte_length(x)` via native Vortex `ByteLength`.
    ByteLength,
    /// `bit_length(x)` via native Vortex `ByteLength * 8`.
    BitLength,
    /// `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col0))`
    /// evaluated directly over primitive Unix epoch seconds.
    TimestampSecondsPart(TimePart),
    /// Anchored URL host `regexp_replace` evaluated directly over compressed
    /// `OnPair` dictionaries via prefix-only token decoding.
    PrefixDelimExtract(PrefixDelimPattern),
}

/// Immutable specification for one computed column derived from raw scan columns.
///
/// Computed columns are appended to [`DecodedSegment::columns`] at indices
/// `needed_scan_cols.len() + i` immediately after peeling each scan batch.
#[derive(Clone)]
pub(crate) struct ComputedColSpec {
    /// Non-volatile physical expression rewritten so `Column(j)` indexes `input_proj_cols[j]`.
    pub(crate) expr: Arc<dyn PhysicalExpr>,
    /// Indices into `DecodedSegment::columns[0..needed_scan_cols.len()]`.
    pub(crate) input_proj_cols: Vec<usize>,
    /// Arrow schema matching `input_proj_cols` (`0..input_proj_cols.len()`).
    pub(crate) input_schema: SchemaRef,
    /// Output Arrow field produced by `expr`.
    pub(crate) output_field: FieldRef,
    /// Optional native Vortex kernel fast path for single-column string length,
    /// timestamp extraction, or prefix-delimited URL host extraction.
    pub(crate) native_kernel: Option<NativeKernel>,
    /// Whether evaluating `expr` on a 1-row `NULL` input yields a non-null value
    /// (true for `COALESCE`, `IS NULL`, `CASE WHEN x IS NULL ...`).
    pub(crate) maps_null_to_non_null: bool,
    /// Whether this computed column is used as a GROUP BY key (eligible for
    /// automatic dictionary compaction when `unique_len * 2 <= dict_len`).
    pub(crate) is_group_key: bool,
}

impl ComputedColSpec {
    /// Constructs a [`ComputedColSpec`] from a rewritten non-volatile `expr`,
    /// probing `expr` on a 1-row `NULL` batch once to detect null-to-non-null
    /// mappings (`COALESCE`, `IS NULL`, etc.) and detecting native Vortex kernels.
    #[must_use]
    pub(crate) fn new(
        expr: Arc<dyn PhysicalExpr>,
        input_proj_cols: Vec<usize>,
        input_schema: SchemaRef,
        output_field: FieldRef,
    ) -> Self {
        let native_kernel = if input_proj_cols.len() == 1 {
            detect_native_kernel(&expr, &input_schema)
        } else {
            None
        };
        let maps_null_to_non_null = if input_proj_cols.len() == 1 {
            probe_null_maps_to_non_null(&expr, &input_schema)
        } else {
            false
        };
        Self {
            expr,
            input_proj_cols,
            input_schema,
            output_field,
            native_kernel,
            maps_null_to_non_null,
            is_group_key: false,
        }
    }

    /// Marks whether this computed column participates as a GROUP BY key.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_group_key(mut self, is_group_key: bool) -> Self {
        self.is_group_key = is_group_key;
        self
    }
}

/// Detects native kernels for a single-column `expr`:
/// - `octet_length(col0)` / `byte_length(col0)` / `bit_length(col0)`
/// - `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col0))`
///   (or `CAST(col0 AS Timestamp(Second, None))` / direct `Timestamp(Second, None)`).
fn detect_native_kernel(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> Option<NativeKernel> {
    let input_dt = input_schema.field(0).data_type();
    let sfn = (expr.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() == 1 {
        let col = (sfn.args()[0].as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if col.index() != 0 {
            return None;
        }
        return match sfn.name() {
            "octet_length" | "byte_length" => Some(NativeKernel::ByteLength),
            "bit_length" => Some(NativeKernel::BitLength),
            _ => None,
        };
    }
    if sfn.args().len() == 2 && matches!(sfn.name(), "date_part" | "extract") {
        let lit = (sfn.args()[0].as_ref() as &dyn Any).downcast_ref::<Literal>()?;
        let part_str = match lit.value() {
            ScalarValue::Utf8(Some(s))
            | ScalarValue::Utf8View(Some(s))
            | ScalarValue::LargeUtf8(Some(s)) => s.as_str(),
            _ => return None,
        };
        let part = match part_str.to_ascii_lowercase().as_str() {
            "second" => TimePart::Second,
            "minute" => TimePart::Minute,
            "hour" => TimePart::Hour,
            _ => return None,
        };
        if is_timestamp_seconds_of_col0(&sfn.args()[1], input_schema, input_dt) {
            return Some(NativeKernel::TimestampSecondsPart(part));
        }
    }
    if (sfn.args().len() == 3 || sfn.args().len() == 4)
        && sfn.name() == "regexp_replace"
        && matches!(
            input_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
        && let Some(col) = (sfn.args()[0].as_ref() as &dyn Any).downcast_ref::<Column>()
        && col.index() == 0
        && let Some(pattern) = extract_str_literal(&sfn.args()[1])
        && let Some(replacement) = extract_str_literal(&sfn.args()[2])
        && matches!(replacement, r"\1" | r"\\1" | "$1" | "${1}")
    {
        if let Some(flags_arg) = sfn.args().get(3) {
            let flags = extract_str_literal(flags_arg)?;
            if !matches!(flags, "" | "g") {
                return None;
            }
        }
        return match pattern {
            r"^https?://(?:www\.)?([^/]+)/.*$" => {
                Some(NativeKernel::PrefixDelimExtract(PrefixDelimPattern {
                    strip_www: true,
                }))
            }
            r"^https?://([^/]+)/.*$" => {
                Some(NativeKernel::PrefixDelimExtract(PrefixDelimPattern {
                    strip_www: false,
                }))
            }
            _ => None,
        };
    }
    None
}

/// Extracts a non-null UTF-8 string slice from a [`Literal`] physical expression.
fn extract_str_literal(expr: &Arc<dyn PhysicalExpr>) -> Option<&str> {
    let lit = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    match lit.value() {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::Utf8View(Some(s))
        | ScalarValue::LargeUtf8(Some(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// Returns `true` when `expr` yields timezone-free UTC Unix epoch seconds
/// (`DataType::Timestamp(TimeUnit::Second, None)`) from `Column(0)`.
fn is_timestamp_seconds_of_col0(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
    input_dt: &DataType,
) -> bool {
    if !matches!(
        expr.data_type(input_schema),
        Ok(DataType::Timestamp(TimeUnit::Second, None))
    ) {
        return false;
    }
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == 0 && matches!(input_dt, DataType::Timestamp(TimeUnit::Second, None));
    }
    if let Some(sfn) = (expr.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()
        && sfn.name() == "to_timestamp_seconds"
        && sfn.args().len() == 1
    {
        return is_lossless_int_col0(&sfn.args()[0], input_dt);
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && matches!(
            cast.cast_type(),
            DataType::Timestamp(TimeUnit::Second, None)
        )
    {
        return is_lossless_int_col0(cast.expr(), input_dt);
    }
    false
}

/// Returns `true` when `expr` is `Column(0)` (or a lossless widening/identity
/// integer cast of `Column(0)`) backed by a signed 32-bit or 64-bit integer
/// input column (never unwrapping narrowing casts like `Int64 -> Int32`).
fn is_lossless_int_col0(expr: &Arc<dyn PhysicalExpr>, input_dt: &DataType) -> bool {
    if !matches!(
        input_dt,
        DataType::Int32 | DataType::Int64 | DataType::Timestamp(TimeUnit::Second, None)
    ) {
        return false;
    }
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == 0;
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && let Some(col) = (cast.expr().as_ref() as &dyn Any).downcast_ref::<Column>()
        && col.index() == 0
    {
        let dst = cast.cast_type();
        return dst == input_dt
            || matches!(
                (input_dt, dst),
                (
                    DataType::Int32 | DataType::Timestamp(TimeUnit::Second, None),
                    DataType::Int64,
                )
            );
    }
    false
}

/// Evaluates `expr` on a 1-row `NULL` batch to check whether `NULL` produces a
/// non-null result (e.g. `COALESCE(x, 'fallback')` or `x IS NULL`).
fn probe_null_maps_to_non_null(expr: &Arc<dyn PhysicalExpr>, input_schema: &SchemaRef) -> bool {
    let null_col = new_null_array(input_schema.field(0).data_type(), 1);
    let Ok(batch) = RecordBatch::try_new(Arc::clone(input_schema), vec![null_col]) else {
        return true;
    };
    match expr.evaluate(&batch) {
        Ok(ColumnarValue::Scalar(s)) => !s.is_null(),
        Ok(ColumnarValue::Array(a)) => !a.is_null(0),
        Err(_) => true,
    }
}

/// Cached evaluated dictionary values for one `(source_values_ptr, expr_idx)` pair.
pub(crate) enum CachedEvalResult {
    /// Evaluated dictionary values with optional low-cardinality compaction for
    /// GROUP BY key expressions:
    /// - When `compacted` is `None` (or produced by generic Arrow evaluation),
    ///   `values` has length `source_values.len()` and aligns 1:1 with raw codes.
    /// - When produced by fused prefix-delim compaction, `values` aliases
    ///   `compacted.unique_values` (length `unique_len <= source_values.len() / 2`),
    ///   so raw dictionary codes must be translated through `compacted.remap[code]`
    ///   (with [`COMPACT_NULL_ID`] representing `NULL`).
    Values {
        /// Evaluated dictionary values array (raw-length or unique-only when fused).
        values: VortexArrayRef,
        /// Optional compacted remap + unique values when `unique_len * 2 <= raw_len`.
        compacted: Option<CompactedDict>,
    },
    /// Constant scalar returned by `expr` across the entire dictionary.
    Constant(ScalarValue),
}

impl CachedEvalResult {
    /// Estimates heap bytes retained by this evaluated dictionary entry,
    /// avoiding double-counting when `values` aliases `compacted.unique_values`.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Values { values, compacted } => {
                let vals_bytes = usize::try_from(values.nbytes()).unwrap_or(0);
                let comp_bytes = match compacted {
                    Some(c) if VortexArrayRef::ptr_eq(values, &c.unique_values) => {
                        c.remap.capacity().saturating_mul(size_of::<u32>())
                    }
                    Some(c) => c.allocated_bytes(),
                    None => 0,
                };
                vals_bytes.saturating_add(comp_bytes)
            }
            Self::Constant(_) => 64,
        }
    }
}

/// Key identifying one `(source_values, expr_idx)` slot in [`SharedDictEvalRegistry`].
///
/// Equality uses [`VortexArrayRef::ptr_eq`] plus `expr_idx`. Every active key in
/// `entries` or `in_flight` keeps its `source_values` alive so pointer identity
/// cannot alias across freed arrays.
struct DictEvalKey {
    /// Unwrapped source dictionary values array handle.
    source_values: VortexArrayRef,
    /// Expression index inside `VortexAggregateSpec::computed_cols`.
    expr_idx: usize,
}

impl DictEvalKey {
    /// Returns `true` when `self` matches `(source_values, expr_idx)` by pointer identity.
    #[inline]
    fn matches(&self, source_values: &VortexArrayRef, expr_idx: usize) -> bool {
        self.expr_idx == expr_idx && VortexArrayRef::ptr_eq(&self.source_values, source_values)
    }
}

/// Interior mutable state of [`SharedDictEvalRegistry`].
struct DictEvalRegistryState {
    /// Completed `(key, result)` entries keyed by `(VortexArrayRef::ptr_eq, expr_idx)`.
    entries: Vec<(DictEvalKey, Arc<CachedEvalResult>)>,
    /// Keys currently owned by one in-flight evaluating worker.
    in_flight: Vec<DictEvalKey>,
    /// Cached unpacked [`CompressedOnPairDict`]s keyed by `source_values` pointer identity,
    /// shared across `PrefixDelimExtract` and lazy `MIN`/`MAX` so each `OnPair`
    /// dictionary's BitPacked codes are unpacked at most once per query (and reused
    /// across queries via [`DecodedOnPairCache`]).
    onpair_views: Vec<(VortexArrayRef, Arc<CompressedOnPairDict>)>,
    /// Source `OnPair` arrays currently being unpacked by one worker.
    in_flight_onpair: Vec<VortexArrayRef>,
    /// Unique retained `source_values` handles whose `nbytes()` have been charged
    /// to [`Self::reservation`] so staged-reader dictionaries are never retained
    /// uncharged across Phase 1.
    retained_sources: Vec<VortexArrayRef>,
    /// Shared memory reservation accounting for all cached dictionary evaluation
    /// results and unique retained source dictionaries.
    reservation: MemoryReservation,
    /// Number of threads currently parked inside `flight_done.wait` (test-only
    /// deterministic synchronization hook).
    #[cfg(test)]
    waiters: usize,
}

/// RAII guard removing a key from [`DictEvalRegistryState::in_flight`] and
/// waking waiting peers if the owning evaluation exits via error or panic.
struct InFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Key currently held in `in_flight`.
    source_values: VortexArrayRef,
    /// Expression index of the in-flight key.
    expr_idx: usize,
    /// Set to `false` once the normal completion path releases the slot.
    active: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .in_flight
            .retain(|k| !k.matches(&self.source_values, self.expr_idx));
        self.registry.flight_done.notify_all();
    }
}

/// RAII guard removing a `source_values` entry from
/// [`DictEvalRegistryState::in_flight_onpair`] and waking waiting peers if
/// unpacking exits via error or panic.
struct OnPairFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Source array currently held in `in_flight_onpair`.
    source_values: VortexArrayRef,
    /// Set to `false` once the normal completion path releases the slot.
    active: bool,
}

impl Drop for OnPairFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .in_flight_onpair
            .retain(|src| !VortexArrayRef::ptr_eq(src, &self.source_values));
        self.registry.flight_done.notify_all();
    }
}

/// Query-scoped single-flight registry of dictionary-lifted [`ComputedColSpec`]
/// evaluation results, keyed by `(VortexArrayRef::ptr_eq, expr_idx)`.
///
/// At most one concurrent worker evaluates `(source_values, expr_idx)` at a
/// time while peers wait on [`Self::flight_done`] without holding the registry
/// mutex. On fallback (`Ok(None)`) or error, waiting peers re-enter the lock
/// loop so at most one peer can become the next evaluator — never splitting
/// flights or duplicating entries/reservations.
pub(crate) struct SharedDictEvalRegistry {
    /// Query execution memory pool used to pre-charge newly allocated Arrow
    /// dictionary input descriptors (such as `Utf8View` `BinaryView` buffers).
    pool: Arc<dyn MemoryPool>,
    /// Optional node-wide LRU cache of immutable unpacked [`CompressedOnPairDict`]s.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Mutex-protected entry table, in-flight set, retained sources, and reservation.
    inner: Mutex<DictEvalRegistryState>,
    /// Condition variable signaled whenever an in-flight evaluation completes or aborts.
    flight_done: Condvar,
    /// Test-only condition variable signaled whenever a peer parks in `flight_done.wait`.
    #[cfg(test)]
    waiter_arrived: Condvar,
}

impl SharedDictEvalRegistry {
    /// Creates an empty registry charging `pool` under a single shared reservation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self::with_onpair_cache(pool, None)
    }

    /// Creates an empty registry charging `pool` under a single shared
    /// reservation, optionally backed by the node-wide [`DecodedOnPairCache`].
    #[must_use]
    pub(crate) fn with_onpair_cache(
        pool: &Arc<dyn MemoryPool>,
        onpair_cache: Option<Arc<DecodedOnPairCache>>,
    ) -> Self {
        let reservation =
            MemoryConsumer::new("VortexAggregateExec[shared_dict_eval]").register(pool);
        Self {
            pool: Arc::clone(pool),
            onpair_cache,
            inner: Mutex::new(DictEvalRegistryState {
                entries: Vec::new(),
                in_flight: Vec::new(),
                onpair_views: Vec::new(),
                in_flight_onpair: Vec::new(),
                retained_sources: Vec::new(),
                reservation,
                #[cfg(test)]
                waiters: 0,
            }),
            flight_done: Condvar::new(),
            #[cfg(test)]
            waiter_arrived: Condvar::new(),
        }
    }

    /// Blocks until at least `target` threads are parked waiting on an in-flight
    /// evaluation, allowing deterministic concurrency tests without sleeps.
    #[cfg(test)]
    pub(crate) fn wait_until_waiters(&self, target: usize) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.waiters < target {
            guard = self
                .waiter_arrived
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Creates an empty [`MemoryReservation`] against this query's execution
    /// pool for pre-allocating newly materialized Arrow dictionary inputs
    /// (such as `Utf8View` `BinaryView` descriptors).
    #[must_use]
    fn new_decoded_input_reservation(&self) -> MemoryReservation {
        MemoryConsumer::new("VortexAggregateExec[dict_eval_arrow_input]").register(&self.pool)
    }

    /// Returns the bytes currently reserved by this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.reservation.size())
    }

    /// Returns the number of cached evaluated entries stored in this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn entry_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.entries.len())
    }

    /// Returns the number of cached [`CompressedOnPairDict`]s stored in this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn onpair_view_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.onpair_views.len())
    }

    /// Looks up an already-evaluated entry for `(source_values, expr_idx)`
    /// without triggering evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned.
    pub(crate) fn get_if_cached(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
    ) -> DataFusionResult<Option<Arc<CachedEvalResult>>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        Ok(guard
            .entries
            .iter()
            .find(|(k, _)| k.matches(source_values, expr_idx))
            .map(|(_, res)| Arc::clone(res)))
    }

    /// Single-flight lookup-or-evaluate for `(source_values, expr_idx)`.
    ///
    /// At most one concurrent worker executes `build` for a given key while
    /// peers wait on [`Self::flight_done`] (never holding the registry mutex
    /// during evaluation). Returning `Ok(None)` from `build` signals a fallible
    /// expression fallback without caching a result; waiting peers then re-check
    /// the registry under lock so flights never split.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on lock poisoning.
    pub(crate) fn get_or_eval(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        build: impl FnOnce() -> DataFusionResult<Option<CachedEvalResult>>,
    ) -> DataFusionResult<Option<Arc<CachedEvalResult>>> {
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            loop {
                if let Some((_, existing)) = guard
                    .entries
                    .iter()
                    .find(|(k, _)| k.matches(source_values, expr_idx))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                if !guard
                    .in_flight
                    .iter()
                    .any(|k| k.matches(source_values, expr_idx))
                {
                    guard.in_flight.push(DictEvalKey {
                        source_values: source_values.clone(),
                        expr_idx,
                    });
                    break;
                }
                #[cfg(test)]
                {
                    guard.waiters += 1;
                    self.waiter_arrived.notify_all();
                }
                guard = self.flight_done.wait(guard).map_err(|_| {
                    DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
                })?;
                #[cfg(test)]
                {
                    guard.waiters -= 1;
                }
            }
        }

        let mut flight_guard = InFlightGuard {
            registry: self,
            source_values: source_values.clone(),
            expr_idx,
            active: true,
        };

        let built = build();

        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard
            .in_flight
            .retain(|k| !k.matches(source_values, expr_idx));
        flight_guard.active = false;
        self.flight_done.notify_all();

        match built? {
            Some(result) => {
                if let Some((_, existing)) = guard
                    .entries
                    .iter()
                    .find(|(k, _)| k.matches(source_values, expr_idx))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                let source_newly_retained = !guard
                    .retained_sources
                    .iter()
                    .any(|src| VortexArrayRef::ptr_eq(src, source_values));
                let source_bytes = if source_newly_retained {
                    usize::try_from(source_values.nbytes()).unwrap_or(0)
                } else {
                    0
                };
                let grow_bytes = result.allocated_bytes().saturating_add(source_bytes);
                guard.reservation.try_grow(grow_bytes)?;
                if source_newly_retained {
                    guard.retained_sources.push(source_values.clone());
                }
                let arc = Arc::new(result);
                guard.entries.push((
                    DictEvalKey {
                        source_values: source_values.clone(),
                        expr_idx,
                    },
                    Arc::clone(&arc),
                ));
                Ok(Some(arc))
            }
            None => Ok(None),
        }
    }

    /// Single-flight lookup-or-unpack for a query-scoped [`CompressedOnPairDict`]
    /// over `source_values`, consulting the node-wide [`DecodedOnPairCache`]
    /// first and charging both the unpacked view and any newly retained
    /// `source_values` to this registry's [`MemoryReservation`].
    ///
    /// Returns `Ok(None)` when `source_values` is not an `OnPair` array.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if unpacking fails, reserving memory
    /// exceeds the pool limit, or the registry mutex is poisoned.
    pub(crate) fn get_or_build_onpair_view(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CompressedOnPairDict>>> {
        if source_values.as_opt::<OnPair>().is_none() {
            return Ok(None);
        }
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            loop {
                if let Some((_, existing)) = guard
                    .onpair_views
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                if !guard
                    .in_flight_onpair
                    .iter()
                    .any(|src| VortexArrayRef::ptr_eq(src, source_values))
                {
                    guard.in_flight_onpair.push(source_values.clone());
                    break;
                }
                guard = self.flight_done.wait(guard).map_err(|_| {
                    DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
                })?;
            }
        }

        let mut flight_guard = OnPairFlightGuard {
            registry: self,
            source_values: source_values.clone(),
            active: true,
        };

        let built = if let Some(cache) = &self.onpair_cache {
            cache.get_or_try_build(source_values, ctx)
        } else {
            CompressedOnPairDict::try_new(source_values, ctx).map(|o| o.map(Arc::new))
        };

        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard
            .in_flight_onpair
            .retain(|src| !VortexArrayRef::ptr_eq(src, source_values));
        flight_guard.active = false;
        self.flight_done.notify_all();

        match built? {
            Some(arc) => {
                if let Some((_, existing)) = guard
                    .onpair_views
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                let source_newly_retained = !guard
                    .retained_sources
                    .iter()
                    .any(|src| VortexArrayRef::ptr_eq(src, source_values));
                let source_bytes = if source_newly_retained {
                    usize::try_from(source_values.nbytes()).unwrap_or(0)
                } else {
                    0
                };
                let view_bytes = if arc.is_cache_charged() {
                    0
                } else {
                    arc.allocated_bytes()
                };
                let grow_bytes = view_bytes.saturating_add(source_bytes);
                guard.reservation.try_grow(grow_bytes)?;
                if source_newly_retained {
                    guard.retained_sources.push(source_values.clone());
                }
                guard
                    .onpair_views
                    .push((source_values.clone(), Arc::clone(&arc)));
                Ok(Some(arc))
            }
            None => Ok(None),
        }
    }
}

/// One worker-local MRU pointer entry in [`DictEvalCache`].
struct DictEvalEntry {
    /// Unwrapped dictionary values array handle keyed by pointer identity.
    source_values: VortexArrayRef,
    /// Computed-column expression index in [`VortexAggregateSpec::computed_cols`].
    expr_idx: usize,
    /// Shared evaluated dictionary result owned and accounted by [`SharedDictEvalRegistry`].
    result: Arc<CachedEvalResult>,
}

/// One cached decoded Arrow input array for a dictionary `values` array so
/// multiple expressions over the same `Dict` column (e.g. `REGEXP_REPLACE(Referer)`
/// and `length(Referer)`) decompress `Shared(OnPair)` at most once per dictionary.
struct CachedDecodedInput {
    /// Unwrapped dictionary values array handle keyed by pointer identity.
    source_values: VortexArrayRef,
    /// Target Arrow [`DataType`] the dictionary values were decoded into.
    data_type: DataType,
    /// Decoded Arrow array backing expression evaluation.
    array: ArrayRef,
    /// Estimated heap bytes retained by [`Self::array`].
    allocated_bytes: usize,
    /// Live query-pool reservation backing [`Self::allocated_bytes`] while
    /// this decoded Arrow input remains cached.
    _reservation: Option<MemoryReservation>,
}

/// Per-worker lightweight L1 MRU cache of [`SharedDictEvalRegistry`] handles
/// keyed by `(VortexArrayRef::ptr_eq, expr_idx)` plus per-worker sparsity tracking.
#[derive(Default)]
pub(crate) struct DictEvalCache {
    entries: Vec<DictEvalEntry>,
    /// Cumulative filtered rows observed per `(source_ptr, dict_len, expr_idx)`
    /// without retaining any `VortexArrayRef` buffers, so filtered scans (e.g.
    /// `WHERE Referer <> ''`) lift after a few segments while tiny point queries
    /// skip full-dictionary evaluation.
    seen_rows: Vec<(usize, usize, usize, usize)>,
    /// Cached decoded Arrow input arrays keyed by `(source_values, DataType)`.
    decoded_inputs: Vec<CachedDecodedInput>,
}

impl DictEvalCache {
    /// Estimates heap bytes owned directly by this worker's scratch cache
    /// (excluding shared results already accounted in [`SharedDictEvalRegistry`]).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.decoded_inputs.iter().map(|i| i.allocated_bytes).sum()
    }

    /// Drops all cached dictionary evaluation results.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.seen_rows.clear();
        self.decoded_inputs.clear();
    }

    /// Records `rows` seen for `(source_values, expr_idx)` by raw pointer
    /// identity (retaining zero array references) and returns the updated
    /// cumulative row count.
    fn record_seen_rows(
        &mut self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        rows: usize,
    ) -> usize {
        let ptr_addr = std::ptr::from_ref(source_values.dtype()) as usize;
        let dict_len = source_values.len();
        if let Some(pos) = self
            .seen_rows
            .iter()
            .position(|&(p, l, ei, _)| p == ptr_addr && l == dict_len && ei == expr_idx)
        {
            let total = self.seen_rows[pos].3.saturating_add(rows);
            self.seen_rows[pos].3 = total;
            return total;
        }
        if self.seen_rows.len() >= MAX_DICT_EVAL_CACHE_ENTRIES {
            self.seen_rows.pop();
        }
        self.seen_rows
            .insert(0, (ptr_addr, dict_len, expr_idx, rows));
        rows
    }

    /// Looks up or decodes `source_values` to an Arrow `ArrayRef` matching
    /// `expected_field`, sharing decoded `VarBinViewArray`s through `shared_dicts`
    /// so `OnPair` string dictionaries are never decompressed twice.
    ///
    /// Newly allocated backing bytes — including `BinaryView` descriptor arrays
    /// (`len * 16`) materialized when projecting a charged `FlatDict` to
    /// `Utf8View`/`BinaryView` — are reserved against `shared_eval`'s query
    /// `MemoryPool` **before** materialization and kept charged while retained.
    /// Repeated lookups for the same `(source_values, expected_dt)` reuse the
    /// cached entry and share its single reservation.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if pre-allocation memory admission fails
    /// or Arrow conversion/casting fails.
    fn get_or_decode_arrow_input(
        &mut self,
        source_values: &VortexArrayRef,
        expected_field: &arrow::datatypes::Field,
        shared_eval: &SharedDictEvalRegistry,
        shared_dicts: Option<&SharedBorrowedDictRegistry>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<ArrayRef> {
        let expected_dt = expected_field.data_type();
        if let Some(pos) = self.decoded_inputs.iter().position(|e| {
            e.data_type == *expected_dt && VortexArrayRef::ptr_eq(&e.source_values, source_values)
        }) {
            if pos != 0 {
                let entry = self.decoded_inputs.remove(pos);
                self.decoded_inputs.insert(0, entry);
            }
            return Ok(Arc::clone(&self.decoded_inputs[0].array));
        }

        let reservation = shared_eval.new_decoded_input_reservation();
        let (arrow_vals, did_cast, descriptor_bytes, backed_by_shared_dict) =
            if is_str_or_bin_type(expected_dt)
                && let Some(registry) = shared_dicts
            {
                let (_, vbv) = registry.get_or_decode_varbinview(source_values, ctx)?;
                let pre_alloc = vbv.arrow_allocation_bytes(expected_dt);
                if pre_alloc > 0 {
                    reservation.try_grow(pre_alloc)?;
                }
                let (arr, did_cast_inner) = vbv.to_arrow_array(expected_dt, expected_field, ctx)?;
                (arr, did_cast_inner, pre_alloc, true)
            } else if let Some(retained) =
                crate::storage::file_cache::extract_retained_flat_dict(source_values)
            {
                let is_charged = retained.is_charged();
                let vbv =
                    crate::storage::CachedDecodedVarBinView::from_retained_flat_dict(retained);
                let pre_alloc = vbv.arrow_allocation_bytes(expected_dt);
                if pre_alloc > 0 {
                    reservation.try_grow(pre_alloc)?;
                }
                let (arr, did_cast_inner) = vbv.to_arrow_array(expected_dt, expected_field, ctx)?;
                (arr, did_cast_inner, pre_alloc, is_charged)
            } else {
                let pre_alloc = usize::try_from(source_values.nbytes()).unwrap_or(0);
                if pre_alloc > 0 {
                    reservation.try_grow(pre_alloc)?;
                }
                let arr = source_values
                    .clone()
                    .execute_arrow(Some(expected_field), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let (arr, did_cast_inner) = if arr.data_type() == expected_dt {
                    (arr, false)
                } else {
                    (
                        arrow::compute::cast(&arr, expected_dt)
                            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?,
                        true,
                    )
                };
                (arr, did_cast_inner, 0, false)
            };
        // Avoid double-charging zero-copy Arrow string/offset buffers already
        // accounted in `SharedBorrowedDictRegistry` or `ImmutableFileCache`,
        // while keeping newly allocated `BinaryView` descriptor buffers (and
        // any cast buffers) charged for their full cached lifetime.
        let allocated_bytes = if backed_by_shared_dict && !did_cast {
            descriptor_bytes
        } else {
            arrow_vals.get_array_memory_size()
        };
        let current_reserved = reservation.size();
        if allocated_bytes > current_reserved {
            reservation.try_grow(allocated_bytes - current_reserved)?;
        } else if allocated_bytes < current_reserved {
            reservation.shrink(current_reserved - allocated_bytes);
        }
        let held_reservation = (allocated_bytes > 0).then_some(reservation);
        if self.decoded_inputs.len() >= 16 {
            self.decoded_inputs.pop();
        }
        self.decoded_inputs.insert(
            0,
            CachedDecodedInput {
                source_values: source_values.clone(),
                data_type: expected_dt.clone(),
                array: Arc::clone(&arrow_vals),
                allocated_bytes,
                _reservation: held_reservation,
            },
        );
        Ok(arrow_vals)
    }

    /// Looks up a cached evaluation for `(source_values, expr_idx)` and touches MRU.
    fn get(
        &mut self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
    ) -> Option<&CachedEvalResult> {
        let pos = self.entries.iter().position(|e| {
            e.expr_idx == expr_idx && VortexArrayRef::ptr_eq(&e.source_values, source_values)
        })?;
        if pos != 0 {
            let entry = self.entries.remove(pos);
            self.entries.insert(0, entry);
        }
        Some(self.entries[0].result.as_ref())
    }

    /// Inserts a shared evaluated dictionary handle at the MRU head.
    fn insert(
        &mut self,
        source_values: VortexArrayRef,
        expr_idx: usize,
        result: Arc<CachedEvalResult>,
    ) {
        if self.entries.len() >= MAX_DICT_EVAL_CACHE_ENTRIES {
            self.entries.pop();
        }
        self.entries.insert(
            0,
            DictEvalEntry {
                source_values,
                expr_idx,
                result,
            },
        );
    }
}

/// Borrowed query and worker context for dictionary-lifted expression evaluation.
pub(crate) struct DictEvalCtx<'a> {
    /// Worker-local L1 pointer cache and sparsity tracker.
    pub(crate) cache: &'a mut DictEvalCache,
    /// Query-scoped single-flight dictionary evaluation registry.
    pub(crate) shared_eval: &'a SharedDictEvalRegistry,
    /// Optional shared borrowed string dictionary registry.
    pub(crate) shared_dicts: Option<&'a SharedBorrowedDictRegistry>,
    /// Vortex session for Arrow-to-Vortex array conversion.
    pub(crate) session: &'a VortexSession,
    /// Worker Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
}

/// Materializes all `computed_cols` onto `seg.columns` in order so downstream
/// operators index computed columns identically to raw scan columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if expression evaluation or Arrow/Vortex
/// conversion fails on actually referenced rows.
pub(crate) fn materialize_computed_cols(
    seg: &mut DecodedSegment,
    computed_cols: &[ComputedColSpec],
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<()> {
    if computed_cols.is_empty() || seg.len == 0 {
        return Ok(());
    }
    let mut new_cols = Vec::with_capacity(computed_cols.len());
    for (expr_idx, spec) in computed_cols.iter().enumerate() {
        let col = eval_computed_col(seg, expr_idx, spec, eval_ctx)?;
        new_cols.push(col);
    }
    seg.columns.extend(new_cols);
    Ok(())
}

/// Evaluates one [`ComputedColSpec`] against `seg`, lifting over
/// [`VortexColumn::Dict`] through [`SharedDictEvalRegistry`] or executing native
/// primitive kernels when eligible and falling back cleanly otherwise.
fn eval_computed_col(
    seg: &DecodedSegment,
    expr_idx: usize,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<VortexColumn> {
    if let Some(NativeKernel::TimestampSecondsPart(part)) = spec.native_kernel
        && spec.input_proj_cols.len() == 1
    {
        match &seg.columns[spec.input_proj_cols[0]] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                len,
            } => {
                if let Some(col) = try_eval_native_timestamp_part(
                    array,
                    validity,
                    *offset,
                    *len,
                    part,
                    spec.output_field.data_type(),
                ) {
                    return Ok(col);
                }
            }
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                len,
            } => {
                if let Some(col) = try_eval_native_timestamp_part_packed(
                    array,
                    validity,
                    *offset,
                    *len,
                    part,
                    spec.output_field.data_type(),
                    eval_ctx.ctx,
                )? {
                    return Ok(col);
                }
            }
            _ => {}
        }
    }
    if spec.input_proj_cols.len() == 1
        && !matches!(spec.output_field.data_type(), DataType::Boolean)
        && let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            len,
            ..
        } = &seg.columns[spec.input_proj_cols[0]]
    {
        // When the expression maps NULL -> non-null (e.g. COALESCE) and this
        // segment actually contains null codes, evaluate on the segment directly
        // to preserve exact SQL null semantics.
        let needs_null_remap = spec.maps_null_to_non_null && !codes_validity.all_true();
        if !needs_null_remap {
            if let Some(cached) = eval_ctx.cache.get(values, expr_idx) {
                return cached_result_to_col(cached, codes, codes_validity, *offset, *len);
            }
            if let Some(shared_hit) = eval_ctx.shared_eval.get_if_cached(values, expr_idx)? {
                eval_ctx
                    .cache
                    .insert(values.clone(), expr_idx, Arc::clone(&shared_hit));
                return cached_result_to_col(
                    shared_hit.as_ref(),
                    codes,
                    codes_validity,
                    *offset,
                    *len,
                );
            }
            // Sparsity gate: skip full-dict evaluation on tiny point queries,
            // but lift immediately on native kernels, small dicts, dense segments,
            // or once cumulative filtered rows for this dict reach `dict_len / 8`.
            let dict_len = values.len();
            let cumulative_rows = eval_ctx.cache.record_seen_rows(values, expr_idx, *len);
            let allow_full_dict = spec.native_kernel.is_some()
                || dict_len <= 256
                || cumulative_rows.saturating_mul(8) >= dict_len;
            if allow_full_dict
                && let Some(eval_res) =
                    eval_ctx.shared_eval.get_or_eval(values, expr_idx, || {
                        try_eval_on_dict_values(
                            values,
                            spec,
                            eval_ctx.cache,
                            eval_ctx.shared_eval,
                            eval_ctx.shared_dicts,
                            eval_ctx.session,
                            eval_ctx.ctx,
                        )
                    })?
            {
                eval_ctx
                    .cache
                    .insert(values.clone(), expr_idx, Arc::clone(&eval_res));
                return cached_result_to_col(
                    eval_res.as_ref(),
                    codes,
                    codes_validity,
                    *offset,
                    *len,
                );
            }
        }
    }
    eval_segment_rowwise(seg, spec, eval_ctx.ctx)
}

/// Evaluates `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col))`
/// directly over a primitive `i32`/`i64` epoch-seconds slice into a
/// [`VortexColumn::Primitive`] with zero Arrow `RecordBatch` round-trip.
fn try_eval_native_timestamp_part(
    array: &PrimitiveArray,
    validity: &Mask,
    offset: usize,
    len: usize,
    part: TimePart,
    output_dt: &DataType,
) -> Option<VortexColumn> {
    let sliced_validity = validity.slice(offset..(offset + len));
    let vx_validity = vortex::array::validity::Validity::from_mask(
        sliced_validity.clone(),
        vortex::dtype::Nullability::Nullable,
    );
    macro_rules! build_prim {
        ($src:expr, $to_i64:expr) => {{
            let slice = &$src[offset..offset + len];
            let prim = match output_dt {
                DataType::Int32 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(part.extract_seconds(($to_i64)(v)));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                DataType::Int64 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(i64::from(part.extract_seconds(($to_i64)(v))));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                DataType::Float64 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(f64::from(part.extract_seconds(($to_i64)(v))));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                _ => return None,
            };
            Some(VortexColumn::Primitive {
                array: prim,
                validity: sliced_validity,
                offset: 0,
                len,
            })
        }};
    }
    match array.ptype() {
        PType::I32 => build_prim!(array.as_slice::<i32>(), i64::from),
        PType::I64 => build_prim!(array.as_slice::<i64>(), |v: i64| v),
        _ => None,
    }
}

/// Evaluates `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col))`
/// over a FastLanes [`VortexColumn::PackedPrimitive`] `i32`/`i64` column by
/// streaming 1,024-element L1 stack chunks with zero intermediate array allocation.
fn try_eval_native_timestamp_part_packed(
    array: &VortexArrayRef,
    validity: &Mask,
    offset: usize,
    len: usize,
    part: TimePart,
    output_dt: &DataType,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexColumn>> {
    let sliced = if offset == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let sliced_validity = validity.slice(offset..(offset + len));
    let vx_validity = vortex::array::validity::Validity::from_mask(
        sliced_validity.clone(),
        vortex::dtype::Nullability::Nullable,
    );
    macro_rules! stream_ts {
        ($ty:ty, $to_i64:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            match output_dt {
                DataType::Int32 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(part.extract_seconds(($to_i64)(v)));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                DataType::Int64 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(i64::from(part.extract_seconds(($to_i64)(v))));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                DataType::Float64 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(f64::from(part.extract_seconds(($to_i64)(v))));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                _ => None,
            }
        }};
    }
    let prim = match sliced.dtype() {
        vortex::dtype::DType::Primitive(PType::I32, _) => stream_ts!(i32, i64::from),
        vortex::dtype::DType::Primitive(PType::I64, _) => stream_ts!(i64, |v: i64| v),
        _ => None,
    };
    Ok(prim.map(|array| VortexColumn::Primitive {
        array,
        validity: sliced_validity,
        offset: 0,
        len,
    }))
}

/// Converts a [`CachedEvalResult`] into a [`VortexColumn`] sharing the
/// dictionary's original `codes` and `codes_validity`.
fn cached_result_to_col(
    cached: &CachedEvalResult,
    codes: &DictCodes,
    codes_validity: &Mask,
    offset: usize,
    len: usize,
) -> DataFusionResult<VortexColumn> {
    match cached {
        CachedEvalResult::Values { values, compacted } => Ok(VortexColumn::Dict {
            codes: codes.clone(),
            codes_validity: codes_validity.clone(),
            values: values.clone(),
            compacted: compacted.clone(),
            offset,
            len,
        }),
        CachedEvalResult::Constant(scalar) => {
            let arr = scalar.to_array_of_size(len)?;
            Ok(VortexColumn::ArrowFallback {
                array: arr,
                offset: 0,
                len,
            })
        }
    }
}

/// Attempts to evaluate `spec` once over the dictionary's `values` array,
/// automatically compacting low-cardinality GROUP BY key outputs
/// (`unique_len * 2 <= dict_len` for `dict_len >= 256`).
///
/// Returns `Ok(None)` if full-dict evaluation returns an error (e.g. a fallible
/// `CAST` on an unreferenced filtered-out dictionary entry), signaling the caller
/// to fall back cleanly to segment row-wise evaluation.
fn try_eval_on_dict_values(
    values: &VortexArrayRef,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    shared_eval: &SharedDictEvalRegistry,
    shared_dicts: Option<&SharedBorrowedDictRegistry>,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    // 1. Native Vortex ByteLength / BitLength kernel fast path (zero OnPair decompression!).
    if let Some(kernel @ (NativeKernel::ByteLength | NativeKernel::BitLength)) = spec.native_kernel
        && let Some(res) =
            try_eval_native_byte_length(values, kernel, spec.output_field.data_type(), ctx)?
    {
        return Ok(Some(CachedEvalResult::Values {
            values: res,
            compacted: None,
        }));
    }

    // 2. Native OnPair prefix-only URL host extraction with fused compaction
    // (stops decoding at closing `/`, shares the unpacked `SharedOnPairView`).
    if let Some(NativeKernel::PrefixDelimExtract(pattern)) = spec.native_kernel
        && let Some(view) = shared_eval.get_or_build_onpair_view(values, ctx)?
    {
        let (result, _, _) = eval_native_prefix_delim_inner(
            &view,
            pattern,
            spec.output_field.as_ref(),
            spec.is_group_key,
        )?;
        return Ok(Some(result));
    }

    // 3. Generic DataFusion PhysicalExpr evaluation over 1-column Arrow batch of `values`,
    // reusing the cached decoded Arrow input array across multiple expressions on the same dict.
    let expected_field = spec.input_schema.field(0);
    let arrow_vals =
        cache.get_or_decode_arrow_input(values, expected_field, shared_eval, shared_dicts, ctx)?;
    let dict_batch = RecordBatch::try_new(Arc::clone(&spec.input_schema), vec![arrow_vals])
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;

    let Ok(col_val) = spec.expr.evaluate(&dict_batch) else {
        // Fallible expression on an unreferenced dict entry: fall back to segment row-wise eval!
        return Ok(None);
    };
    match col_val {
        ColumnarValue::Scalar(s) => Ok(Some(CachedEvalResult::Constant(s))),
        ColumnarValue::Array(arr) => {
            let target_dt = spec.output_field.data_type();
            let arr = if arr.data_type() == target_dt {
                arr
            } else {
                arrow::compute::cast(&arr, target_dt)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
            };
            let vx_arr = session
                .arrow()
                .from_arrow_array(arr, spec.output_field.as_ref())
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let compacted = if spec.is_group_key {
                try_compact_str_values(&vx_arr, ctx)?
            } else {
                None
            };
            Ok(Some(CachedEvalResult::Values {
                values: vx_arr,
                compacted,
            }))
        }
    }
}

/// Fast matcher checking whether any `OnPair` tail token code contains `b'\n'`.
///
/// Production `OnPair` dictionaries always include all 256 single-byte tokens
/// (including `b'\n'`). Classifying the dictionary once selects the narrowest
/// tail check: immediate `false`, an auto-vectorized `u16` slice scan for the
/// common single-token case, or an L1-resident bitset when multiple tokens
/// contain `b'\n'`.
enum NewlineTokenMatcher {
    /// No token in the dictionary contains `b'\n'`.
    None,
    /// Exactly one token in the dictionary contains `b'\n'`.
    Single(u16),
    /// Two or more tokens contain `b'\n'`; checked via an L1-resident bitset.
    Bitset(Vec<u64>),
}

impl NewlineTokenMatcher {
    /// Builds the narrowest newline matcher directly from precomputed
    /// [`TokenDelimMeta`] entries without rescanning token bytes.
    fn from_meta(token_meta: &[TokenDelimMeta]) -> Self {
        let num_tokens = token_meta.len();
        let mut first: Option<u16> = None;
        let mut words: Option<Vec<u64>> = None;
        for (id, &meta) in token_meta.iter().enumerate() {
            if meta.has_newline() {
                let code = u16::try_from(id).expect("OnPair token ID fits in u16");
                if let Some(w) = words.as_mut() {
                    w[id >> 6] |= 1u64 << (id & 63);
                } else if let Some(prev) = first {
                    let mut w = vec![0u64; num_tokens.div_ceil(64)];
                    let p = usize::from(prev);
                    w[p >> 6] |= 1u64 << (p & 63);
                    w[id >> 6] |= 1u64 << (id & 63);
                    words = Some(w);
                } else {
                    first = Some(code);
                }
            }
        }
        if let Some(w) = words {
            Self::Bitset(w)
        } else if let Some(code) = first {
            Self::Single(code)
        } else {
            Self::None
        }
    }

    /// Returns `true` when any token code in `tail_codes` decodes to bytes
    /// containing `b'\n'`.
    #[inline]
    fn any_contains_newline(&self, tail_codes: &[u16]) -> bool {
        match self {
            Self::None => false,
            Self::Single(nl_code) => tail_codes.contains(nl_code),
            Self::Bitset(words) => tail_codes.iter().any(|&code| {
                let idx = usize::from(code);
                let word = words.get(idx >> 6).copied().unwrap_or(0);
                (word & (1u64 << (idx & 63))) != 0
            }),
        }
    }
}

/// Execution counters returned by [`eval_native_prefix_delim_with_stats`] for
/// verifying prefix-only early stopping in unit tests.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrefixDelimStats {
    /// Rows that halted token expansion at the closing `'/'` without decoding
    /// their remaining tail tokens.
    pub(crate) early_stopped_rows: usize,
    /// Total trailing token codes skipped across all early-stopped rows.
    pub(crate) tail_tokens_skipped: usize,
}

/// Test-visible entry point returning both the extracted [`CachedEvalResult`]
/// and [`PrefixDelimStats`] proving that prefix-only early stopping executed.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if unpacking the `OnPair` dictionary fails or
/// compacted dictionary cardinality exceeds `u32::MAX`.
#[cfg(test)]
pub(crate) fn eval_native_prefix_delim_with_stats(
    values: &VortexArrayRef,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(CachedEvalResult, PrefixDelimStats)>> {
    let Some(view) = CompressedOnPairDict::try_new(values, ctx)? else {
        return Ok(None);
    };
    let (res, early_stopped_rows, tail_tokens_skipped) =
        eval_native_prefix_delim_inner(&view, pattern, output_field, compact_group_key)?;
    Ok(Some((
        res,
        PrefixDelimStats {
            early_stopped_rows,
            tail_tokens_skipped,
        },
    )))
}

/// Incremental 2-state prefix-only URL host extractor for one compressed
/// `OnPair` row using precomputed [`TokenDelimMeta`] for O(1) per-token
/// delimiter and newline checks.
///
/// - **State 0 (Scheme):** appends tokens until `scratch.len() >= 8` (or end of
///   row) and checks `http://` / `https://` once; non-matching rows bulk-append
///   remaining tokens with zero further checks.
/// - **State 1 (Host):** checks each token's [`TokenDelimMeta`] in O(1) without
///   scanning token bytes for `'/'`, strips optional `"www."` (preserving
///   `http://www./...` backtracking), checks tail tokens via `token_meta` and
///   `nl_matcher`, and returns `(extracted_slice, skipped_tail_token_count)`.
#[inline]
fn extract_prefix_delim_row<'a>(
    view: &CompressedOnPairDict,
    row: usize,
    pattern: PrefixDelimPattern,
    token_meta: &[TokenDelimMeta],
    nl_matcher: &NewlineTokenMatcher,
    scratch: &'a mut Vec<u8>,
) -> (&'a [u8], usize) {
    scratch.clear();
    let codes = view.row_codes(row);
    let mut idx = 0usize;
    let mut last_tok_start = 0usize;

    // State 0 (Scheme): decode tokens until >= 8 bytes (or end of row).
    while idx < codes.len() && scratch.len() < 8 {
        last_tok_start = scratch.len();
        scratch.extend_from_slice(view.dict_token(codes[idx]));
        idx += 1;
    }
    let host_start = if scratch.starts_with(b"http://") {
        7
    } else if scratch.starts_with(b"https://") {
        8
    } else {
        for &c in &codes[idx..] {
            scratch.extend_from_slice(view.dict_token(c));
        }
        return (scratch.as_slice(), 0);
    };

    // If State 0 decoded past `host_start`, only `codes[idx - 1]` spans bytes
    // at `>= host_start` because `last_tok_start < 8`.
    if scratch.len() > host_start {
        let last_code = codes[idx - 1];
        let last_meta = token_meta[usize::from(last_code)];
        if last_meta.has_slash() {
            let slash_pos = match last_meta.first_slash_offset(view.dict_token(last_code)) {
                Some(rel) if last_tok_start + rel >= host_start => Some(last_tok_start + rel),
                _ => scratch[host_start..]
                    .iter()
                    .position(|&b| b == b'/')
                    .map(|rel| host_start + rel),
            };
            if let Some(slash_pos) = slash_pos {
                let remaining_codes = &codes[idx..];
                if slash_pos == host_start {
                    for &c in remaining_codes {
                        scratch.extend_from_slice(view.dict_token(c));
                    }
                    return (scratch.as_slice(), 0);
                }
                let tail_has_newline = (last_meta.has_newline()
                    && scratch[slash_pos + 1..].contains(&b'\n'))
                    || nl_matcher.any_contains_newline(remaining_codes);
                if tail_has_newline {
                    for &c in remaining_codes {
                        scratch.extend_from_slice(view.dict_token(c));
                    }
                    return (scratch.as_slice(), 0);
                }
                let cap_start = if pattern.strip_www
                    && slash_pos - host_start > 4
                    && scratch[host_start..host_start + 4] == *b"www."
                {
                    host_start + 4
                } else {
                    host_start
                };
                return (&scratch[cap_start..slash_pos], remaining_codes.len());
            }
        }
    }

    // State 1 (Host): check each token's precomputed metadata in O(1) without
    // scanning token bytes for '/'.
    while idx < codes.len() {
        let code = codes[idx];
        let meta = token_meta[usize::from(code)];
        let tok = view.dict_token(code);
        if !meta.has_slash() {
            scratch.extend_from_slice(tok);
            idx += 1;
            continue;
        }
        let rel = meta
            .first_slash_offset(tok)
            .expect("has_slash guarantees a slash offset");
        let slash_pos = scratch.len() + rel;
        let remaining_codes = &codes[idx + 1..];
        if slash_pos == host_start {
            scratch.extend_from_slice(tok);
            for &c in remaining_codes {
                scratch.extend_from_slice(view.dict_token(c));
            }
            return (scratch.as_slice(), 0);
        }
        let tail_has_newline = (meta.has_newline() && tok[rel + 1..].contains(&b'\n'))
            || nl_matcher.any_contains_newline(remaining_codes);
        if tail_has_newline {
            scratch.extend_from_slice(tok);
            for &c in remaining_codes {
                scratch.extend_from_slice(view.dict_token(c));
            }
            return (scratch.as_slice(), 0);
        }
        scratch.extend_from_slice(&tok[..rel]);
        let cap_start = if pattern.strip_www
            && slash_pos - host_start > 4
            && scratch[host_start..host_start + 4] == *b"www."
        {
            host_start + 4
        } else {
            host_start
        };
        return (&scratch[cap_start..slash_pos], remaining_codes.len());
    }

    (scratch.as_slice(), 0)
}

/// Evaluates an anchored URL-host [`PrefixDelimPattern`] over a shared unpacked
/// [`CompressedOnPairDict`], fusing `FlatTagTable` compaction directly when
/// `compact_group_key && n >= MIN_COMPACT_DICT_LEN` so low-cardinality GROUP BY
/// keys never allocate a full `N`-entry intermediate `VarBinViewArray`.
///
/// If unique cardinality exceeds `N / 2`, aborts compaction cleanly,
/// reconstructs rows `0..row`, and finishes building the full `N`-entry
/// `VarBinViewArray`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if compacted dictionary cardinality
/// exceeds `u32::MAX`.
fn eval_native_prefix_delim_inner(
    view: &CompressedOnPairDict,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
) -> DataFusionResult<(CachedEvalResult, usize, usize)> {
    let token_meta = view.token_delim_meta();
    let nl_matcher = NewlineTokenMatcher::from_meta(token_meta);
    let n = view.len();
    let all_valid = view.all_valid();
    let nullability = if output_field.is_nullable() || !all_valid {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    };
    let mut scratch = Vec::with_capacity(256);
    let mut early_stopped_rows = 0usize;
    let mut tail_tokens_skipped = 0usize;

    if compact_group_key && n >= MIN_COMPACT_DICT_LEN {
        let max_unique = n / 2;
        let init_cap = max_unique.min(4096);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_hashes: Vec<u64> = Vec::with_capacity(init_cap);
        let mut unique_arena: Vec<u8> = Vec::with_capacity(init_cap.saturating_mul(16));
        let mut unique_offsets: Vec<usize> = Vec::with_capacity(init_cap.saturating_add(1));
        unique_offsets.push(0);
        let mut remap: Vec<u32> = Vec::with_capacity(n);

        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let (out_slice, skipped) =
                extract_prefix_delim_row(view, row, pattern, token_meta, &nl_matcher, &mut scratch);
            if skipped > 0 {
                early_stopped_rows += 1;
                tail_tokens_skipped += skipped;
            }
            let h = table_hash(hasher.hash_bytes(out_slice));
            if let Some(&cid) = table.find(h, |&cid| {
                let ci = cid as usize;
                &unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]] == out_slice
            }) {
                remap.push(cid);
            } else if unique_hashes.len() >= max_unique {
                // Compaction abort (`unique_len > n / 2`): reconstruct rows
                // `0..row` from `remap`, append `row`, then continue directly.
                let mut full_builder = VarBinViewBuilder::with_capacity_in(
                    DType::Utf8(nullability),
                    n,
                    BufferAllocatorRef::static_ref().clone(),
                );
                for &cid in &remap {
                    if cid == COMPACT_NULL_ID {
                        full_builder.append_null();
                    } else {
                        let ci = cid as usize;
                        full_builder.append_value(
                            &unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]],
                        );
                    }
                }
                full_builder.append_value(out_slice);
                drop(table);
                drop(unique_hashes);
                drop(unique_arena);
                drop(unique_offsets);
                drop(remap);
                for rem_row in (row + 1)..n {
                    if !all_valid && !view.is_valid(rem_row) {
                        full_builder.append_null();
                        continue;
                    }
                    let (rem_slice, rem_skipped) = extract_prefix_delim_row(
                        view,
                        rem_row,
                        pattern,
                        token_meta,
                        &nl_matcher,
                        &mut scratch,
                    );
                    if rem_skipped > 0 {
                        early_stopped_rows += 1;
                        tail_tokens_skipped += rem_skipped;
                    }
                    full_builder.append_value(rem_slice);
                }
                return Ok((
                    CachedEvalResult::Values {
                        values: full_builder.finish_into_varbinview().into_array(),
                        compacted: None,
                    },
                    early_stopped_rows,
                    tail_tokens_skipped,
                ));
            } else {
                let cid = u32::try_from(unique_hashes.len()).map_err(|_| {
                    DataFusionError::Execution("compacted dictionary length exceeds u32".to_owned())
                })?;
                unique_arena.extend_from_slice(out_slice);
                unique_offsets.push(unique_arena.len());
                unique_hashes.push(h);
                table.insert_unique(h, cid, |&existing_cid| unique_hashes[existing_cid as usize]);
                remap.push(cid);
            }
        }

        let unique_len = unique_hashes.len();
        let mut unique_builder = VarBinViewBuilder::with_capacity_in(
            DType::Utf8(Nullability::NonNullable),
            unique_len,
            BufferAllocatorRef::static_ref().clone(),
        );
        for ci in 0..unique_len {
            unique_builder.append_value(&unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]]);
        }
        let unique_values = unique_builder.finish_into_varbinview().into_array();
        return Ok((
            CachedEvalResult::Values {
                values: unique_values.clone(),
                compacted: Some(CompactedDict {
                    remap: Arc::new(remap),
                    unique_values,
                }),
            },
            early_stopped_rows,
            tail_tokens_skipped,
        ));
    }

    let mut builder = VarBinViewBuilder::with_capacity_in(
        DType::Utf8(nullability),
        n,
        BufferAllocatorRef::static_ref().clone(),
    );
    for row in 0..n {
        if !all_valid && !view.is_valid(row) {
            builder.append_null();
            continue;
        }
        let (out_slice, skipped) =
            extract_prefix_delim_row(view, row, pattern, token_meta, &nl_matcher, &mut scratch);
        if skipped > 0 {
            early_stopped_rows += 1;
            tail_tokens_skipped += skipped;
        }
        builder.append_value(out_slice);
    }

    Ok((
        CachedEvalResult::Values {
            values: builder.finish_into_varbinview().into_array(),
            compacted: None,
        },
        early_stopped_rows,
        tail_tokens_skipped,
    ))
}

/// Deduplicates a string/binary dictionary of length `N >= 256` into a
/// [`CompactedDict`] whenever `unique_len * 2 <= N`, preserving `NULL`s as
/// [`COMPACT_NULL_ID`] (`u32::MAX`).
fn try_compact_str_values(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CompactedDict>> {
    let n = values.len();
    if n < MIN_COMPACT_DICT_LEN || !matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(None);
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        let all_valid = true;
        let max_unique = n / 2;
        let init_cap = max_unique.min(4096);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_src_idx: Vec<usize> = Vec::with_capacity(init_cap);
        let mut unique_hashes: Vec<u64> = Vec::with_capacity(init_cap);
        let mut remap: Vec<u32> = Vec::with_capacity(n);
        let _ = all_valid;
        for i in 0..n {
            let code = u32::try_from(i).map_err(|_| {
                DataFusionError::Execution("flat dict index exceeds u32".to_owned())
            })?;
            let bytes = flat.get_bytes(code).ok_or_else(|| {
                DataFusionError::Execution("flat dict index out of bounds".to_owned())
            })?;
            let h = table_hash(hasher.hash_bytes(bytes));
            if let Some(&cid) = table.find(h, |&cid| {
                let src_code = u32::try_from(unique_src_idx[cid as usize]).unwrap_or(u32::MAX);
                flat.get_bytes(src_code) == Some(bytes)
            }) {
                remap.push(cid);
            } else {
                if unique_src_idx.len() >= max_unique {
                    return Ok(None);
                }
                let cid = u32::try_from(unique_src_idx.len()).map_err(|_| {
                    DataFusionError::Execution("compacted dictionary length exceeds u32".to_owned())
                })?;
                unique_src_idx.push(i);
                unique_hashes.push(h);
                table.insert_unique(h, cid, |&existing_cid| unique_hashes[existing_cid as usize]);
                remap.push(cid);
            }
        }
        let unique_dtype = match values.dtype() {
            DType::Binary(_) => DType::Binary(Nullability::NonNullable),
            _ => DType::Utf8(Nullability::NonNullable),
        };
        let mut builder = VarBinViewBuilder::with_capacity_in(
            unique_dtype,
            unique_src_idx.len(),
            BufferAllocatorRef::static_ref().clone(),
        );
        for &src_i in &unique_src_idx {
            let src_code = u32::try_from(src_i).unwrap_or(u32::MAX);
            builder.append_value(flat.get_bytes(src_code).unwrap_or(&[]));
        }
        return Ok(Some(CompactedDict {
            remap: Arc::new(remap),
            unique_values: builder.finish_into_varbinview().into_array(),
        }));
    }
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = validity.all_true();
    let max_unique = n / 2;
    let init_cap = max_unique.min(4096);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
    let mut unique_src_idx: Vec<usize> = Vec::with_capacity(init_cap);
    let mut unique_hashes: Vec<u64> = Vec::with_capacity(init_cap);
    let mut remap: Vec<u32> = Vec::with_capacity(n);

    for i in 0..n {
        if !all_valid && !validity.value(i) {
            remap.push(COMPACT_NULL_ID);
            continue;
        }
        let bytes = varbinview_bytes_at(&vbv, i);
        let h = table_hash(hasher.hash_bytes(bytes));
        if let Some(&cid) = table.find(h, |&cid| {
            varbinview_bytes_at(&vbv, unique_src_idx[cid as usize]) == bytes
        }) {
            remap.push(cid);
        } else {
            if unique_src_idx.len() >= max_unique {
                return Ok(None);
            }
            let cid = u32::try_from(unique_src_idx.len()).map_err(|_| {
                DataFusionError::Execution("compacted dictionary length exceeds u32".to_owned())
            })?;
            unique_src_idx.push(i);
            unique_hashes.push(h);
            table.insert_unique(h, cid, |&existing_cid| unique_hashes[existing_cid as usize]);
            remap.push(cid);
        }
    }

    let unique_dtype = match values.dtype() {
        DType::Binary(_) => DType::Binary(Nullability::NonNullable),
        _ => DType::Utf8(Nullability::NonNullable),
    };
    let mut builder = VarBinViewBuilder::with_capacity_in(
        unique_dtype,
        unique_src_idx.len(),
        BufferAllocatorRef::static_ref().clone(),
    );
    for &src_i in &unique_src_idx {
        builder.append_value(varbinview_bytes_at(&vbv, src_i));
    }
    Ok(Some(CompactedDict {
        remap: Arc::new(remap),
        unique_values: builder.finish_into_varbinview().into_array(),
    }))
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` directly on `values`
/// via Vortex's native [`byte_length`] kernel without decompressing `OnPair` strings.
fn try_eval_native_byte_length(
    values: &VortexArrayRef,
    kernel: NativeKernel,
    output_dt: &DataType,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength => 1,
        NativeKernel::BitLength => 8,
        NativeKernel::TimestampSecondsPart(_) | NativeKernel::PrefixDelimExtract(_) => {
            return Ok(None);
        }
    };
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        let mut vals_u64 = Vec::with_capacity(flat.len());
        for w in flat.offsets.windows(2) {
            let Some(byte_len) = w[1].checked_sub(w[0]) else {
                return Ok(None);
            };
            let Some(scaled) = u64::from(byte_len).checked_mul(mul) else {
                return Ok(None);
            };
            vals_u64.push(scaled);
        }
        return Ok(build_length_output_primitive(
            vals_u64,
            vortex::array::validity::Validity::NonNullable,
            output_dt,
        ));
    }
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        return Ok(None);
    };
    let len = prim.len();
    let validity = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut vals_u64 = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U32 => {
            for &v in prim.as_slice::<u32>() {
                let Some(scaled) = u64::from(v).checked_mul(mul) else {
                    return Ok(None);
                };
                vals_u64.push(scaled);
            }
        }
        PType::I32 => {
            for &v in prim.as_slice::<i32>() {
                let Some(scaled) = u64::try_from(v).ok().and_then(|x| x.checked_mul(mul)) else {
                    return Ok(None);
                };
                vals_u64.push(scaled);
            }
        }
        PType::U64 => {
            for &v in prim.as_slice::<u64>() {
                let Some(scaled) = v.checked_mul(mul) else {
                    return Ok(None);
                };
                vals_u64.push(scaled);
            }
        }
        PType::I64 => {
            for &v in prim.as_slice::<i64>() {
                let Some(scaled) = u64::try_from(v).ok().and_then(|x| x.checked_mul(mul)) else {
                    return Ok(None);
                };
                vals_u64.push(scaled);
            }
        }
        _ => return Ok(None),
    }
    Ok(build_length_output_primitive(vals_u64, validity, output_dt))
}

/// Materializes computed byte/bit length integers into the requested Arrow
/// output integer width (`Int32`/`Int64`/`UInt32`/`UInt64`).
fn build_length_output_primitive(
    vals_u64: Vec<u64>,
    vx_validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<VortexArrayRef> {
    let out_arr = match output_dt {
        DataType::Int32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i32::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::Int64 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i64::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = u32::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt64 => {
            PrimitiveArray::new(vortex::buffer::Buffer::from(vals_u64), vx_validity).into_array()
        }
        _ => return None,
    };
    Some(out_arr)
}

/// Evaluates `spec.expr` directly on the materialized Arrow slice of `seg`.
fn eval_segment_rowwise(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<VortexColumn> {
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(spec.input_proj_cols.len());
    for (&proj_col, field) in spec.input_proj_cols.iter().zip(spec.input_schema.fields()) {
        cols.push(vortex_col_to_arrow_slice(
            &seg.columns[proj_col],
            field.data_type(),
            ctx,
        )?);
    }
    let batch = if cols.is_empty() {
        RecordBatch::new_empty(Arc::new(Schema::empty()))
    } else {
        RecordBatch::try_new(Arc::clone(&spec.input_schema), cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
    };
    let col_val = spec.expr.evaluate(&batch)?;
    let arr = col_val.into_array(seg.len)?;
    let target_dt = spec.output_field.data_type();
    let arr = if arr.data_type() == target_dt {
        arr
    } else {
        arrow::compute::cast(&arr, target_dt)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
    };
    Ok(VortexColumn::ArrowFallback {
        array: arr,
        offset: 0,
        len: seg.len,
    })
}

/// Builds a 1-column Arrow [`SchemaRef`] for `field`.
#[cfg(test)]
#[must_use]
pub(crate) fn single_col_schema(field: &arrow::datatypes::Field) -> SchemaRef {
    Arc::new(Schema::new(vec![field.clone()]))
}

#[cfg(test)]
mod tests {
    use vortex::array::VortexSessionExecute as _;

    use super::*;

    /// Verifies token-metadata [`extract_prefix_delim_row`] matches canonical
    /// regex semantics across multi-token hosts, `www.` stripping/backtracking,
    /// empty hosts, missing slashes, non-HTTP schemes, and newlines before or
    /// after `'/'`, while still skipping tail tokens on early-stopped rows.
    ///
    /// # Panics
    ///
    /// Panics if any extracted value or early-stop counter diverges from expected.
    #[test]
    fn token_meta_extract_prefix_delim_row_parity_and_edge_cases() {
        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let cases: &[(&str, &str, &str)] = &[
            // (input, expected_strip_www, expected_no_strip_www)
            (
                "http://www.example.com/articles/2026/04/long-tail-segment?ref=home",
                "example.com",
                "www.example.com",
            ),
            (
                "https://sub.domain.org/path/to/resource/with/many/tokens?a=1&b=2",
                "sub.domain.org",
                "sub.domain.org",
            ),
            ("http://www./backtrack/tail/tokens", "www.", "www."),
            (
                "http:///empty-host/tail",
                "http:///empty-host/tail",
                "http:///empty-host/tail",
            ),
            (
                "http://no-slash-host.example.com",
                "http://no-slash-host.example.com",
                "http://no-slash-host.example.com",
            ),
            (
                "ftp://www.other-scheme.com/path/tail",
                "ftp://www.other-scheme.com/path/tail",
                "ftp://www.other-scheme.com/path/tail",
            ),
            (
                "http://www.nl-after-slash.com/seg1\nseg2/tail",
                "http://www.nl-after-slash.com/seg1\nseg2/tail",
                "http://www.nl-after-slash.com/seg1\nseg2/tail",
            ),
            (
                "http://host\nwith-nl.com/path/tail/extra",
                "host\nwith-nl.com",
                "host\nwith-nl.com",
            ),
            (
                "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
                "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
                "http://www.nl-in-tail-token.com/seg1/seg2/seg3/seg4\nend",
            ),
            ("http://a.io/x/y/z/w", "a.io", "a.io"),
            ("", "", ""),
        ];

        // Repeat corpus enough times so OnPair builds multi-byte tokens covering
        // both State 0 (scheme) and State 1 (host/tail) token boundaries.
        let mut inputs: Vec<String> = Vec::new();
        for &(inp, _, _) in cases {
            inputs.push(inp.to_owned());
        }
        for i in 0..64 {
            inputs.push(format!(
                "https://www.repeated-{:02}.example.org/articles/{i:04}/section/detail?utm=test",
                i % 8
            ));
        }

        let vbv = VarBinViewArray::from_iter_str(inputs.iter().map(String::as_str)).into_array();
        let onpair =
            vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("onpair compress");
        let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, false);

        for strip_www in [true, false] {
            let (res, stats) = eval_native_prefix_delim_with_stats(
                &onpair,
                PrefixDelimPattern { strip_www },
                &output_field,
                false,
                &mut ctx,
            )
            .expect("eval succeeds")
            .expect("array is OnPair");

            assert!(
                stats.early_stopped_rows > 0 && stats.tail_tokens_skipped > 0,
                "expected early-stopped rows and skipped tail tokens (strip_www={strip_www})"
            );

            let CachedEvalResult::Values { values, .. } = res else {
                panic!("expected Values result");
            };
            let out_vbv = values
                .execute::<VarBinViewArray>(&mut ctx)
                .expect("execute VarBinViewArray");
            for (row, &(_, exp_strip, exp_no_strip)) in cases.iter().enumerate() {
                let expected = if strip_www { exp_strip } else { exp_no_strip };
                assert_eq!(
                    varbinview_bytes_at(&out_vbv, row),
                    expected.as_bytes(),
                    "mismatch at row {row} (strip_www={strip_www})"
                );
            }
        }
    }
}
