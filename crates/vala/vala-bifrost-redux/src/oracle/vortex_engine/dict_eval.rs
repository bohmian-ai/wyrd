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
#[cfg(test)]
use std::sync::Condvar;
use std::sync::{Arc, Mutex};

use arrow::array::{
    Array as _, ArrayRef, BinaryArray, BinaryViewArray, BooleanBuilder, ByteView, LargeBinaryArray,
    LargeStringArray, StringArray, StringViewArray, new_null_array,
};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::logical_expr::{ColumnarValue, Operator};
use datafusion::physical_expr::expressions::{
    BinaryExpr, CastExpr, Column, IsNotNullExpr, IsNullExpr, Literal, NotExpr,
};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::{PrimitiveArray, VarBinView, VarBinViewArray};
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
    /// `length(x)` / `char_length(x)` / `character_length(x)` over UTF-8
    /// strings with an ASCII fast path (`bytes.len()`) and UTF-8 character
    /// count fallback.
    CharLength,
    /// `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col0))`
    /// evaluated directly over primitive Unix epoch seconds.
    TimestampSecondsPart(TimePart),
    /// Anchored URL host `regexp_replace` evaluated natively over compressed
    /// `OnPair`, `FlatDict`, and `VarBinView` dictionaries.
    PrefixDelimExtract(PrefixDelimPattern),
    /// Emptiness predicate `col <> ''` (or `octet_length(col) > 0`), sharing
    /// native byte-length evaluation with [`Self::ByteLength`] without
    /// decompressing `OnPair` string payloads.
    IsNonEmpty,
    /// Emptiness predicate `col = ''` (or `octet_length(col) = 0`), sharing
    /// native byte-length evaluation with [`Self::ByteLength`] without
    /// decompressing `OnPair` string payloads.
    IsEmpty,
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

/// Peels outer guaranteed-lossless widening numeric casts around a string
/// length expression (e.g. `Int32 -> Int64 | UInt64 | Float64` inserted by
/// DataFusion for `SUM`/`AVG`), never peeling narrowing integer casts.
fn peel_lossless_length_output_casts(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> Arc<dyn PhysicalExpr> {
    let mut cur = Arc::clone(expr);
    while let Some(cast) = (cur.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let Ok(inner_dt) = inner.data_type(input_schema) else {
            break;
        };
        let lossless = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Int32,
                DataType::Int32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::Int64,
                DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (
                DataType::UInt32,
                DataType::UInt32 | DataType::Int64 | DataType::UInt64 | DataType::Float64,
            ) | (DataType::UInt64, DataType::UInt64 | DataType::Float64)
        );
        if !lossless {
            break;
        }
        cur = Arc::clone(inner);
    }
    cur
}

/// Peels optional guaranteed-lossless string/binary representation casts on a
/// single-column input (never peeling narrowing casts such as
/// `LargeUtf8 -> Utf8`, `Utf8View -> Utf8`, `LargeBinary -> Binary`, or
/// `BinaryView -> Binary`, which can overflow 32-bit offsets).
fn peel_lossless_str_or_bin_casts(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> Arc<dyn PhysicalExpr> {
    let mut cur = Arc::clone(expr);
    while let Some(cast) = (cur.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        let inner = cast.expr();
        let Ok(inner_dt) = inner.data_type(input_schema) else {
            break;
        };
        let lossless = matches!(
            (&inner_dt, cast.cast_type()),
            (
                DataType::Utf8,
                DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8,
            ) | (DataType::Utf8View, DataType::Utf8View | DataType::LargeUtf8)
                | (DataType::LargeUtf8, DataType::LargeUtf8)
                | (
                    DataType::Binary,
                    DataType::Binary | DataType::BinaryView | DataType::LargeBinary,
                )
                | (
                    DataType::BinaryView,
                    DataType::BinaryView | DataType::LargeBinary,
                )
                | (DataType::LargeBinary, DataType::LargeBinary)
        );
        if !lossless {
            break;
        }
        cur = Arc::clone(inner);
    }
    cur
}

/// Detects native kernels for a single-column `expr`:
/// - `octet_length(col0)` / `byte_length(col0)` / `bit_length(col0)`
/// - `length(col0)` / `char_length(col0)` / `character_length(col0)` on UTF-8
/// - `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col0))`
///   (or `CAST(col0 AS Timestamp(Second, None))` / direct `Timestamp(Second, None)`).
/// - `regexp_replace(col0, '^https?://(?:www\.)?([^/]+)/.*$', '\1')` (and without `www.`).
pub(crate) fn detect_native_kernel(
    expr: &Arc<dyn PhysicalExpr>,
    input_schema: &SchemaRef,
) -> Option<NativeKernel> {
    let input_dt = input_schema.field(0).data_type();
    if is_str_or_bin_type(input_dt)
        && let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()
        && let Some(k) = detect_emptiness_kernel(bin, input_schema, input_dt)
    {
        return Some(k);
    }
    let peeled_len = peel_lossless_length_output_casts(expr, input_schema);
    let had_outer_cast = !Arc::ptr_eq(&peeled_len, expr);
    if let Some(sfn) = (peeled_len.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()
        && sfn.args().len() == 1
    {
        let arg = peel_lossless_str_or_bin_casts(&sfn.args()[0], input_schema);
        if let Some(col) = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()
            && col.index() == 0
        {
            // Verify concrete built-in DataFusion scalar UDF identity (never
            // matching by function name alone) so custom UDFs are declined.
            let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
            if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
                && is_str_or_bin_type(input_dt)
            {
                return Some(NativeKernel::ByteLength);
            }
            if udf_any.is::<datafusion::functions::string::bit_length::BitLengthFunc>()
                && is_str_or_bin_type(input_dt)
                && (!had_outer_cast || sfn.data_type(input_schema).ok() != Some(DataType::Int32))
            {
                return Some(NativeKernel::BitLength);
            }
            if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
                && matches!(
                    input_dt,
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                )
            {
                return Some(NativeKernel::CharLength);
            }
        }
    }
    let sfn = (expr.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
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

/// Detects emptiness predicates over `Column(0)` that are semantically
/// equivalent to `octet_length(col0) > 0` / `octet_length(col0) == 0`
/// (preserving SQL `NULL` -> `NULL` propagation):
/// - `col0 <> ''`, `'' <> col0`, `octet_length(col0) > 0`, `octet_length(col0) <> 0`
/// - `col0 = ''`, `'' = col0`, `octet_length(col0) = 0`
fn detect_emptiness_kernel(
    bin: &BinaryExpr,
    input_schema: &SchemaRef,
    input_dt: &DataType,
) -> Option<NativeKernel> {
    let is_col0 = |e: &Arc<dyn PhysicalExpr>| {
        let peeled = peel_lossless_str_or_bin_casts(e, input_schema);
        (peeled.as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .is_some_and(|c| c.index() == 0)
    };
    let is_empty_str_or_bin_lit = |e: &Arc<dyn PhysicalExpr>| {
        (e.as_ref() as &dyn Any)
            .downcast_ref::<Literal>()
            .is_some_and(|lit| match lit.value() {
                ScalarValue::Utf8(Some(s))
                | ScalarValue::LargeUtf8(Some(s))
                | ScalarValue::Utf8View(Some(s)) => s.is_empty(),
                ScalarValue::Binary(Some(b))
                | ScalarValue::LargeBinary(Some(b))
                | ScalarValue::BinaryView(Some(b)) => b.is_empty(),
                _ => false,
            })
    };
    let is_byte_len_col0 = |e: &Arc<dyn PhysicalExpr>| {
        let peeled = peel_lossless_length_output_casts(e, input_schema);
        let Some(sfn) = (peeled.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>() else {
            return false;
        };
        if sfn.args().len() != 1 || !is_col0(&sfn.args()[0]) {
            return false;
        }
        let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
        (udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
            && is_str_or_bin_type(input_dt))
            || (udf_any
                .is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
                && matches!(
                    input_dt,
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                ))
    };
    let is_zero_int_lit = |e: &Arc<dyn PhysicalExpr>| {
        (e.as_ref() as &dyn Any)
            .downcast_ref::<Literal>()
            .is_some_and(|lit| {
                matches!(
                    lit.value(),
                    ScalarValue::Int8(Some(0))
                        | ScalarValue::Int16(Some(0))
                        | ScalarValue::Int32(Some(0))
                        | ScalarValue::Int64(Some(0))
                        | ScalarValue::UInt8(Some(0))
                        | ScalarValue::UInt16(Some(0))
                        | ScalarValue::UInt32(Some(0))
                        | ScalarValue::UInt64(Some(0))
                )
            })
    };

    let l = bin.left();
    let r = bin.right();
    match bin.op() {
        Operator::NotEq
            if (is_col0(l) && is_empty_str_or_bin_lit(r))
                || (is_empty_str_or_bin_lit(l) && is_col0(r))
                || (is_byte_len_col0(l) && is_zero_int_lit(r))
                || (is_zero_int_lit(l) && is_byte_len_col0(r)) =>
        {
            Some(NativeKernel::IsNonEmpty)
        }
        Operator::Eq
            if (is_col0(l) && is_empty_str_or_bin_lit(r))
                || (is_empty_str_or_bin_lit(l) && is_col0(r))
                || (is_byte_len_col0(l) && is_zero_int_lit(r))
                || (is_zero_int_lit(l) && is_byte_len_col0(r)) =>
        {
            Some(NativeKernel::IsEmpty)
        }
        Operator::Gt if is_byte_len_col0(l) && is_zero_int_lit(r) => Some(NativeKernel::IsNonEmpty),
        Operator::Lt if is_zero_int_lit(l) && is_byte_len_col0(r) => Some(NativeKernel::IsNonEmpty),
        _ => None,
    }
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

/// Shared per-dictionary native byte lengths cached on [`SharedDictEvalRegistry`]
/// so `octet_length(col)`, `bit_length(col)`, `col <> ''`, and `col = ''` over
/// the same dictionary compute native byte lengths once without decompressing
/// `OnPair` string payloads.
pub(crate) struct CachedDictByteLengths {
    /// Per-entry byte lengths (`u32`).
    lengths: Arc<[u32]>,
    /// Optional per-entry validity mask (`None` when all dictionary entries are non-null).
    validity: Option<Mask>,
    /// Retained memory reservation covering `lengths` and `validity`.
    _reservation: MemoryReservation,
}

impl CachedDictByteLengths {
    /// Returns the shared per-entry length slice (for unit tests).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn lengths(&self) -> &Arc<[u32]> {
        &self.lengths
    }
}

/// Interior mutable state of [`SharedDictEvalRegistry`].
struct DictEvalRegistryState {
    /// Completed `(key, result, reservation)` entries keyed by `(VortexArrayRef::ptr_eq, expr_idx)`.
    /// Each entry retains its own [`MemoryReservation`] moved directly from
    /// evaluation so retained bytes are never briefly freed and re-acquired.
    entries: Vec<(DictEvalKey, Arc<CachedEvalResult>, MemoryReservation)>,
    /// Keys currently owned by one in-flight evaluating worker, paired with
    /// their per-key single-flight completion gate.
    in_flight: Vec<(DictEvalKey, Arc<crate::storage::SingleFlightGate>)>,
    /// Cached unpacked [`CompressedOnPairDict`]s keyed by `source_values` pointer identity,
    /// shared across `PrefixDelimExtract` and lazy `MIN`/`MAX` so each `OnPair`
    /// dictionary's BitPacked codes are unpacked at most once per query (and reused
    /// across queries via [`DecodedOnPairCache`]).
    onpair_views: Vec<(VortexArrayRef, Arc<CompressedOnPairDict>)>,
    /// Source `OnPair` arrays currently being unpacked by one worker, paired
    /// with their per-key single-flight completion gate.
    in_flight_onpair: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
    /// Shared native per-entry byte lengths keyed by `source_values` pointer
    /// identity, reused across `ByteLength`, `BitLength`, `IsNonEmpty`, and `IsEmpty`.
    byte_lengths: Vec<(VortexArrayRef, Arc<CachedDictByteLengths>)>,
    /// Shared native per-entry UTF-8 character lengths keyed by `source_values`
    /// pointer identity, reused across `CharLength` expressions over the same
    /// dictionary without per-row string materialization.
    char_lengths: Vec<(VortexArrayRef, Arc<CachedDictByteLengths>)>,
    /// Unique retained `source_values` handles whose `nbytes()` have been charged
    /// to [`Self::reservation`] so staged-reader dictionaries are never retained
    /// uncharged across Phase 1.
    retained_sources: Vec<VortexArrayRef>,
    /// Shared memory reservation accounting for all cached dictionary evaluation
    /// results and unique retained source dictionaries.
    reservation: MemoryReservation,
    /// Number of threads currently parked waiting on a single-flight gate
    /// (test-only deterministic synchronization hook).
    #[cfg(test)]
    waiters: usize,
}

/// Test-only RAII guard decrementing [`DictEvalRegistryState::waiters`] when a
/// parked waiter resumes, cancels, or unwinds.
#[cfg(test)]
struct WaiterCountGuard<'a> {
    /// Owning registry mutex.
    inner: &'a Mutex<DictEvalRegistryState>,
}

#[cfg(test)]
impl Drop for WaiterCountGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.waiters = guard.waiters.saturating_sub(1);
    }
}

/// RAII guard removing a key from [`DictEvalRegistryState::in_flight`] and
/// completing its [`crate::storage::SingleFlightGate`] on scope exit (success,
/// error, cancellation, or panic).
struct InFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Key currently held in `in_flight`.
    source_values: VortexArrayRef,
    /// Expression index of the in-flight key.
    expr_idx: usize,
    /// Shared completion gate waited on by peers.
    gate: Arc<crate::storage::SingleFlightGate>,
    /// Set to `true` once the normal completion path already removed the slot
    /// under `registry.inner`.
    removed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.removed {
            let mut guard = self
                .registry
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight.retain(|(k, g)| {
                !(k.matches(&self.source_values, self.expr_idx) && Arc::ptr_eq(g, &self.gate))
            });
        }
        self.gate.complete();
    }
}

/// RAII guard removing a `source_values` entry from
/// [`DictEvalRegistryState::in_flight_onpair`] and completing its
/// [`crate::storage::SingleFlightGate`] on scope exit (success, error,
/// cancellation, or panic).
struct OnPairFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Source array currently held in `in_flight_onpair`.
    source_values: VortexArrayRef,
    /// Shared completion gate waited on by peers.
    gate: Arc<crate::storage::SingleFlightGate>,
    /// Set to `true` once the normal completion path already removed the slot
    /// under `registry.inner`.
    removed: bool,
}

impl Drop for OnPairFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.removed {
            let mut guard = self
                .registry
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight_onpair.retain(|(src, g)| {
                !(VortexArrayRef::ptr_eq(src, &self.source_values) && Arc::ptr_eq(g, &self.gate))
            });
        }
        self.gate.complete();
    }
}

/// Query-scoped single-flight registry of dictionary-lifted [`ComputedColSpec`]
/// evaluation results, keyed by `(VortexArrayRef::ptr_eq, expr_idx)`.
///
/// At most one concurrent worker evaluates `(source_values, expr_idx)` at a
/// time while peers wait on a per-key [`crate::storage::SingleFlightGate`]
/// without holding the registry mutex. On fallback (`Ok(None)`) or error,
/// waiting peers re-enter the lock loop so at most one peer can become the
/// next evaluator — never splitting flights or duplicating entries/reservations.
pub(crate) struct SharedDictEvalRegistry {
    /// Query execution memory pool used to pre-charge newly allocated Arrow
    /// dictionary input descriptors (such as `Utf8View` `BinaryView` buffers).
    pool: Arc<dyn MemoryPool>,
    /// Optional node-wide LRU cache of immutable unpacked [`CompressedOnPairDict`]s.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query-attempt cancellation token checked on single-flight waits.
    cancellation: Option<CancellationToken>,
    /// Optional counter incremented whenever string/binary evaluation falls back
    /// to Arrow string materialization or row-wise segment evaluation.
    full_string_fallback_rows: Option<Count>,
    /// Mutex-protected entry table, in-flight gates, retained sources, and reservation.
    inner: Mutex<DictEvalRegistryState>,
    /// Test-only condition variable signaled whenever a peer parks on a gate.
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
            cancellation: None,
            full_string_fallback_rows: None,
            inner: Mutex::new(DictEvalRegistryState {
                entries: Vec::new(),
                in_flight: Vec::new(),
                onpair_views: Vec::new(),
                in_flight_onpair: Vec::new(),
                byte_lengths: Vec::new(),
                char_lengths: Vec::new(),
                retained_sources: Vec::new(),
                reservation,
                #[cfg(test)]
                waiters: 0,
            }),
            #[cfg(test)]
            waiter_arrived: Condvar::new(),
        }
    }

    /// Attaches the executing query attempt's [`CancellationToken`] so
    /// single-flight waiters abort promptly on cancellation without starting
    /// duplicate work.
    #[must_use]
    pub(crate) fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Attaches a per-operator `full_string_fallback_rows` counter incremented
    /// whenever string/binary evaluation falls back to Arrow materialization.
    #[must_use]
    pub(crate) fn with_full_string_fallback_rows(mut self, counter: Count) -> Self {
        self.full_string_fallback_rows = Some(counter);
        self
    }

    /// Records `rows` string/binary fallback rows when a diagnostic counter is
    /// attached.
    #[inline]
    pub(crate) fn record_full_string_fallback_rows(&self, rows: usize) {
        if let Some(counter) = &self.full_string_fallback_rows {
            counter.add(rows);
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

    /// Creates an empty [`MemoryReservation`] against this query's execution
    /// pool for pre-reserving scratch and output allocations during
    /// dictionary-lifted expression evaluation.
    #[must_use]
    pub(crate) fn new_eval_scratch_reservation(&self) -> MemoryReservation {
        MemoryConsumer::new("VortexAggregateExec[dict_eval_scratch]").register(&self.pool)
    }

    /// Returns the bytes currently reserved by this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.inner.lock().map_or(0, |g| {
            let entry_bytes: usize = g.entries.iter().map(|(_, _, r)| r.size()).sum();
            g.reservation.size().saturating_add(entry_bytes)
        })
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
            .find(|(k, _, _)| k.matches(source_values, expr_idx))
            .map(|(_, res, _)| Arc::clone(res)))
    }

    /// Single-flight lookup-or-evaluate for `(source_values, expr_idx)`.
    ///
    /// At most one concurrent worker executes `build` for a given key while
    /// peers wait on its [`crate::storage::SingleFlightGate`] (never holding
    /// the registry mutex during evaluation). Returning `Ok(None)` from `build`
    /// signals a fallible expression fallback without caching a result; waiting
    /// peers then re-check the registry under lock so flights never split.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on
    /// cancellation or lock poisoning.
    #[cfg(test)]
    pub(crate) fn get_or_eval(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        build: impl FnOnce(&mut MemoryReservation) -> DataFusionResult<Option<CachedEvalResult>>,
    ) -> DataFusionResult<Option<Arc<CachedEvalResult>>> {
        self.get_or_eval_with_cancel(source_values, expr_idx, self.cancellation.as_ref(), build)
    }

    /// Cancellation-aware implementation of [`Self::get_or_eval`].
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on
    /// cancellation or lock poisoning.
    fn get_or_eval_with_cancel(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce(&mut MemoryReservation) -> DataFusionResult<Option<CachedEvalResult>>,
    ) -> DataFusionResult<Option<Arc<CachedEvalResult>>> {
        let gate = loop {
            let wait_gate = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
                })?;
                if let Some((_, existing, _)) = guard
                    .entries
                    .iter()
                    .find(|(k, _, _)| k.matches(source_values, expr_idx))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                if let Some(existing_gate) = guard
                    .in_flight
                    .iter()
                    .find(|(k, _)| k.matches(source_values, expr_idx))
                    .map(|(_, g)| Arc::clone(g))
                {
                    #[cfg(test)]
                    {
                        guard.waiters += 1;
                        self.waiter_arrived.notify_all();
                    }
                    Some(existing_gate)
                } else {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    let new_gate = Arc::new(crate::storage::SingleFlightGate::new());
                    guard.in_flight.push((
                        DictEvalKey {
                            source_values: source_values.clone(),
                            expr_idx,
                        },
                        Arc::clone(&new_gate),
                    ));
                    break new_gate;
                }
            };
            if let Some(peer_gate) = wait_gate {
                #[cfg(test)]
                let _waiter_guard = WaiterCountGuard { inner: &self.inner };
                peer_gate.wait(cancel).map_err(|_| {
                    DataFusionError::Execution("dictionary evaluation cancelled".to_owned())
                })?;
            }
        };

        let mut flight_guard = InFlightGuard {
            registry: self,
            source_values: source_values.clone(),
            expr_idx,
            gate: Arc::clone(&gate),
            removed: false,
        };

        let mut eval_reservation = self.new_eval_scratch_reservation();
        let built = build(&mut eval_reservation);

        // Publish the entry and remove `in_flight` under `self.inner` BEFORE
        // `flight_guard` drops and wakes waiting peers via `gate.complete()`.
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard
            .in_flight
            .retain(|(k, g)| !(k.matches(source_values, expr_idx) && Arc::ptr_eq(g, &gate)));
        flight_guard.removed = true;

        match built? {
            Some(result) => {
                if let Some((_, existing, _)) = guard
                    .entries
                    .iter()
                    .find(|(k, _, _)| k.matches(source_values, expr_idx))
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
                let pre_reserved = eval_reservation.size();
                if grow_bytes > pre_reserved {
                    eval_reservation.try_grow(grow_bytes - pre_reserved)?;
                } else if grow_bytes < pre_reserved {
                    eval_reservation.shrink(pre_reserved - grow_bytes);
                }
                if source_newly_retained {
                    guard.retained_sources.push(source_values.clone());
                }
                let arc = Arc::new(result);
                // Move the already-reserved `eval_reservation` directly into the
                // cache entry so retained capacity is never freed and re-acquired.
                guard.entries.push((
                    DictEvalKey {
                        source_values: source_values.clone(),
                        expr_idx,
                    },
                    Arc::clone(&arc),
                    eval_reservation,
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
    /// exceeds the pool limit, cancellation fires while waiting, or the
    /// registry mutex is poisoned.
    pub(crate) fn get_or_build_onpair_view(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CompressedOnPairDict>>> {
        if source_values.as_opt::<OnPair>().is_none() {
            return Ok(None);
        }
        let cancel = self.cancellation.as_ref();
        let gate = loop {
            let wait_gate = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
                })?;
                if let Some((_, existing)) = guard
                    .onpair_views
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    return Ok(Some(Arc::clone(existing)));
                }
                if let Some((_, existing_gate)) = guard
                    .in_flight_onpair
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    Some(Arc::clone(existing_gate))
                } else {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    let new_gate = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight_onpair
                        .push((source_values.clone(), Arc::clone(&new_gate)));
                    break new_gate;
                }
            };
            if let Some(peer_gate) = wait_gate {
                peer_gate.wait(cancel).map_err(|_| {
                    DataFusionError::Execution("dictionary evaluation cancelled".to_owned())
                })?;
            }
        };

        let mut flight_guard = OnPairFlightGuard {
            registry: self,
            source_values: source_values.clone(),
            gate: Arc::clone(&gate),
            removed: false,
        };

        let built = if let Some(cache) = &self.onpair_cache {
            cache.get_or_try_build(source_values, ctx)
        } else {
            CompressedOnPairDict::try_new(source_values, ctx).map(|o| o.map(Arc::new))
        };

        // Publish the view and remove `in_flight_onpair` under `self.inner`
        // BEFORE `flight_guard` drops and wakes waiting peers via `gate.complete()`.
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard.in_flight_onpair.retain(|(src, g)| {
            !(VortexArrayRef::ptr_eq(src, source_values) && Arc::ptr_eq(g, &gate))
        });
        flight_guard.removed = true;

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

    /// Computes or retrieves shared per-entry native byte lengths for
    /// `source_values`, avoiding `OnPair` string decompression and charging
    /// the cached length buffer against `self.pool`.
    ///
    /// Reused across `octet_length(col)`, `bit_length(col)`, `col <> ''`, and
    /// `col = ''` over the same dictionary.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the byte
    /// length buffer exceeds `self.pool`, or [`DataFusionError::Execution`] if
    /// the registry mutex is poisoned or Vortex execution fails.
    pub(crate) fn get_or_compute_byte_lengths(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CachedDictByteLengths>>> {
        {
            let guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            if let Some((_, existing)) = guard
                .byte_lengths
                .iter()
                .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
            {
                return Ok(Some(Arc::clone(existing)));
            }
        }
        let Some(computed) = compute_native_dict_byte_lengths(source_values, &self.pool, ctx)?
        else {
            return Ok(None);
        };
        let arc = Arc::new(computed);
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        if let Some((_, existing)) = guard
            .byte_lengths
            .iter()
            .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
        {
            return Ok(Some(Arc::clone(existing)));
        }
        let source_newly_retained = !guard
            .retained_sources
            .iter()
            .any(|src| VortexArrayRef::ptr_eq(src, source_values));
        if source_newly_retained {
            let source_bytes = usize::try_from(source_values.nbytes()).unwrap_or(0);
            guard.reservation.try_grow(source_bytes)?;
            guard.retained_sources.push(source_values.clone());
        }
        guard
            .byte_lengths
            .push((source_values.clone(), Arc::clone(&arc)));
        Ok(Some(arc))
    }

    /// Returns cached native per-entry UTF-8 character lengths (`u32`) for
    /// `source_values`, computing them once per dictionary via `FlatDict`
    /// (with ASCII fast path), compressed `OnPair` token lengths, or
    /// `VarBinView` without per-row string materialization.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the length
    /// buffer exceeds `self.pool`, or [`DataFusionError::Execution`] if the
    /// registry mutex is poisoned or Vortex execution fails.
    pub(crate) fn get_or_compute_char_lengths(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CachedDictByteLengths>>> {
        {
            let guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            if let Some((_, existing)) = guard
                .char_lengths
                .iter()
                .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
            {
                return Ok(Some(Arc::clone(existing)));
            }
        }
        let Some(computed) =
            compute_native_dict_char_lengths(source_values, self, &self.pool, ctx)?
        else {
            return Ok(None);
        };
        let arc = Arc::new(computed);
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        if let Some((_, existing)) = guard
            .char_lengths
            .iter()
            .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
        {
            return Ok(Some(Arc::clone(existing)));
        }
        let source_newly_retained = !guard
            .retained_sources
            .iter()
            .any(|src| VortexArrayRef::ptr_eq(src, source_values));
        if source_newly_retained {
            let source_bytes = usize::try_from(source_values.nbytes()).unwrap_or(0);
            guard.reservation.try_grow(source_bytes)?;
            guard.retained_sources.push(source_values.clone());
        }
        guard
            .char_lengths
            .push((source_values.clone(), Arc::clone(&arc)));
        Ok(Some(arc))
    }

    /// Returns the number of cached shared native byte-length tables (for unit tests).
    #[cfg(test)]
    pub(crate) fn byte_length_cache_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.byte_lengths.len())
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
    /// Live query-pool reservations backing transient non-dictionary computed
    /// columns (`VortexColumn::Primitive`) materialized for live segments.
    /// Released via [`Self::release_segment_reservations`] once the owning
    /// [`DecodedSegment`] has been dropped, and on [`Self::clear`] / drop.
    segment_reservations: Vec<MemoryReservation>,
}

impl DictEvalCache {
    /// Estimates heap bytes owned directly by this worker's scratch cache
    /// (excluding shared results already accounted in [`SharedDictEvalRegistry`]).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.decoded_inputs.iter().map(|i| i.allocated_bytes).sum()
    }

    /// Releases transient computed-column reservations after the owning
    /// [`DecodedSegment`]s have been dropped.
    pub(crate) fn release_segment_reservations(&mut self) {
        self.segment_reservations.clear();
    }

    /// Drops all cached dictionary evaluation results and transient segment reservations.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.seen_rows.clear();
        self.decoded_inputs.clear();
        self.segment_reservations.clear();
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
        && let Some(kernel @ (NativeKernel::IsNonEmpty | NativeKernel::IsEmpty)) =
            spec.native_kernel
    {
        match &seg.columns[spec.input_proj_cols[0]] {
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                compacted: None,
                offset,
                len,
            } => {
                if let Some((col, reservation)) = try_eval_native_emptiness_dict(
                    (codes, codes_validity, values, *offset, *len),
                    kernel,
                    eval_ctx.shared_eval,
                    eval_ctx.ctx,
                )? {
                    eval_ctx.cache.segment_reservations.push(reservation);
                    return Ok(col);
                }
            }
            other => {
                if let Some((col, reservation)) = try_eval_native_emptiness_on_col(
                    other,
                    kernel,
                    &eval_ctx.shared_eval.pool,
                    eval_ctx.ctx,
                )? {
                    eval_ctx.cache.segment_reservations.push(reservation);
                    return Ok(col);
                }
            }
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
            let cancel = eval_ctx.shared_eval.cancellation.as_ref().or_else(|| {
                eval_ctx
                    .shared_dicts
                    .and_then(SharedBorrowedDictRegistry::cancellation)
            });
            if allow_full_dict
                && let Some(eval_res) = eval_ctx.shared_eval.get_or_eval_with_cancel(
                    values,
                    expr_idx,
                    cancel,
                    |eval_reservation| {
                        let env = DictEvalEnv {
                            shared_eval: eval_ctx.shared_eval,
                            shared_dicts: eval_ctx.shared_dicts,
                            session: eval_ctx.session,
                        };
                        try_eval_on_dict_values(
                            values,
                            spec,
                            eval_ctx.cache,
                            &env,
                            eval_reservation,
                            eval_ctx.ctx,
                        )
                    },
                )?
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
    if spec.input_proj_cols.len() == 1
        && let Some(
            kernel
            @ (NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength),
        ) = spec.native_kernel
        && !matches!(
            &seg.columns[spec.input_proj_cols[0]],
            VortexColumn::Dict { .. }
        )
        && let Some((col, reservation)) = try_eval_native_length_on_col(
            &seg.columns[spec.input_proj_cols[0]],
            kernel,
            spec.output_field.data_type(),
            &eval_ctx.shared_eval.pool,
            eval_ctx.ctx,
        )?
    {
        eval_ctx.cache.segment_reservations.push(reservation);
        return Ok(col);
    }
    if spec
        .input_schema
        .fields()
        .iter()
        .any(|f| is_str_or_bin_type(f.data_type()))
    {
        eval_ctx
            .shared_eval
            .record_full_string_fallback_rows(seg.len);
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

/// Immutable shared registries and session borrowed during dictionary evaluation.
struct DictEvalEnv<'a> {
    /// Query-scoped single-flight dictionary evaluation registry.
    shared_eval: &'a SharedDictEvalRegistry,
    /// Optional shared borrowed string dictionary registry.
    shared_dicts: Option<&'a SharedBorrowedDictRegistry>,
    /// Vortex session for Arrow-to-Vortex array conversion.
    session: &'a VortexSession,
}

/// Attempts to evaluate `spec` once over the dictionary's `values` array,
/// automatically compacting low-cardinality GROUP BY key outputs
/// (`unique_len * 2 <= dict_len` for `dict_len >= 256`).
///
/// Pre-reserves scratch and output capacity on `eval_reservation` before
/// allocating so tight query memory pools fail cleanly with
/// [`DataFusionError::ResourcesExhausted`].
///
/// Returns `Ok(None)` if full-dict evaluation returns an error (e.g. a fallible
/// `CAST` on an unreferenced filtered-out dictionary entry), signaling the caller
/// to fall back cleanly to segment row-wise evaluation.
fn try_eval_on_dict_values(
    values: &VortexArrayRef,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    env: &DictEvalEnv<'_>,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    // 1. Native Vortex ByteLength / BitLength / CharLength kernel fast path.
    if let Some(kernel @ (NativeKernel::ByteLength | NativeKernel::BitLength)) = spec.native_kernel
    {
        if let Some(cached_lens) = env.shared_eval.get_or_compute_byte_lengths(values, ctx)?
            && let Some(res) = build_scaled_length_from_cached(
                &cached_lens,
                kernel,
                spec.output_field.data_type(),
                eval_reservation,
            )?
        {
            return Ok(Some(CachedEvalResult::Values {
                values: res,
                compacted: None,
            }));
        }
        if let Some(res) = try_eval_native_byte_length(
            values,
            kernel,
            spec.output_field.data_type(),
            eval_reservation,
            ctx,
        )? {
            return Ok(Some(CachedEvalResult::Values {
                values: res,
                compacted: None,
            }));
        }
    }
    if let Some(NativeKernel::CharLength) = spec.native_kernel {
        if let Some(cached_lens) = env.shared_eval.get_or_compute_char_lengths(values, ctx)?
            && let Some(res) = build_scaled_length_from_cached(
                &cached_lens,
                NativeKernel::CharLength,
                spec.output_field.data_type(),
                eval_reservation,
            )?
        {
            return Ok(Some(CachedEvalResult::Values {
                values: res,
                compacted: None,
            }));
        }
        if let Some(res) = try_eval_native_char_length(
            values,
            spec.output_field.data_type(),
            env.shared_eval,
            eval_reservation,
            ctx,
        )? {
            return Ok(Some(CachedEvalResult::Values {
                values: res,
                compacted: None,
            }));
        }
    }

    // 2. Native URL host extraction with fused compaction:
    //    - `OnPair`: prefix-only token decoding (stops at closing `'/'`).
    //    - `FlatDict`: zero-copy contiguous byte scan with whole-dict newline
    //      check and sorted-run prefix memoization.
    //    - Other UTF-8 dictionary arrays (`VarBinView`, `VarBin`): prefix-memoized
    //      byte scan bypassing the generic regex engine.
    if let Some(NativeKernel::PrefixDelimExtract(pattern)) = spec.native_kernel {
        if let Some(view) = env.shared_eval.get_or_build_onpair_view(values, ctx)? {
            let (result, _, _) = eval_native_prefix_delim_inner(
                &view,
                pattern,
                spec.output_field.as_ref(),
                spec.is_group_key,
                eval_reservation,
            )?;
            return Ok(Some(result));
        }
        if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
            let result = eval_native_prefix_delim_flat(
                retained.flat(),
                pattern,
                spec.output_field.as_ref(),
                spec.is_group_key,
                eval_reservation,
            )?;
            return Ok(Some(result));
        }
        if matches!(values.dtype(), DType::Utf8(_)) {
            let vbv = values
                .clone()
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let result = eval_native_prefix_delim_varbinview(
                &vbv,
                pattern,
                spec.output_field.as_ref(),
                spec.is_group_key,
                eval_reservation,
                ctx,
            )?;
            return Ok(Some(result));
        }
    }

    // 3. Generic DataFusion PhysicalExpr evaluation over 1-column Arrow batch of `values`,
    // reusing the cached decoded Arrow input array across multiple expressions on the same dict.
    let expected_field = spec.input_schema.field(0);
    if is_str_or_bin_type(expected_field.data_type()) {
        env.shared_eval
            .record_full_string_fallback_rows(values.len());
    }
    let arrow_vals = cache.get_or_decode_arrow_input(
        values,
        expected_field,
        env.shared_eval,
        env.shared_dicts,
        ctx,
    )?;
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
            let vx_arr = env
                .session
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
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[prefix_delim_test]").register(&pool);
    let (res, early_stopped_rows, tail_tokens_skipped) = eval_native_prefix_delim_inner(
        &view,
        pattern,
        output_field,
        compact_group_key,
        &mut reservation,
    )?;
    Ok(Some((
        res,
        PrefixDelimStats {
            early_stopped_rows,
            tail_tokens_skipped,
        },
    )))
}

/// Appends `bytes` into `scratch`, pre-reserving any capacity growth on
/// `reservation` before reallocating `scratch`.
#[inline]
fn extend_scratch_reserved(
    scratch: &mut Vec<u8>,
    bytes: &[u8],
    reservation: &mut MemoryReservation,
) -> DataFusionResult<()> {
    let needed = scratch.len().saturating_add(bytes.len());
    if needed > scratch.capacity() {
        let old_cap = scratch.capacity();
        let target = needed.max(old_cap.saturating_mul(2));
        reservation.try_grow(target.saturating_sub(old_cap))?;
        scratch.reserve(target.saturating_sub(scratch.len()));
    }
    scratch.extend_from_slice(bytes);
    Ok(())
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
///
/// Pre-reserves any growth of `scratch` on `reservation` before reallocating.
#[inline]
fn extract_prefix_delim_row<'a>(
    view: &CompressedOnPairDict,
    row: usize,
    pattern: PrefixDelimPattern,
    token_meta: &[TokenDelimMeta],
    nl_matcher: &NewlineTokenMatcher,
    scratch: &'a mut Vec<u8>,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<(&'a [u8], usize)> {
    scratch.clear();
    let codes = view.row_codes(row);
    let mut idx = 0usize;
    let mut last_tok_start = 0usize;

    // State 0 (Scheme): decode tokens until >= 8 bytes (or end of row).
    while idx < codes.len() && scratch.len() < 8 {
        last_tok_start = scratch.len();
        extend_scratch_reserved(scratch, view.dict_token(codes[idx]), reservation)?;
        idx += 1;
    }
    let host_start = if scratch.starts_with(b"http://") {
        7
    } else if scratch.starts_with(b"https://") {
        8
    } else {
        for &c in &codes[idx..] {
            extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
        }
        return Ok((scratch.as_slice(), 0));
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
                        extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
                    }
                    return Ok((scratch.as_slice(), 0));
                }
                let tail_has_newline = (last_meta.has_newline()
                    && scratch[slash_pos + 1..].contains(&b'\n'))
                    || nl_matcher.any_contains_newline(remaining_codes);
                if tail_has_newline {
                    for &c in remaining_codes {
                        extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
                    }
                    return Ok((scratch.as_slice(), 0));
                }
                let cap_start = if pattern.strip_www
                    && slash_pos - host_start > 4
                    && scratch[host_start..host_start + 4] == *b"www."
                {
                    host_start + 4
                } else {
                    host_start
                };
                return Ok((&scratch[cap_start..slash_pos], remaining_codes.len()));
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
            extend_scratch_reserved(scratch, tok, reservation)?;
            idx += 1;
            continue;
        }
        let rel = meta
            .first_slash_offset(tok)
            .expect("has_slash guarantees a slash offset");
        let slash_pos = scratch.len() + rel;
        let remaining_codes = &codes[idx + 1..];
        if slash_pos == host_start {
            extend_scratch_reserved(scratch, tok, reservation)?;
            for &c in remaining_codes {
                extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
            }
            return Ok((scratch.as_slice(), 0));
        }
        let tail_has_newline = (meta.has_newline() && tok[rel + 1..].contains(&b'\n'))
            || nl_matcher.any_contains_newline(remaining_codes);
        if tail_has_newline {
            extend_scratch_reserved(scratch, tok, reservation)?;
            for &c in remaining_codes {
                extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
            }
            return Ok((scratch.as_slice(), 0));
        }
        extend_scratch_reserved(scratch, &tok[..rel], reservation)?;
        let cap_start = if pattern.strip_www
            && slash_pos - host_start > 4
            && scratch[host_start..host_start + 4] == *b"www."
        {
            host_start + 4
        } else {
            host_start
        };
        return Ok((&scratch[cap_start..slash_pos], remaining_codes.len()));
    }

    Ok((scratch.as_slice(), 0))
}

/// Computes exact per-row out-of-line (`> 12` bytes) payload bytes that
/// compaction-abort reconstruction will copy into `VarBinViewBuilder` when
/// replaying `remap` plus `out_slice`.
#[inline]
fn compaction_abort_replay_ool_bytes(
    remap: &[u32],
    unique_offsets: &[usize],
    out_slice_len: usize,
) -> usize {
    let mut total = if out_slice_len > 12 { out_slice_len } else { 0 };
    for &cid in remap {
        if cid != COMPACT_NULL_ID {
            let ci = cid as usize;
            let len = unique_offsets[ci + 1] - unique_offsets[ci];
            if len > 12 {
                total = total.saturating_add(len);
            }
        }
    }
    total
}

/// Reserves initial scratch capacity for fused prefix-delim dictionary
/// compaction (`FlatTagTable`, `unique_hashes`, `unique_arena`,
/// `unique_offsets`, `remap`) before any of those buffers are allocated.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy the initial scratch reservation.
fn reserve_compaction_scratch_init(
    reservation: &mut MemoryReservation,
    n: usize,
    init_cap: usize,
) -> DataFusionResult<usize> {
    let bytes = init_cap
        .saturating_mul(8)
        .saturating_add(init_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(init_cap.saturating_mul(16))
        .saturating_add(
            init_cap
                .saturating_add(1)
                .saturating_mul(size_of::<usize>()),
        )
        .saturating_add(n.saturating_mul(size_of::<u32>()));
    reservation.try_grow(bytes)?;
    Ok(bytes)
}

/// Reserves incremental growth of `unique_arena`, `unique_hashes`,
/// `unique_offsets`, and `FlatTagTable` before inserting a new unique host.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy the growth reservation.
fn reserve_compaction_insert_growth(
    reservation: &mut MemoryReservation,
    scratch_bytes: &mut usize,
    unique_arena: &mut Vec<u8>,
    (hashes_len, hashes_cap): (usize, usize),
    new_bytes_len: usize,
) -> DataFusionResult<()> {
    if unique_arena.len().saturating_add(new_bytes_len) > unique_arena.capacity() {
        let old_cap = unique_arena.capacity();
        let target = unique_arena
            .len()
            .saturating_add(new_bytes_len)
            .max(old_cap.saturating_mul(2));
        let grow = target.saturating_sub(old_cap);
        reservation.try_grow(grow)?;
        *scratch_bytes = scratch_bytes.saturating_add(grow);
        unique_arena.reserve(target.saturating_sub(unique_arena.len()));
    }
    if hashes_len == hashes_cap {
        let new_cap = hashes_cap.saturating_mul(2).max(16);
        let grow = new_cap
            .saturating_sub(hashes_cap)
            .saturating_mul(size_of::<u64>() + size_of::<usize>() + 8);
        reservation.try_grow(grow)?;
        *scratch_bytes = scratch_bytes.saturating_add(grow);
    }
    Ok(())
}

/// Evaluates an anchored URL-host [`PrefixDelimPattern`] over a shared unpacked
/// [`CompressedOnPairDict`], fusing `FlatTagTable` compaction directly when
/// `compact_group_key && n >= MIN_COMPACT_DICT_LEN` so low-cardinality GROUP BY
/// keys never allocate a full `N`-entry intermediate `VarBinViewArray`.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating.
/// If unique cardinality exceeds `N / 2`, aborts compaction cleanly,
/// reconstructs rows `0..row`, and finishes building the full `N`-entry
/// `VarBinViewArray`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
fn eval_native_prefix_delim_inner(
    view: &CompressedOnPairDict,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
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
    reservation.try_grow(256)?;
    let mut scratch = Vec::with_capacity(256);
    let mut early_stopped_rows = 0usize;
    let mut tail_tokens_skipped = 0usize;

    if compact_group_key && n >= MIN_COMPACT_DICT_LEN {
        let max_unique = n / 2;
        let init_cap = max_unique.min(4096);
        let mut scratch_bytes = reserve_compaction_scratch_init(reservation, n, init_cap)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_hashes: Vec<u64> = Vec::with_capacity(init_cap);
        let mut unique_arena: Vec<u8> = Vec::with_capacity(init_cap.saturating_mul(16));
        let mut unique_offsets: Vec<usize> = Vec::with_capacity(init_cap.saturating_add(1));
        unique_offsets.push(0);
        let mut remap: Vec<u32> = Vec::with_capacity(n);
        let mut prev_cid: Option<u32> = None;

        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let (out_slice, skipped) = extract_prefix_delim_row(
                view,
                row,
                pattern,
                token_meta,
                &nl_matcher,
                &mut scratch,
                reservation,
            )?;
            if skipped > 0 {
                early_stopped_rows += 1;
                tail_tokens_skipped += skipped;
            }
            if let Some(pcid) = prev_cid {
                let pi = pcid as usize;
                if &unique_arena[unique_offsets[pi]..unique_offsets[pi + 1]] == out_slice {
                    remap.push(pcid);
                    continue;
                }
            }
            let h = table_hash(hasher.hash_bytes(out_slice));
            if let Some(&cid) = table.find(h, |&cid| {
                let ci = cid as usize;
                &unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]] == out_slice
            }) {
                remap.push(cid);
                prev_cid = Some(cid);
            } else if unique_hashes.len() >= max_unique {
                // Compaction abort (`unique_len > n / 2`): reserve descriptor
                // buffer + exact per-row out-of-line payload bytes before
                // allocating `full_builder`, reconstruct `0..row`, then free scratch.
                let replay_ool =
                    compaction_abort_replay_ool_bytes(&remap, &unique_offsets, out_slice.len());
                let builder_init = n.saturating_mul(16).saturating_add(replay_ool);
                reservation.try_grow(builder_init)?;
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
                reservation.shrink(scratch_bytes.min(reservation.size()));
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
                        reservation,
                    )?;
                    if rem_skipped > 0 {
                        early_stopped_rows += 1;
                        tail_tokens_skipped += rem_skipped;
                    }
                    if rem_slice.len() > 12 {
                        reservation.try_grow(rem_slice.len())?;
                    }
                    full_builder.append_value(rem_slice);
                }
                let scratch_cap = scratch.capacity();
                drop(scratch);
                reservation.shrink(scratch_cap.min(reservation.size()));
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
                reserve_compaction_insert_growth(
                    reservation,
                    &mut scratch_bytes,
                    &mut unique_arena,
                    (unique_hashes.len(), unique_hashes.capacity()),
                    out_slice.len(),
                )?;
                unique_arena.extend_from_slice(out_slice);
                unique_offsets.push(unique_arena.len());
                unique_hashes.push(h);
                table.insert_unique(h, cid, |&existing_cid| unique_hashes[existing_cid as usize]);
                remap.push(cid);
                prev_cid = Some(cid);
            }
        }

        let unique_len = unique_hashes.len();
        let unique_builder_bytes = unique_len
            .saturating_mul(16)
            .saturating_add(unique_arena.len());
        reservation.try_grow(unique_builder_bytes)?;
        let mut unique_builder = VarBinViewBuilder::with_capacity_in(
            DType::Utf8(Nullability::NonNullable),
            unique_len,
            BufferAllocatorRef::static_ref().clone(),
        );
        for ci in 0..unique_len {
            unique_builder.append_value(&unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]]);
        }
        let unique_values = unique_builder.finish_into_varbinview().into_array();
        let remap_bytes = remap.capacity().saturating_mul(size_of::<u32>());
        drop(table);
        drop(unique_hashes);
        drop(unique_arena);
        drop(unique_offsets);
        let scratch_cap = scratch.capacity();
        drop(scratch);
        let release_scratch = scratch_bytes
            .saturating_sub(remap_bytes)
            .saturating_add(scratch_cap);
        reservation.shrink(release_scratch.min(reservation.size()));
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

    reservation.try_grow(n.saturating_mul(16))?;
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
        let (out_slice, skipped) = extract_prefix_delim_row(
            view,
            row,
            pattern,
            token_meta,
            &nl_matcher,
            &mut scratch,
            reservation,
        )?;
        if skipped > 0 {
            early_stopped_rows += 1;
            tail_tokens_skipped += skipped;
        }
        if out_slice.len() > 12 {
            reservation.try_grow(out_slice.len())?;
        }
        builder.append_value(out_slice);
    }
    let scratch_cap = scratch.capacity();
    drop(scratch);
    reservation.shrink(scratch_cap.min(reservation.size()));

    Ok((
        CachedEvalResult::Values {
            values: builder.finish_into_varbinview().into_array(),
            compacted: None,
        },
        early_stopped_rows,
        tail_tokens_skipped,
    ))
}

/// Extracts an anchored URL host matching `^https?://(?:www\.)?([^/]+)/.*$`
/// (or without `(?:www\.)?` when `!pattern.strip_www`) from a raw UTF-8 byte
/// slice.
///
/// Returns `(output_slice, matched_span)`:
/// - On match: `output_slice` is the captured host and `matched_span` is
///   `Some((cap_start, slash_pos))`, where `&bytes[..=slash_pos]` is the full
///   matched `scheme://[www.]host/` prefix.
/// - On mismatch: `output_slice` is `bytes` unchanged and `matched_span` is
///   `None`.
///
/// When `check_tail_newline` is `false`, the caller guarantees `bytes`
/// contains no `b'\n'`, skipping any scan of the trailing path bytes.
#[inline]
pub(crate) fn extract_prefix_delim_bytes(
    bytes: &[u8],
    pattern: PrefixDelimPattern,
    check_tail_newline: bool,
) -> (&[u8], Option<(usize, usize)>) {
    let host_start = if bytes.starts_with(b"http://") {
        7
    } else if bytes.starts_with(b"https://") {
        8
    } else {
        return (bytes, None);
    };
    let Some(rel) = bytes[host_start..].iter().position(|&b| b == b'/') else {
        return (bytes, None);
    };
    let slash_pos = host_start + rel;
    if slash_pos == host_start {
        return (bytes, None);
    }
    if check_tail_newline && bytes[slash_pos + 1..].contains(&b'\n') {
        return (bytes, None);
    }
    let cap_start = if pattern.strip_www
        && slash_pos - host_start > 4
        && bytes[host_start..host_start + 4] == *b"www."
    {
        host_start + 4
    } else {
        host_start
    };
    (&bytes[cap_start..slash_pos], Some((cap_start, slash_pos)))
}

/// Configuration for [`eval_native_prefix_delim_from_bytes`].
struct PrefixDelimEvalOpts<'a> {
    /// Compiled URL host extraction pattern.
    pattern: PrefixDelimPattern,
    /// Target Arrow output field (used for output nullability).
    output_field: &'a arrow::datatypes::Field,
    /// Whether to fuse low-cardinality GROUP BY dictionary compaction.
    compact_group_key: bool,
    /// Whether individual rows may contain `b'\n'` after the host-closing `'/'`.
    check_tail_newline: bool,
}

/// Evaluates [`PrefixDelimPattern`] natively over a contiguous [`FlatDict`]
/// with a single whole-buffer newline check and sorted-run prefix memoization,
/// reserving scratch and output capacity on `reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
fn eval_native_prefix_delim_flat(
    flat: &crate::storage::file_cache::FlatDict,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<CachedEvalResult> {
    let opts = PrefixDelimEvalOpts {
        pattern,
        output_field,
        compact_group_key,
        check_tail_newline: flat.bytes.contains(&b'\n'),
    };
    eval_native_prefix_delim_from_bytes(
        flat.len(),
        true,
        |_| true,
        |row| {
            let code = u32::try_from(row).expect("FlatDict row index fits in u32");
            flat.get_bytes(code).unwrap_or(&[])
        },
        &opts,
        reservation,
    )
}

/// Evaluates [`PrefixDelimPattern`] natively over a [`VarBinViewArray`] with
/// sorted-run prefix memoization and full null preservation, reserving scratch
/// and output capacity on `reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or a [`DataFusionError`] if
/// reading validity fails or compacted dictionary cardinality exceeds `u32::MAX`.
fn eval_native_prefix_delim_varbinview(
    vbv: &VarBinViewArray,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<CachedEvalResult> {
    let n = vbv.len();
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = validity.all_true();
    let opts = PrefixDelimEvalOpts {
        pattern,
        output_field,
        compact_group_key,
        check_tail_newline: true,
    };
    eval_native_prefix_delim_from_bytes(
        n,
        all_valid,
        |row| validity.value(row),
        |row| varbinview_bytes_at(vbv, row),
        &opts,
        reservation,
    )
}

/// Shared prefix-memoized host extractor over any random-access UTF-8 byte
/// dictionary (`FlatDict` or `VarBinViewArray`), fusing `FlatTagTable`
/// compaction when `opts.compact_group_key && n >= MIN_COMPACT_DICT_LEN`.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating.
/// Adjacent dictionary entries sharing the same `scheme://[www.]host/` prefix
/// (the common case on sorted URL dictionaries) reuse the previous compacted
/// ID or host slice directly without re-scanning, re-hashing, or probing the
/// hash table.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
fn eval_native_prefix_delim_from_bytes<'a>(
    n: usize,
    all_valid: bool,
    is_valid: impl Fn(usize) -> bool,
    get_bytes: impl Fn(usize) -> &'a [u8],
    opts: &PrefixDelimEvalOpts<'_>,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<CachedEvalResult> {
    let pattern = opts.pattern;
    let check_tail_newline = opts.check_tail_newline;
    let nullability = if opts.output_field.is_nullable() || !all_valid {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    };

    if opts.compact_group_key && n >= MIN_COMPACT_DICT_LEN {
        let max_unique = n / 2;
        let init_cap = max_unique.min(4096);
        let mut scratch_bytes = reserve_compaction_scratch_init(reservation, n, init_cap)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_hashes: Vec<u64> = Vec::with_capacity(init_cap);
        let mut unique_arena: Vec<u8> = Vec::with_capacity(init_cap.saturating_mul(16));
        let mut unique_offsets: Vec<usize> = Vec::with_capacity(init_cap.saturating_add(1));
        unique_offsets.push(0);
        let mut remap: Vec<u32> = Vec::with_capacity(n);
        // Memoized `(prev_row, prefix_len, prev_cid)` for the last matched URL prefix.
        let mut prev_match: Option<(usize, usize, u32)> = None;
        let mut prev_cid: Option<u32> = None;

        for row in 0..n {
            if !all_valid && !is_valid(row) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let bytes = get_bytes(row);
            if let Some((prev_row, prefix_len, pcid)) = prev_match {
                let prev_prefix = &get_bytes(prev_row)[..prefix_len];
                if bytes.len() >= prefix_len
                    && bytes[..prefix_len] == *prev_prefix
                    && (!check_tail_newline || !bytes[prefix_len..].contains(&b'\n'))
                {
                    remap.push(pcid);
                    continue;
                }
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
            if let Some(pcid) = prev_cid {
                let pi = pcid as usize;
                if &unique_arena[unique_offsets[pi]..unique_offsets[pi + 1]] == out_slice {
                    remap.push(pcid);
                    if let Some((_, slash_pos)) = matched_span {
                        prev_match = Some((row, slash_pos + 1, pcid));
                    }
                    continue;
                }
            }
            let h = table_hash(hasher.hash_bytes(out_slice));
            let cid = if let Some(&existing_cid) = table.find(h, |&cid| {
                let ci = cid as usize;
                &unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]] == out_slice
            }) {
                existing_cid
            } else if unique_hashes.len() >= max_unique {
                // Compaction abort (`unique_len > n / 2`): reserve descriptor
                // buffer + exact per-row out-of-line payload bytes before
                // allocating `full_builder`, reconstruct `0..row`, then free scratch.
                let replay_ool =
                    compaction_abort_replay_ool_bytes(&remap, &unique_offsets, out_slice.len());
                let builder_init = n.saturating_mul(16).saturating_add(replay_ool);
                reservation.try_grow(builder_init)?;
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
                reservation.shrink(scratch_bytes.min(reservation.size()));
                let mut rem_prev: Option<(usize, usize, usize)> =
                    matched_span.map(|(cs, sp)| (row, cs, sp));
                for rem_row in (row + 1)..n {
                    if !all_valid && !is_valid(rem_row) {
                        full_builder.append_null();
                        continue;
                    }
                    let rem_bytes = get_bytes(rem_row);
                    if let Some((prev_row, cap_start, slash_pos)) = rem_prev {
                        let prefix_len = slash_pos + 1;
                        let prev_prefix = &get_bytes(prev_row)[..prefix_len];
                        if rem_bytes.len() >= prefix_len
                            && rem_bytes[..prefix_len] == *prev_prefix
                            && (!check_tail_newline || !rem_bytes[prefix_len..].contains(&b'\n'))
                        {
                            let host = &rem_bytes[cap_start..slash_pos];
                            if host.len() > 12 {
                                reservation.try_grow(host.len())?;
                            }
                            full_builder.append_value(host);
                            continue;
                        }
                    }
                    let (rem_slice, rem_span) =
                        extract_prefix_delim_bytes(rem_bytes, pattern, check_tail_newline);
                    if rem_slice.len() > 12 {
                        reservation.try_grow(rem_slice.len())?;
                    }
                    full_builder.append_value(rem_slice);
                    if let Some((cs, sp)) = rem_span {
                        rem_prev = Some((rem_row, cs, sp));
                    }
                }
                return Ok(CachedEvalResult::Values {
                    values: full_builder.finish_into_varbinview().into_array(),
                    compacted: None,
                });
            } else {
                let new_cid = u32::try_from(unique_hashes.len()).map_err(|_| {
                    DataFusionError::Execution("compacted dictionary length exceeds u32".to_owned())
                })?;
                reserve_compaction_insert_growth(
                    reservation,
                    &mut scratch_bytes,
                    &mut unique_arena,
                    (unique_hashes.len(), unique_hashes.capacity()),
                    out_slice.len(),
                )?;
                unique_arena.extend_from_slice(out_slice);
                unique_offsets.push(unique_arena.len());
                unique_hashes.push(h);
                table.insert_unique(h, new_cid, |&existing_cid| {
                    unique_hashes[existing_cid as usize]
                });
                new_cid
            };
            remap.push(cid);
            prev_cid = Some(cid);
            if let Some((_, slash_pos)) = matched_span {
                prev_match = Some((row, slash_pos + 1, cid));
            }
        }

        let unique_len = unique_hashes.len();
        let unique_builder_bytes = unique_len
            .saturating_mul(16)
            .saturating_add(unique_arena.len());
        reservation.try_grow(unique_builder_bytes)?;
        let mut unique_builder = VarBinViewBuilder::with_capacity_in(
            DType::Utf8(Nullability::NonNullable),
            unique_len,
            BufferAllocatorRef::static_ref().clone(),
        );
        for ci in 0..unique_len {
            unique_builder.append_value(&unique_arena[unique_offsets[ci]..unique_offsets[ci + 1]]);
        }
        let unique_values = unique_builder.finish_into_varbinview().into_array();
        let remap_bytes = remap.capacity().saturating_mul(size_of::<u32>());
        drop(table);
        drop(unique_hashes);
        drop(unique_arena);
        drop(unique_offsets);
        let release_scratch = scratch_bytes.saturating_sub(remap_bytes);
        reservation.shrink(release_scratch.min(reservation.size()));
        return Ok(CachedEvalResult::Values {
            values: unique_values.clone(),
            compacted: Some(CompactedDict {
                remap: Arc::new(remap),
                unique_values,
            }),
        });
    }

    reservation.try_grow(n.saturating_mul(16))?;
    let mut builder = VarBinViewBuilder::with_capacity_in(
        DType::Utf8(nullability),
        n,
        BufferAllocatorRef::static_ref().clone(),
    );
    let mut prev_match: Option<(usize, usize, usize)> = None;
    for row in 0..n {
        if !all_valid && !is_valid(row) {
            builder.append_null();
            continue;
        }
        let bytes = get_bytes(row);
        if let Some((prev_row, cap_start, slash_pos)) = prev_match {
            let prefix_len = slash_pos + 1;
            let prev_prefix = &get_bytes(prev_row)[..prefix_len];
            if bytes.len() >= prefix_len
                && bytes[..prefix_len] == *prev_prefix
                && (!check_tail_newline || !bytes[prefix_len..].contains(&b'\n'))
            {
                let host = &bytes[cap_start..slash_pos];
                if host.len() > 12 {
                    reservation.try_grow(host.len())?;
                }
                builder.append_value(host);
                continue;
            }
        }
        let (out_slice, matched_span) =
            extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
        if out_slice.len() > 12 {
            reservation.try_grow(out_slice.len())?;
        }
        builder.append_value(out_slice);
        if let Some((cs, sp)) = matched_span {
            prev_match = Some((row, cs, sp));
        }
    }

    Ok(CachedEvalResult::Values {
        values: builder.finish_into_varbinview().into_array(),
        compacted: None,
    })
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

/// Returns the exact Unicode character count of a UTF-8 byte slice, using an
/// `O(1)` byte-length fast path when the slice is pure ASCII.
#[inline]
pub(crate) fn utf8_char_len(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        bytes.len()
    } else {
        std::str::from_utf8(bytes).map_or_else(
            |_| bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count(),
            |s| s.chars().count(),
        )
    }
}

/// Returns the element width in bytes for numeric output types supported by
/// [`build_length_output_primitive`] and [`build_length_prim_from_iter`].
#[inline]
fn length_output_elem_bytes(output_dt: &DataType) -> Option<usize> {
    match output_dt {
        DataType::Int32 | DataType::UInt32 => Some(size_of::<u32>()),
        DataType::Int64 | DataType::UInt64 | DataType::Float64 => Some(size_of::<u64>()),
        _ => None,
    }
}

/// Evaluates SQL `length` / `char_length` / `character_length` directly over
/// UTF-8 dictionary values (`FlatDict`, compressed `OnPair`, or `VarBinView`),
/// using an ASCII fast path (`bytes.len()`) and exact UTF-8 character counting
/// for non-ASCII strings.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating
/// so tight memory pools return [`DataFusionError::ResourcesExhausted`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving scratch or
/// output capacity fails, or a [`DataFusionError`] if reading dictionary
/// validity or unpacking `OnPair` fails.
fn try_eval_native_char_length(
    values: &VortexArrayRef,
    output_dt: &DataType,
    shared_eval: &SharedDictEvalRegistry,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let extra_out_elem_bytes = if matches!(output_dt, DataType::UInt64) {
        0
    } else {
        out_elem_bytes
    };
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        let n = flat.len();
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(vals_bytes.saturating_add(out_bytes))?;
        let mut vals_u64 = Vec::with_capacity(n);
        if flat.bytes.is_ascii() {
            for w in flat.offsets.windows(2) {
                let Some(byte_len) = w[1].checked_sub(w[0]) else {
                    return Ok(None);
                };
                vals_u64.push(u64::from(byte_len));
            }
        } else {
            for w in flat.offsets.windows(2) {
                let (Ok(start), Ok(end)) = (usize::try_from(w[0]), usize::try_from(w[1])) else {
                    return Ok(None);
                };
                let Some(bytes) = flat.bytes.get(start..end) else {
                    return Ok(None);
                };
                vals_u64.push(utf8_char_len(bytes) as u64);
            }
        }
        let out = build_length_output_primitive(
            vals_u64,
            vortex::array::validity::Validity::NonNullable,
            output_dt,
        );
        if extra_out_elem_bytes > 0 {
            reservation.shrink(vals_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(view) = shared_eval.get_or_build_onpair_view(values, ctx)? {
        let num_tokens = view.num_tokens();
        let n = view.len();
        let tok_bytes = num_tokens.saturating_mul(size_of::<usize>());
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(
            tok_bytes
                .saturating_add(vals_bytes)
                .saturating_add(out_bytes),
        )?;
        let mut token_char_lens = Vec::with_capacity(num_tokens);
        for tid in 0..num_tokens {
            let code = u16::try_from(tid).expect("OnPair token ID fits in u16");
            let tok = view.dict_token(code);
            let clen = if tok.is_ascii() {
                tok.len()
            } else {
                // In valid UTF-8, every code point has exactly one non-continuation
                // byte `(b & 0xC0) != 0x80`, so character counts are additive across
                // arbitrary byte-pair token boundaries.
                tok.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
            };
            token_char_lens.push(clen);
        }
        let all_valid = view.all_valid();
        let mut vals_u64 = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                vals_u64.push(0);
                continue;
            }
            let mut total = 0usize;
            for &code in view.row_codes(row) {
                total = total.saturating_add(token_char_lens[usize::from(code)]);
            }
            vals_u64.push(total as u64);
        }
        drop(token_char_lens);
        let validity = if all_valid {
            vortex::array::validity::Validity::NonNullable
        } else {
            vortex::array::validity::Validity::from_mask(
                view.validity().clone(),
                Nullability::Nullable,
            )
        };
        let out = build_length_output_primitive(vals_u64, validity, output_dt);
        let release = tok_bytes.saturating_add(if extra_out_elem_bytes > 0 {
            vals_bytes
        } else {
            0
        });
        reservation.shrink(release.min(reservation.size()));
        return Ok(out);
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        let n = values.len();
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(vals_bytes.saturating_add(out_bytes))?;
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .clone()
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut vals_u64 = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !mask.value(row) {
                vals_u64.push(0);
                continue;
            }
            vals_u64.push(utf8_char_len(varbinview_bytes_at(&vbv, row)) as u64);
        }
        let out = build_length_output_primitive(vals_u64, validity, output_dt);
        if extra_out_elem_bytes > 0 {
            reservation.shrink(vals_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    Ok(None)
}

/// Builds a target [`PrimitiveArray`] (`Int32`/`Int64`/`UInt32`/`UInt64`) directly
/// from an iterator of `Option<u64>` scaled lengths without an intermediate `Vec<u64>`.
fn build_length_prim_from_iter(
    len: usize,
    iter: impl Iterator<Item = Option<u64>>,
    vx_validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    match output_dt {
        DataType::Int32 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = i32::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::Int64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = i64::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::UInt32 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = u32::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::UInt64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                v.push(x?);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::Float64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = u32::try_from(x?).ok()?;
                v.push(f64::from(n));
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        _ => None,
    }
}

/// Converts a sliced Arrow null buffer window `(offset, len)` into a Vortex
/// [`Mask`] and [`vortex::array::validity::Validity`] with an `O(1)` fast path
/// when no nulls are present.
fn arrow_nulls_to_vortex(
    array: &dyn arrow::array::Array,
    offset: usize,
    len: usize,
) -> (Mask, vortex::array::validity::Validity) {
    if let Some(nulls) = array.nulls() {
        let sliced = nulls.slice(offset, len);
        if sliced.null_count() > 0 {
            let mask = Mask::from_iter((0..len).map(|i| sliced.is_valid(i)));
            let validity =
                vortex::array::validity::Validity::from_mask(mask.clone(), Nullability::Nullable);
            return (mask, validity);
        }
    }
    (
        Mask::new_true(len),
        vortex::array::validity::Validity::NonNullable,
    )
}

/// Scales a Vortex [`PrimitiveArray`] of byte lengths by `mul` (`1` or `8`) into
/// the requested integer [`DataType`] (`Int32`/`Int64`/`UInt32`/`UInt64`) without
/// an intermediate `Vec<u64>`.
fn scale_length_primitive(
    prim: &PrimitiveArray,
    mul: u64,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    let len = prim.len();
    match prim.ptype() {
        PType::U32 => build_length_prim_from_iter(
            len,
            prim.as_slice::<u32>()
                .iter()
                .map(|&v| u64::from(v).checked_mul(mul)),
            validity,
            output_dt,
        ),
        PType::I32 => build_length_prim_from_iter(
            len,
            prim.as_slice::<i32>()
                .iter()
                .map(|&v| u64::try_from(v).ok().and_then(|x| x.checked_mul(mul))),
            validity,
            output_dt,
        ),
        PType::U64 => build_length_prim_from_iter(
            len,
            prim.as_slice::<u64>().iter().map(|&v| v.checked_mul(mul)),
            validity,
            output_dt,
        ),
        PType::I64 => build_length_prim_from_iter(
            len,
            prim.as_slice::<i64>()
                .iter()
                .map(|&v| u64::try_from(v).ok().and_then(|x| x.checked_mul(mul))),
            validity,
            output_dt,
        ),
        _ => None,
    }
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` / `char_length`
/// natively on non-dictionary [`VortexColumn`] variants (`OnPair` and
/// `ArrowFallback` over `StringView`/`BinaryView`/`Utf8`/`LargeUtf8`/`Binary`/
/// `LargeBinary`), returning a [`VortexColumn::Primitive`] with zero string
/// copies, zero `VarBinView` materialization, and zero Arrow `RecordBatch`
/// round-trip.
///
/// Pre-reserves scratch, validity mask, and output capacity on `pool` before
/// any allocation so tight query memory pools fail cleanly with
/// [`DataFusionError::ResourcesExhausted`]. On success, shrinks off temporary
/// scratch (such as intermediate `OnPair` primitive lengths) and returns the
/// retained [`MemoryReservation`] alongside the [`VortexColumn::Primitive`] so
/// output and validity bytes stay charged while the segment column is live.
/// On fallback (`Ok(None)`) or error, all temporary charges release immediately.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving scratch,
/// validity, or output capacity exceeds `pool`, or a [`DataFusionError`] if
/// slicing a Vortex array or reading its validity mask fails.
fn try_eval_native_length_on_col(
    col: &VortexColumn,
    kernel: NativeKernel,
    output_dt: &DataType,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_length_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            let mul: u64 = match kernel {
                NativeKernel::ByteLength => 1,
                NativeKernel::BitLength => 8,
                NativeKernel::CharLength
                | NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => return Ok(None),
            };
            let prim_bytes = len.saturating_mul(size_of::<u64>());
            let mask_bytes = len.div_ceil(8);
            let out_bytes = len.saturating_mul(out_elem_bytes);
            reservation.try_grow(
                prim_bytes
                    .saturating_add(mask_bytes)
                    .saturating_add(out_bytes),
            )?;
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let Ok(applied) = sliced.apply(&byte_length(root())) else {
                return Ok(None);
            };
            let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
                return Ok(None);
            };
            let validity = prim
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let mask = validity
                .clone()
                .execute_mask(*len, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Some(out_prim) = scale_length_primitive(&prim, mul, validity, output_dt) else {
                return Ok(None);
            };
            drop(prim);
            let retained_mask_bytes = if mask.all_true() { 0 } else { mask_bytes };
            let retained_bytes = out_bytes.saturating_add(retained_mask_bytes);
            let release = reservation.size().saturating_sub(retained_bytes);
            if release > 0 {
                reservation.shrink(release);
            }
            Ok(Some((
                VortexColumn::Primitive {
                    array: out_prim,
                    validity: mask,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let supported = match kernel {
                NativeKernel::ByteLength | NativeKernel::BitLength => {
                    array.as_any().is::<StringViewArray>()
                        || array.as_any().is::<BinaryViewArray>()
                        || array.as_any().is::<StringArray>()
                        || array.as_any().is::<BinaryArray>()
                        || array.as_any().is::<LargeStringArray>()
                        || array.as_any().is::<LargeBinaryArray>()
                }
                NativeKernel::CharLength => {
                    array.as_any().is::<StringViewArray>()
                        || array.as_any().is::<StringArray>()
                        || array.as_any().is::<LargeStringArray>()
                }
                NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => false,
            };
            if !supported {
                return Ok(None);
            }
            let has_nulls = array
                .nulls()
                .is_some_and(|n| n.slice(*offset, *len).null_count() > 0);
            let mask_bytes = if has_nulls { len.div_ceil(8) } else { 0 };
            let out_bytes = len.saturating_mul(out_elem_bytes);
            reservation.try_grow(mask_bytes.saturating_add(out_bytes))?;
            let (mask, validity) = arrow_nulls_to_vortex(array.as_ref(), *offset, *len);
            let out_prim = match kernel {
                NativeKernel::ByteLength | NativeKernel::BitLength => {
                    let mul: u64 = if matches!(kernel, NativeKernel::BitLength) {
                        8
                    } else {
                        1
                    };
                    if let Some(sv) = array.as_any().downcast_ref::<StringViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            sv.views()[*offset..*offset + *len]
                                .iter()
                                .map(|&v| u64::from(ByteView::from(v).length).checked_mul(mul)),
                            validity,
                            output_dt,
                        )
                    } else if let Some(bv) = array.as_any().downcast_ref::<BinaryViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            bv.views()[*offset..*offset + *len]
                                .iter()
                                .map(|&v| u64::from(ByteView::from(v).length).checked_mul(mul)),
                            validity,
                            output_dt,
                        )
                    } else if let Some(sa) = array.as_any().downcast_ref::<StringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            sa.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(ba) = array.as_any().downcast_ref::<BinaryArray>() {
                        build_length_prim_from_iter(
                            *len,
                            ba.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lsa) = array.as_any().downcast_ref::<LargeStringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            lsa.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lba) = array.as_any().downcast_ref::<LargeBinaryArray>() {
                        build_length_prim_from_iter(
                            *len,
                            lba.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else {
                        None
                    }
                }
                NativeKernel::CharLength => {
                    let all_valid = mask.all_true();
                    if let Some(sv) = array.as_any().downcast_ref::<StringViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && sv.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(sv.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(sa) = array.as_any().downcast_ref::<StringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && sa.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(sa.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lsa) = array.as_any().downcast_ref::<LargeStringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && lsa.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(lsa.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else {
                        None
                    }
                }
                NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => None,
            };
            Ok(out_prim.map(|prim| {
                (
                    VortexColumn::Primitive {
                        array: prim,
                        validity: mask,
                        offset: 0,
                        len: *len,
                    },
                    reservation,
                )
            }))
        }
        _ => Ok(None),
    }
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` directly on `values`
/// via zero-copy `FlatDict` offset subtraction, `VarBinView` view-length reads,
/// or Vortex's native [`byte_length`] kernel without decompressing `OnPair`
/// strings, reserving output capacity on `reservation` before allocating.
fn try_eval_native_byte_length(
    values: &VortexArrayRef,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength => 1,
        NativeKernel::BitLength => 8,
        NativeKernel::CharLength
        | NativeKernel::TimestampSecondsPart(_)
        | NativeKernel::PrefixDelimExtract(_)
        | NativeKernel::IsNonEmpty
        | NativeKernel::IsEmpty => {
            return Ok(None);
        }
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        let lens = fc_lens.byte_lengths();
        let n = lens.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            lens.iter()
                .map(|&byte_len| u64::from(byte_len).checked_mul(mul)),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            flat.offsets.windows(2).map(|w| {
                let byte_len = w[1].checked_sub(w[0])?;
                u64::from(byte_len).checked_mul(mul)
            }),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        let n = vbv.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            vbv.views()
                .iter()
                .map(|view| u64::from(view.len()).checked_mul(mul)),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    let len = values.len();
    let prim_bytes = len.saturating_mul(size_of::<u64>());
    let out_bytes = len.saturating_mul(out_elem_bytes);
    reservation.try_grow(prim_bytes.saturating_add(out_bytes))?;
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        reservation.shrink(prim_bytes.saturating_add(out_bytes).min(reservation.size()));
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        reservation.shrink(prim_bytes.saturating_add(out_bytes).min(reservation.size()));
        return Ok(None);
    };
    let validity = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let out = scale_length_primitive(&prim, mul, validity, output_dt)
        .map(vortex::array::IntoArray::into_array);
    drop(prim);
    let release = if out.is_some() {
        prim_bytes
    } else {
        prim_bytes.saturating_add(out_bytes)
    };
    reservation.shrink(release.min(reservation.size()));
    Ok(out)
}

/// Returns `true` when `expr` is an empty string or binary literal (`""` / `b""`).
fn is_empty_string_lit(expr: &Arc<dyn PhysicalExpr>) -> bool {
    (expr.as_ref() as &dyn Any)
        .downcast_ref::<Literal>()
        .is_some_and(|lit| match lit.value() {
            ScalarValue::Utf8(Some(s))
            | ScalarValue::LargeUtf8(Some(s))
            | ScalarValue::Utf8View(Some(s)) => s.is_empty(),
            ScalarValue::Binary(Some(b))
            | ScalarValue::LargeBinary(Some(b))
            | ScalarValue::BinaryView(Some(b)) => b.is_empty(),
            _ => false,
        })
}

/// Returns whether `expr` references column `(col_idx, col_name)` at any node.
fn expr_references_col(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    expr.children()
        .iter()
        .any(|child| expr_references_col(child, col_idx, col_name))
}

/// Returns `true` when `expr` is a direct reference to column `(col_idx, col_name)`
/// (optionally wrapped in a transparent UTF-8/binary `CAST`).
fn is_target_col_expr(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && matches!(
            cast.cast_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
        )
    {
        return is_target_col_expr(cast.expr(), col_idx, col_name);
    }
    false
}

/// Returns `true` when every reference to `(col_idx, col_name)` inside `expr`
/// is strictly an emptiness (`= ''` / `<> ''`) or nullability (`IS [NOT] NULL`)
/// predicate, so the column's dictionary does not need full string expansion.
fn expr_uses_col_only_for_emptiness_or_nullability(
    expr: &Arc<dyn PhysicalExpr>,
    col_idx: usize,
    col_name: &str,
) -> bool {
    if !expr_references_col(expr, col_idx, col_name) {
        return true;
    }
    if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return expr_uses_col_only_for_emptiness_or_nullability(not.arg(), col_idx, col_name);
    }
    if let Some(is_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>() {
        return is_target_col_expr(is_null.arg(), col_idx, col_name);
    }
    if let Some(is_not_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>() {
        return is_target_col_expr(is_not_null.arg(), col_idx, col_name);
    }
    if let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And | Operator::Or => {
                return expr_uses_col_only_for_emptiness_or_nullability(
                    bin.left(),
                    col_idx,
                    col_name,
                ) && expr_uses_col_only_for_emptiness_or_nullability(
                    bin.right(),
                    col_idx,
                    col_name,
                );
            }
            Operator::Eq | Operator::NotEq => {
                let left_col = is_target_col_expr(bin.left(), col_idx, col_name);
                let right_col = is_target_col_expr(bin.right(), col_idx, col_name);
                if left_col && is_empty_string_lit(bin.right()) {
                    return true;
                }
                if right_col && is_empty_string_lit(bin.left()) {
                    return true;
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

/// Classifies a pushed-down `VortexSource` projection expression `expr` when
/// it is a single-column `octet_length` or `character_length` / `length` call
/// (optionally wrapped in lossless numeric casts), returning
/// `Some((table_col_idx, demand))`.
fn classify_pushed_length_projection(
    expr: &Arc<dyn PhysicalExpr>,
    file_schema: &SchemaRef,
) -> Option<(usize, crate::oracle::vortex_scan::FrontCodedLengthDemand)> {
    use crate::oracle::vortex_scan::FrontCodedLengthDemand;

    let peeled = peel_lossless_length_output_casts(expr, file_schema);
    let sfn = (peeled.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 1 {
        return None;
    }
    let arg = peel_lossless_str_or_bin_casts(&sfn.args()[0], file_schema);
    let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let table_col_idx = col.index();
    let input_dt = file_schema.fields().get(table_col_idx)?.data_type();
    let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
    if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
        && is_str_or_bin_type(input_dt)
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
        ));
    }
    if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
        && matches!(
            input_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::CharLengthsAndEmptiness,
        ));
    }
    None
}

/// Returns the stable column IDs (`PARQUET:field_id`, or fallback schema column
/// index) on `agg` paired with their [`FrontCodedLengthDemand`] whose
/// string/binary columns are consumed strictly for byte length, bit length,
/// UTF-8 character length, emptiness (`= ''` / `<> ''`), or nullability checks
/// (`COUNT(col)`, `IS [NOT] NULL`), so front-coded dictionaries can skip full
/// `FlatDict` string expansion.
#[must_use]
pub(crate) fn length_and_emptiness_only_col_ids(
    agg: &super::VortexAggregateExec,
) -> Vec<(u32, crate::oracle::vortex_scan::FrontCodedLengthDemand)> {
    use crate::oracle::vortex_scan::FrontCodedLengthDemand;

    use super::agg_state::AggKind;
    use super::key_layout::KeyLayout;

    let spec = &agg.spec;
    let file_schema = spec.file_scan_config.file_schema();
    let num_needed = spec.needed_scan_cols.len();
    let mut raw_col_needs_full_strings = vec![false; num_needed];
    let mut raw_col_has_length_consumer = vec![false; num_needed];
    let mut raw_col_needs_byte_len = vec![false; num_needed];
    let mut raw_col_needs_char_len = vec![false; num_needed];

    // 1. Any raw scan column used directly as a GROUP BY key requires full strings.
    let mut mark_key_col = |proj_col: usize| {
        if proj_col < num_needed {
            raw_col_needs_full_strings[proj_col] = true;
        }
    };
    match &spec.layout {
        KeyLayout::Empty => {}
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            for col in &s.cols {
                mark_key_col(col.proj_col);
            }
        }
        KeyLayout::GermanStr(s) => mark_key_col(s.proj_col),
        KeyLayout::FixedPlusStr(s) => {
            for col in &s.fixed_schema.cols {
                mark_key_col(col.proj_col);
            }
            mark_key_col(s.str_col.proj_col);
        }
        KeyLayout::RowBytes(s) => {
            for &proj_col in &s.proj_cols {
                mark_key_col(proj_col);
            }
        }
    }

    // 2. Any raw scan column used directly as a non-Count aggregate input requires full strings.
    for agg_kind in &spec.aggs {
        match agg_kind {
            AggKind::CountStar => {}
            AggKind::Count { proj_col, .. } => {
                if *proj_col < num_needed {
                    raw_col_has_length_consumer[*proj_col] = true;
                }
            }
            AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => {
                if *proj_col < num_needed {
                    raw_col_needs_full_strings[*proj_col] = true;
                }
            }
        }
    }

    // 3. Computed columns: only length/emptiness single-column kernels allow skipping expansion.
    for cc in &spec.computed_cols {
        let single_col = cc.input_proj_cols.len() == 1;
        for &proj_col in &cc.input_proj_cols {
            if proj_col < num_needed {
                match cc.native_kernel {
                    Some(NativeKernel::ByteLength | NativeKernel::BitLength) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                        raw_col_needs_byte_len[proj_col] = true;
                    }
                    Some(NativeKernel::CharLength) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                        raw_col_needs_char_len[proj_col] = true;
                    }
                    Some(NativeKernel::IsEmpty | NativeKernel::IsNonEmpty) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                    }
                    _ => {
                        raw_col_needs_full_strings[proj_col] = true;
                    }
                }
            }
        }
    }

    let proj = spec.file_scan_config.file_source().projection();
    let num_file_cols = file_schema.fields().len();
    let mut file_col_needs_full = vec![false; num_file_cols];
    let mut file_col_has_consumer = vec![false; num_file_cols];
    let mut file_col_needs_byte_len = vec![false; num_file_cols];
    let mut file_col_needs_char_len = vec![false; num_file_cols];

    // Inspect pushed-down `VortexSource` projection expressions:
    // - Pushed `octet_length(col)` -> `needs_byte_len`
    // - Pushed `length(col)` / `char_length(col)` -> `needs_char_len`
    // - Any other pushed expression -> full strings.
    if let Some(proj_exprs) = proj {
        for pexpr in proj_exprs.as_ref() {
            if (pexpr.expr.as_ref() as &dyn Any)
                .downcast_ref::<Column>()
                .is_some()
            {
                continue;
            }
            if let Some((table_col_idx, demand)) =
                classify_pushed_length_projection(&pexpr.expr, file_schema)
                && table_col_idx < num_file_cols
            {
                file_col_has_consumer[table_col_idx] = true;
                match demand {
                    FrontCodedLengthDemand::ByteLengthsAndEmptiness => {
                        file_col_needs_byte_len[table_col_idx] = true;
                    }
                    FrontCodedLengthDemand::CharLengthsAndEmptiness => {
                        file_col_needs_char_len[table_col_idx] = true;
                    }
                }
                continue;
            }
            for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
                if expr_references_col(&pexpr.expr, table_col_idx, field.name()) {
                    file_col_needs_full[table_col_idx] = true;
                }
            }
        }
    }

    for (scan_pos, &scan_col_idx) in spec.needed_scan_cols.iter().enumerate() {
        let table_col_idx = match proj {
            None => Some(scan_col_idx),
            Some(proj_exprs) => proj_exprs
                .as_ref()
                .get(scan_col_idx)
                .and_then(|pe| (pe.expr.as_ref() as &dyn Any).downcast_ref::<Column>())
                .map(Column::index),
        };
        if let Some(idx) = table_col_idx
            && idx < num_file_cols
        {
            if raw_col_needs_full_strings[scan_pos] {
                file_col_needs_full[idx] = true;
            }
            if raw_col_has_length_consumer[scan_pos] {
                file_col_has_consumer[idx] = true;
            }
            if raw_col_needs_byte_len[scan_pos] {
                file_col_needs_byte_len[idx] = true;
            }
            if raw_col_needs_char_len[scan_pos] {
                file_col_needs_char_len[idx] = true;
            }
        }
    }

    let predicate = spec.vortex_source.predicate();
    let mut out = Vec::new();
    for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
        if !matches!(
            field.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
        ) {
            continue;
        }
        if file_col_needs_full[table_col_idx]
            || (file_col_needs_byte_len[table_col_idx] && file_col_needs_char_len[table_col_idx])
        {
            continue;
        }
        let referenced_in_pred =
            predicate.is_some_and(|pred| expr_references_col(pred, table_col_idx, field.name()));
        if referenced_in_pred
            && predicate.is_some_and(|pred| {
                !expr_uses_col_only_for_emptiness_or_nullability(pred, table_col_idx, field.name())
            })
        {
            continue;
        }
        let has_consumer = referenced_in_pred || file_col_has_consumer[table_col_idx];
        if !has_consumer {
            continue;
        }
        let demand = if file_col_needs_char_len[table_col_idx] {
            FrontCodedLengthDemand::CharLengthsAndEmptiness
        } else {
            FrontCodedLengthDemand::ByteLengthsAndEmptiness
        };
        let col_id = field
            .metadata()
            .get(crate::tables::fields::PARQUET_FIELD_ID)
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
        out.push((col_id, demand));
    }
    out
}

/// Converts `lengths` into an `Arc<[u32]>` while pre-admitting the transient
/// copy buffer (`lengths.len() * size_of::<u32>()`) against `reservation` and
/// releasing it once the source vector drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the transient
/// copy peak exceeds the memory pool.
fn into_arc_u32_slice(
    lengths: Vec<u32>,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<Arc<[u32]>> {
    let copy_bytes = lengths.len().saturating_mul(size_of::<u32>());
    reservation.try_grow(copy_bytes)?;
    let arc: Arc<[u32]> = Arc::from(lengths.into_boxed_slice());
    reservation.shrink(copy_bytes.min(reservation.size()));
    Ok(arc)
}

/// Computes per-dictionary-entry native byte lengths (`u32`) and optional
/// validity mask for `values` without decompressing `OnPair` string payloads,
/// charging the retained buffer against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory exceeds
/// `pool`, or [`DataFusionError::External`] if Vortex validity/length execution
/// fails.
fn compute_native_dict_byte_lengths(
    values: &VortexArrayRef,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[shared_byte_lengths]").register(pool);
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fc_lens.byte_lengths()),
            validity: fc_lens.validity().cloned(),
            _reservation: reservation,
        }));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let opt_mask = if mask.all_true() {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let mut lengths = Vec::with_capacity(n);
        for w in flat.offsets.windows(2) {
            let Some(byte_len) = w[1].checked_sub(w[0]) else {
                return Ok(None);
            };
            lengths.push(byte_len);
        }
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            _reservation: reservation,
        }));
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        let n = vbv.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let opt_mask = if mask.all_true() {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let mut lengths = Vec::with_capacity(n);
        for view in vbv.views() {
            lengths.push(view.len());
        }
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            _reservation: reservation,
        }));
    }
    let n = values.len();
    let prim_bytes = n.saturating_mul(size_of::<u64>());
    let len_bytes = n.saturating_mul(size_of::<u32>());
    let mask_bytes = n.div_ceil(8);
    reservation.try_grow(
        prim_bytes
            .saturating_add(len_bytes)
            .saturating_add(mask_bytes),
    )?;
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        return Ok(None);
    };
    let validity = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mask = validity
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut lengths = Vec::with_capacity(n);
    let ok = match prim.ptype() {
        PType::U8 => {
            lengths.extend(prim.as_slice::<u8>().iter().map(|&v| u32::from(v)));
            true
        }
        PType::U16 => {
            lengths.extend(prim.as_slice::<u16>().iter().map(|&v| u32::from(v)));
            true
        }
        PType::U32 => {
            lengths.extend_from_slice(prim.as_slice::<u32>());
            true
        }
        PType::U64 => prim.as_slice::<u64>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        PType::I32 => prim.as_slice::<i32>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        PType::I64 => prim.as_slice::<i64>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        _ => false,
    };
    drop(prim);
    if !ok {
        return Ok(None);
    }
    let retained_mask = if mask.all_true() { 0 } else { mask_bytes };
    let opt_mask = (!mask.all_true()).then_some(mask);
    let retained = len_bytes.saturating_add(retained_mask);
    let release = reservation.size().saturating_sub(retained);
    if release > 0 {
        reservation.shrink(release);
    }
    let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        _reservation: reservation,
    }))
}

/// Computes shared native per-entry UTF-8 character lengths (`u32`) for
/// dictionary `values` (`FlatDict` with ASCII fast path, compressed `OnPair`
/// token lengths, or `VarBinView`) with zero per-row string materialization,
/// charging all retained memory against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory exceeds
/// `pool`, or [`DataFusionError::External`] if Vortex validity or unpacking
/// fails.
fn compute_native_dict_char_lengths(
    values: &VortexArrayRef,
    shared_eval: &SharedDictEvalRegistry,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[shared_char_lengths]").register(pool);
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fc_lens.char_lengths()),
            validity: fc_lens.validity().cloned(),
            _reservation: reservation,
        }));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut lengths = Vec::with_capacity(n);
        if flat.bytes.is_ascii() {
            for (row, w) in flat.offsets.windows(2).enumerate() {
                if !all_valid && !mask.value(row) {
                    lengths.push(0);
                    continue;
                }
                let Some(byte_len) = w[1].checked_sub(w[0]) else {
                    return Ok(None);
                };
                lengths.push(byte_len);
            }
        } else {
            for (row, w) in flat.offsets.windows(2).enumerate() {
                if !all_valid && !mask.value(row) {
                    lengths.push(0);
                    continue;
                }
                let (Ok(start), Ok(end)) = (usize::try_from(w[0]), usize::try_from(w[1])) else {
                    return Ok(None);
                };
                let Some(bytes) = flat.bytes.get(start..end) else {
                    return Ok(None);
                };
                let Ok(clen) = u32::try_from(utf8_char_len(bytes)) else {
                    return Ok(None);
                };
                lengths.push(clen);
            }
        }
        let opt_mask = if all_valid {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            _reservation: reservation,
        }));
    }
    if let Some(view) = shared_eval.get_or_build_onpair_view(values, ctx)? {
        let num_tokens = view.num_tokens();
        let n = view.len();
        let tok_bytes = num_tokens.saturating_mul(size_of::<u32>());
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let all_valid = view.all_valid();
        let mask_bytes = if all_valid { 0 } else { n.div_ceil(8) };
        reservation.try_grow(
            tok_bytes
                .saturating_add(len_bytes)
                .saturating_add(mask_bytes),
        )?;
        let mut token_char_lens = Vec::with_capacity(num_tokens);
        for tid in 0..num_tokens {
            let code = u16::try_from(tid).expect("OnPair token ID fits in u16");
            let tok = view.dict_token(code);
            let clen = if tok.is_ascii() {
                tok.len()
            } else {
                tok.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
            };
            let Ok(clen_u32) = u32::try_from(clen) else {
                return Ok(None);
            };
            token_char_lens.push(clen_u32);
        }
        let mut lengths = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                lengths.push(0);
                continue;
            }
            let mut total = 0u32;
            for &code in view.row_codes(row) {
                total = total.saturating_add(token_char_lens[usize::from(code)]);
            }
            lengths.push(total);
        }
        drop(token_char_lens);
        reservation.shrink(tok_bytes.min(reservation.size()));
        let opt_mask = (!all_valid).then(|| view.validity().clone());
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            _reservation: reservation,
        }));
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        let n = values.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let vbv = if let Some(existing) = values.as_opt::<VarBinView>() {
            existing.into_owned()
        } else {
            values
                .clone()
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut lengths = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !mask.value(row) {
                lengths.push(0);
                continue;
            }
            let Ok(clen) = u32::try_from(utf8_char_len(varbinview_bytes_at(&vbv, row))) else {
                return Ok(None);
            };
            lengths.push(clen);
        }
        let opt_mask = if all_valid {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            _reservation: reservation,
        }));
    }
    Ok(None)
}

/// Materializes a typed `ByteLength`/`BitLength`/`CharLength` primitive array
/// from shared [`CachedDictByteLengths`], charging the output array against
/// `reservation`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// exceeds the memory pool.
fn build_scaled_length_from_cached(
    cached: &CachedDictByteLengths,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength | NativeKernel::CharLength => 1,
        NativeKernel::BitLength => 8,
        _ => return Ok(None),
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let n = cached.lengths.len();
    let out_bytes = n.saturating_mul(out_elem_bytes);
    reservation.try_grow(out_bytes)?;
    let validity = match &cached.validity {
        None => vortex::array::validity::Validity::NonNullable,
        Some(mask) => {
            vortex::array::validity::Validity::from_mask(mask.clone(), Nullability::Nullable)
        }
    };
    let out = build_length_prim_from_iter(
        n,
        cached
            .lengths
            .iter()
            .map(|&v| u64::from(v).checked_mul(mul)),
        validity,
        output_dt,
    )
    .map(vortex::array::IntoArray::into_array);
    if out.is_none() {
        reservation.shrink(out_bytes.min(reservation.size()));
    }
    Ok(out)
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) over a [`VortexColumn::Dict`] using shared
/// native byte lengths from [`SharedDictEvalRegistry::get_or_compute_byte_lengths`],
/// avoiding `OnPair` string decompression and preserving SQL `NULL` semantics.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if code unpacking or byte-length evaluation fails.
fn try_eval_native_emptiness_dict(
    dict: (&DictCodes, &Mask, &VortexArrayRef, usize, usize),
    kernel: NativeKernel,
    shared_eval: &SharedDictEvalRegistry,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let (codes, codes_validity, values, offset, len) = dict;
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let codes_all_valid = codes_validity.all_true();
    // Fast path for all-valid demand-specific front-coded lengths (checked
    // first so length/emptiness-only queries never expand FlatDict) or
    // all-valid RetainedFlatDict using precomputed `empty_code`:
    // - No empty entry -> constant boolean (or direct validity bitmap when codes have nulls).
    // - Unique empty entry (`empty_count == 1` or sorted FlatDict) with
    //   `Some(empty_code)` -> single `code != empty_code` register compare per
    //   row with zero `CachedDictByteLengths` allocation or decoding.
    let fast_empty_info = if let Some(fc_lens) =
        crate::oracle::vortex_scan::extract_front_coded_lengths(values)
        && fc_lens.validity().is_none()
    {
        Some((fc_lens.empty_count() <= 1, fc_lens.empty_code()))
    } else if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        Some((flat.is_sorted, flat.empty_code))
    } else {
        None
    };
    if let Some((unique_empty, maybe_empty_code)) = fast_empty_info {
        if maybe_empty_code.is_none() {
            let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
                .register(&shared_eval.pool);
            if codes_all_valid {
                return Ok(Some((
                    VortexColumn::Constant {
                        scalar: vortex::scalar::Scalar::bool(
                            want_non_empty,
                            Nullability::NonNullable,
                        ),
                        len,
                    },
                    reservation,
                )));
            }
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(out_bytes)?;
            let mut builder = BooleanBuilder::with_capacity(len);
            for r in 0..len {
                if codes_validity.value(offset + r) {
                    builder.append_value(want_non_empty);
                } else {
                    builder.append_null();
                }
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            return Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                reservation,
            )));
        }
        if unique_empty && let Some(empty_code) = maybe_empty_code {
            let empty_idx = empty_code as usize;
            let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
                .register(&shared_eval.pool);
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(out_bytes)?;
            let mut builder = BooleanBuilder::with_capacity(len);
            if codes_all_valid {
                super::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
                    builder.append_value((code != empty_idx) == want_non_empty);
                })?;
            } else {
                super::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
                    if codes_validity.value(offset + r) {
                        builder.append_value((code != empty_idx) == want_non_empty);
                    } else {
                        builder.append_null();
                    }
                })?;
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            return Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                reservation,
            )));
        }
    }
    let Some(cached_lens) = shared_eval.get_or_compute_byte_lengths(values, ctx)? else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
        .register(&shared_eval.pool);
    // 1 bit per row for values + up to 1 bit per row for validity bitmap.
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    reservation.try_grow(out_bytes)?;

    let lengths = cached_lens.lengths.as_ref();
    let dict_val_mask = cached_lens.validity.as_ref();
    let mut builder = BooleanBuilder::with_capacity(len);
    if codes_all_valid && dict_val_mask.is_none() {
        super::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
            builder.append_value((lengths[code] > 0) == want_non_empty);
        })?;
    } else {
        super::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
            let valid = (codes_all_valid || codes_validity.value(offset + r))
                && dict_val_mask.is_none_or(|m| m.value(code));
            if valid {
                builder.append_value((lengths[code] > 0) == want_non_empty);
            } else {
                builder.append_null();
            }
        })?;
    }
    let arr: ArrayRef = Arc::new(builder.finish());
    Ok(Some((
        VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len,
        },
        reservation,
    )))
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) natively on non-dictionary [`VortexColumn`]
/// variants (`OnPair` and Arrow string/binary arrays) without decompressing
/// `OnPair` payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if Vortex execution fails.
fn try_eval_native_emptiness_on_col(
    col: &VortexColumn,
    kernel: NativeKernel,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            let prim_bytes = len.saturating_mul(size_of::<u64>());
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(prim_bytes.saturating_add(out_bytes))?;
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let Ok(applied) = sliced.apply(&byte_length(root())) else {
                return Ok(None);
            };
            let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
                return Ok(None);
            };
            let validity = prim
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let mask = validity
                .execute_mask(*len, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let all_valid = mask.all_true();
            let mut builder = BooleanBuilder::with_capacity(*len);
            macro_rules! push_prim_empty {
                ($slice:expr) => {{
                    for (r, &v) in $slice.iter().enumerate() {
                        if !all_valid && !mask.value(r) {
                            builder.append_null();
                        } else {
                            builder.append_value((v > 0) == want_non_empty);
                        }
                    }
                    true
                }};
            }
            let handled = match prim.ptype() {
                PType::U8 => push_prim_empty!(prim.as_slice::<u8>()),
                PType::U16 => push_prim_empty!(prim.as_slice::<u16>()),
                PType::U32 => push_prim_empty!(prim.as_slice::<u32>()),
                PType::U64 => push_prim_empty!(prim.as_slice::<u64>()),
                PType::I32 => push_prim_empty!(prim.as_slice::<i32>()),
                PType::I64 => push_prim_empty!(prim.as_slice::<i64>()),
                _ => false,
            };
            drop(prim);
            if !handled {
                return Ok(None);
            }
            let release = reservation.size().saturating_sub(out_bytes);
            if release > 0 {
                reservation.shrink(release);
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            let mut builder = BooleanBuilder::with_capacity(*len);
            let end = *offset + *len;
            let matched = if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
                reservation.try_grow(out_bytes)?;
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = ByteView::from(a.views()[i]).length;
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<BinaryViewArray>() {
                reservation.try_grow(out_bytes)?;
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = ByteView::from(a.views()[i]).length;
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else {
                false
            };
            if !matched {
                return Ok(None);
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        _ => Ok(None),
    }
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
        DataType::Float64 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = u32::try_from(x) else {
                    return None;
                };
                v.push(f64::from(n));
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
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

    /// Helper constructing a `FlatDict`-backed Vortex `VarBin` array from UTF-8 slices.
    fn make_flat_dict_array(entries: &[&str], is_sorted: bool) -> VortexArrayRef {
        use crate::storage::file_cache::{
            FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
            varbin_array_from_retained_flat_dict,
        };
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        let mut empty_code = None;
        offsets.push(0u32);
        for (i, s) in entries.iter().enumerate() {
            if s.is_empty() && empty_code.is_none() {
                empty_code = Some(u32::try_from(i).expect("index fits in u32"));
            }
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("bytes fit in u32"));
        }
        let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::<u32>::from(offsets),
                bytes,
                is_sorted,
                empty_code,
                is_binary: false,
            },
            reservation: None,
        }));
        varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable))
    }

    /// Verifies native URL host extraction (`^https?://(?:www\.)?([^/]+)/.*$`)
    /// directly on `FlatDict` (sorted compacted + uncompacted, with and without
    /// embedded newlines) and nullable `VarBinViewArray`, matching canonical
    /// `REGEXP_REPLACE` semantics across `http://`, `https://`, `https://www.`,
    /// `http://www./...` backtracking, non-matching strings, empty strings, and
    /// `NULL`s.
    ///
    /// # Panics
    ///
    /// Panics if any extracted host, null mask, or compaction remap diverges
    /// from expected `REGEXP_REPLACE` output.
    #[test]
    fn native_prefix_delim_flat_dict_and_varbinview_parity() {
        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, true);

        let edge_cases: &[(&str, &str, &str)] = &[
            ("", "", ""),
            (
                "ftp://www.other-scheme.com/path/tail",
                "ftp://www.other-scheme.com/path/tail",
                "ftp://www.other-scheme.com/path/tail",
            ),
            ("http://a.io/p/1", "a.io", "a.io"),
            ("http://a.io/p/2", "a.io", "a.io"),
            (
                "http://host\nwith-nl.com/path/tail",
                "host\nwith-nl.com",
                "host\nwith-nl.com",
            ),
            (
                "http://no-slash.example.com",
                "http://no-slash.example.com",
                "http://no-slash.example.com",
            ),
            ("http://www./backtrack/path", "www.", "www."),
            (
                "http://www.example.com/a/1",
                "example.com",
                "www.example.com",
            ),
            (
                "http://www.example.com/a/2",
                "example.com",
                "www.example.com",
            ),
            (
                "http://www.nl-tail.com/seg1\nseg2",
                "http://www.nl-tail.com/seg1\nseg2",
                "http://www.nl-tail.com/seg1\nseg2",
            ),
            (
                "http:///empty-host/tail",
                "http:///empty-host/tail",
                "http:///empty-host/tail",
            ),
            (
                "https://sub.domain.org/r/1",
                "sub.domain.org",
                "sub.domain.org",
            ),
            (
                "https://www.alpha.test/page/001",
                "alpha.test",
                "www.alpha.test",
            ),
            (
                "https://www.alpha.test/page/002",
                "alpha.test",
                "www.alpha.test",
            ),
        ];

        // Build >= MIN_COMPACT_DICT_LEN sorted entries so both compacted and
        // uncompacted prefix-memoized paths are exercised on FlatDict.
        let mut owned: Vec<(String, String, String)> = edge_cases
            .iter()
            .map(|&(i, s, ns)| (i.to_owned(), s.to_owned(), ns.to_owned()))
            .collect();
        for host_idx in 0..8 {
            for page in 0..40 {
                let url = format!(
                    "https://www.sorted-{host_idx:02}.example.org/articles/{page:04}/detail"
                );
                owned.push((
                    url,
                    format!("sorted-{host_idx:02}.example.org"),
                    format!("www.sorted-{host_idx:02}.example.org"),
                ));
            }
        }
        owned.sort_by(|a, b| a.0.cmp(&b.0));

        let refs: Vec<&str> = owned.iter().map(|(u, _, _)| u.as_str()).collect();
        let flat_arr = make_flat_dict_array(&refs, true);
        let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat_arr)
            .expect("FlatDict extracts cleanly");

        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let mut reservation =
            MemoryConsumer::new("VortexAggregateExec[prefix_delim_flat_test]").register(&pool);

        for strip_www in [true, false] {
            for compact in [false, true] {
                let res = eval_native_prefix_delim_flat(
                    retained.flat(),
                    PrefixDelimPattern { strip_www },
                    &output_field,
                    compact,
                    &mut reservation,
                )
                .expect("flat prefix delim eval");
                let CachedEvalResult::Values { values, compacted } = res else {
                    panic!("expected Values result");
                };
                if compact {
                    let comp = compacted.expect("low-cardinality sorted FlatDict must compact");
                    let unique_vbv = comp
                        .unique_values
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("unique VarBinViewArray");
                    for (row, (_, exp_strip, exp_no_strip)) in owned.iter().enumerate() {
                        let expected = if strip_www { exp_strip } else { exp_no_strip };
                        let cid = comp.remap[row];
                        assert_ne!(cid, COMPACT_NULL_ID);
                        assert_eq!(
                            varbinview_bytes_at(&unique_vbv, cid as usize),
                            expected.as_bytes(),
                            "FlatDict compacted mismatch at row {row} (strip_www={strip_www})"
                        );
                    }
                } else {
                    assert!(compacted.is_none());
                    let out_vbv = values
                        .execute::<VarBinViewArray>(&mut ctx)
                        .expect("out VarBinViewArray");
                    for (row, (_, exp_strip, exp_no_strip)) in owned.iter().enumerate() {
                        let expected = if strip_www { exp_strip } else { exp_no_strip };
                        assert_eq!(
                            varbinview_bytes_at(&out_vbv, row),
                            expected.as_bytes(),
                            "FlatDict uncompacted mismatch at row {row} (strip_www={strip_www})"
                        );
                    }
                }
            }
        }

        // Also test a pure newline-free FlatDict (hits the zero-tail-scan path).
        let no_nl_owned: Vec<(String, String)> = owned
            .iter()
            .filter(|(u, _, _)| !u.contains('\n'))
            .map(|(u, s, _)| (u.clone(), s.clone()))
            .collect();
        let no_nl_refs: Vec<&str> = no_nl_owned.iter().map(|(u, _)| u.as_str()).collect();
        let no_nl_arr = make_flat_dict_array(&no_nl_refs, true);
        let no_nl_ret = crate::storage::file_cache::extract_retained_flat_dict(&no_nl_arr)
            .expect("no-nl FlatDict");
        let CachedEvalResult::Values {
            compacted: Some(comp),
            ..
        } = eval_native_prefix_delim_flat(
            no_nl_ret.flat(),
            PrefixDelimPattern { strip_www: true },
            &output_field,
            true,
            &mut reservation,
        )
        .expect("no-nl eval")
        else {
            panic!("expected compacted result for no-nl FlatDict");
        };
        let unique_vbv = comp
            .unique_values
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("unique vbv");
        for (row, (_, expected)) in no_nl_owned.iter().enumerate() {
            assert_eq!(
                varbinview_bytes_at(&unique_vbv, comp.remap[row] as usize),
                expected.as_bytes(),
                "no-nl FlatDict mismatch at row {row}"
            );
        }

        // Test nullable VarBinViewArray (with NULLs interleaved among sorted runs).
        let mut vbv_inputs: Vec<Option<&str>> = Vec::new();
        let mut vbv_expected: Vec<Option<&str>> = Vec::new();
        for (idx, (u, exp_strip, _)) in owned.iter().enumerate() {
            if idx % 19 == 0 {
                vbv_inputs.push(None);
                vbv_expected.push(None);
            }
            vbv_inputs.push(Some(u.as_str()));
            vbv_expected.push(Some(exp_strip.as_str()));
        }
        let vbv_arr = VarBinViewArray::from_iter_nullable_str(vbv_inputs.iter().copied());
        for compact in [false, true] {
            let res = eval_native_prefix_delim_varbinview(
                &vbv_arr,
                PrefixDelimPattern { strip_www: true },
                &output_field,
                compact,
                &mut reservation,
                &mut ctx,
            )
            .expect("VarBinView eval");
            let CachedEvalResult::Values { values, compacted } = res else {
                panic!("expected Values result");
            };
            if compact {
                let comp = compacted.expect("nullable VarBinView must compact");
                let unique_vbv = comp
                    .unique_values
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("unique vbv");
                for (row, exp) in vbv_expected.iter().enumerate() {
                    let cid = comp.remap[row];
                    match exp {
                        None => assert_eq!(cid, COMPACT_NULL_ID, "row {row} must be NULL"),
                        Some(s) => {
                            assert_ne!(cid, COMPACT_NULL_ID, "row {row} must be valid");
                            assert_eq!(
                                varbinview_bytes_at(&unique_vbv, cid as usize),
                                s.as_bytes(),
                                "VarBinView compacted mismatch at row {row}"
                            );
                        }
                    }
                }
            } else {
                let out_vbv = values
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("out vbv");
                let mask = out_vbv
                    .validity()
                    .expect("validity")
                    .execute_mask(out_vbv.len(), &mut ctx)
                    .expect("mask");
                for (row, exp) in vbv_expected.iter().enumerate() {
                    match exp {
                        None => assert!(!mask.value(row), "row {row} must be NULL"),
                        Some(s) => {
                            assert!(mask.value(row), "row {row} must be valid");
                            assert_eq!(
                                varbinview_bytes_at(&out_vbv, row),
                                s.as_bytes(),
                                "VarBinView uncompacted mismatch at row {row}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Verifies native SQL `length()` / `character_length()` detection and
    /// evaluation across ASCII and multi-byte UTF-8 strings on `FlatDict`
    /// (both pure-ASCII and mixed UTF-8), nullable `VarBinViewArray`, and
    /// compressed `OnPair`, proving exact character count (not byte count).
    ///
    /// # Panics
    ///
    /// Panics if kernel detection or any computed character length diverges
    /// from `str::chars().count()`.
    #[test]
    fn native_char_length_ascii_and_multibyte_utf8() {
        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let shared_eval = SharedDictEvalRegistry::new(&pool);

        // Verify detect_native_kernel recognizes DataFusion's `character_length`
        // (SQL `length(...)` / `char_length(...)` / `character_length(...)`).
        let df_ctx = datafusion::prelude::SessionContext::new();
        let str_field = Arc::new(arrow::datatypes::Field::new("s", DataType::Utf8, true));
        let input_schema = single_col_schema(&str_field);
        for fn_name in ["character_length", "char_length", "length"] {
            if let Some(udf) = df_ctx.state().scalar_functions().get(fn_name).cloned() {
                let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
                    fn_name,
                    udf,
                    vec![Arc::new(Column::new("s", 0))],
                    Arc::new(arrow::datatypes::Field::new("l", DataType::Int32, true)),
                    datafusion::config::ConfigOptions::default().into(),
                ));
                assert_eq!(
                    detect_native_kernel(&expr, &input_schema),
                    Some(NativeKernel::CharLength),
                    "expected CharLength kernel for {fn_name}"
                );
            }
        }

        // 1. Pure-ASCII FlatDict fast path.
        let mut reservation = shared_eval.new_eval_scratch_reservation();
        let ascii_inputs = ["", "a", "http://example.com/path", "https://www.wyrd.dev/"];
        let ascii_flat = make_flat_dict_array(&ascii_inputs, true);
        let ascii_out = try_eval_native_char_length(
            &ascii_flat,
            &DataType::Int32,
            &shared_eval,
            &mut reservation,
            &mut ctx,
        )
        .expect("ascii char_length")
        .expect("handled natively");
        let ascii_prim = ascii_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("PrimitiveArray");
        let expected_ascii: Vec<i32> = ascii_inputs
            .iter()
            .map(|s| i32::try_from(s.chars().count()).expect("fits i32"))
            .collect();
        assert_eq!(ascii_prim.as_slice::<i32>(), expected_ascii.as_slice());

        // 2. Mixed ASCII + multi-byte UTF-8 (2-byte, 3-byte, 4-byte code points)
        //    across FlatDict, OnPair, and nullable VarBinViewArray.
        let utf8_inputs = [
            "",
            "ascii-only",
            "café",                          // 4 chars, 5 bytes
            "日本語",                        // 3 chars, 9 bytes
            "🚀🎉",                          // 2 chars, 8 bytes
            "https://пример.рф/путь?q=тест", // 29 chars, 45 bytes
        ];
        let expected_utf8: Vec<i32> = utf8_inputs
            .iter()
            .map(|s| i32::try_from(s.chars().count()).expect("fits i32"))
            .collect();
        // Sanity check that our test strings actually have byte_len != char_len.
        assert_ne!(utf8_inputs[2].len(), utf8_inputs[2].chars().count());
        assert_ne!(utf8_inputs[3].len(), utf8_inputs[3].chars().count());
        assert_ne!(utf8_inputs[4].len(), utf8_inputs[4].chars().count());
        assert_ne!(utf8_inputs[5].len(), utf8_inputs[5].chars().count());

        // 2a. FlatDict
        let utf8_flat = make_flat_dict_array(&utf8_inputs, false);
        let flat_out = try_eval_native_char_length(
            &utf8_flat,
            &DataType::Int32,
            &shared_eval,
            &mut reservation,
            &mut ctx,
        )
        .expect("utf8 flat char_length")
        .expect("handled natively");
        let flat_prim = flat_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("PrimitiveArray");
        assert_eq!(flat_prim.as_slice::<i32>(), expected_utf8.as_slice());

        // 2b. Compressed OnPair (with repeated strings to force multi-byte token splits)
        let mut onpair_corpus: Vec<&str> = utf8_inputs.to_vec();
        for _ in 0..32 {
            onpair_corpus.extend_from_slice(&utf8_inputs);
        }
        let onpair_src = VarBinViewArray::from_iter_str(onpair_corpus.iter().copied()).into_array();
        let onpair_arr =
            vortex_onpair::onpair_compress(&onpair_src, vortex_onpair::Config::default(), &mut ctx)
                .expect("onpair compress");
        let onpair_out = try_eval_native_char_length(
            &onpair_arr,
            &DataType::Int32,
            &shared_eval,
            &mut reservation,
            &mut ctx,
        )
        .expect("onpair char_length")
        .expect("handled natively");
        let onpair_prim = onpair_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("PrimitiveArray");
        assert_eq!(
            &onpair_prim.as_slice::<i32>()[..utf8_inputs.len()],
            expected_utf8.as_slice()
        );

        // 2c. Nullable VarBinViewArray (Int64 output type)
        let nullable_inputs = [
            Some("café"),
            None,
            Some("日本語"),
            Some(""),
            Some("🚀🎉"),
            None,
        ];
        let vbv_arr = VarBinViewArray::from_iter_nullable_str(nullable_inputs).into_array();
        let vbv_out = try_eval_native_char_length(
            &vbv_arr,
            &DataType::Int64,
            &shared_eval,
            &mut reservation,
            &mut ctx,
        )
        .expect("vbv char_length")
        .expect("handled natively");
        let vbv_prim = vbv_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("PrimitiveArray");
        let vbv_mask = vbv_prim
            .validity()
            .expect("validity")
            .execute_mask(vbv_prim.len(), &mut ctx)
            .expect("mask");
        let vbv_slice = vbv_prim.as_slice::<i64>();
        for (i, inp) in nullable_inputs.iter().enumerate() {
            match inp {
                None => assert!(!vbv_mask.value(i), "row {i} must be NULL"),
                Some(s) => {
                    assert!(vbv_mask.value(i), "row {i} must be valid");
                    assert_eq!(
                        vbv_slice[i],
                        i64::try_from(s.chars().count()).expect("fits i64"),
                        "VarBinView char_length mismatch at row {i}"
                    );
                }
            }
        }
    }

    /// Verifies that native host extraction (`PrefixDelimExtract` on `FlatDict`
    /// and `VarBinViewArray`) and native `CharLength` pre-reserve scratch and
    /// output capacity on the query [`MemoryPool`] before allocating, returning
    /// [`DataFusionError::ResourcesExhausted`] cleanly under a tight pool with
    /// zero leaked reservation.
    ///
    /// # Panics
    ///
    /// Panics if a tight memory pool fails to reject oversized scratch or
    /// leaves residual reserved bytes after rejection.
    #[test]
    fn tight_memory_pool_returns_resources_exhausted_before_oversized_scratch() {
        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let output_field = arrow::datatypes::Field::new("host", DataType::Utf8, true);

        let urls: Vec<String> = (0..1024)
            .map(|i| {
                format!(
                    "https://www.host-{:02}.example.org/articles/{i:04}/detail",
                    i % 16
                )
            })
            .collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let flat_arr = make_flat_dict_array(&refs, true);
        let retained = crate::storage::file_cache::extract_retained_flat_dict(&flat_arr)
            .expect("FlatDict extracts");
        let vbv_arr = VarBinViewArray::from_iter_str(refs.iter().copied());
        let vbv_vortex = vbv_arr.clone().into_array();

        // Tight 512-byte pool: far smaller than 1024-entry compaction scratch
        // (~25 KiB) or 1024-entry CharLength buffer (~12 KiB).
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(512),
        );
        let tight_registry = SharedDictEvalRegistry::new(&tight_pool);

        // 1. Compacted FlatDict host extraction via `get_or_eval` must fail with
        //    ResourcesExhausted BEFORE allocating scratch/remap/table.
        let err_flat = tight_registry
            .get_or_eval(&flat_arr, 0, |res| {
                eval_native_prefix_delim_flat(
                    retained.flat(),
                    PrefixDelimPattern { strip_www: true },
                    &output_field,
                    true,
                    res,
                )
                .map(Some)
            })
            .err()
            .expect("tight pool must reject FlatDict host extraction");
        assert!(
            matches!(err_flat, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err_flat:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "pool must have zero leaked bytes after FlatDict host extraction OOM"
        );

        // 2. Uncompacted VarBinView host extraction must also fail with ResourcesExhausted.
        let err_vbv = tight_registry
            .get_or_eval(&vbv_vortex, 0, |res| {
                eval_native_prefix_delim_varbinview(
                    &vbv_arr,
                    PrefixDelimPattern { strip_www: true },
                    &output_field,
                    false,
                    res,
                    &mut ctx,
                )
                .map(Some)
            })
            .err()
            .expect("tight pool must reject VarBinView host extraction");
        assert!(
            matches!(err_vbv, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err_vbv:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "pool must have zero leaked bytes after VarBinView host extraction OOM"
        );

        // 3. Native CharLength on FlatDict and VarBinView must fail with ResourcesExhausted.
        let err_len_flat = tight_registry
            .get_or_eval(&flat_arr, 1, |res| {
                try_eval_native_char_length(
                    &flat_arr,
                    &DataType::Int32,
                    &tight_registry,
                    res,
                    &mut ctx,
                )
                .map(|o| {
                    o.map(|values| CachedEvalResult::Values {
                        values,
                        compacted: None,
                    })
                })
            })
            .err()
            .expect("tight pool must reject FlatDict CharLength");
        assert!(
            matches!(err_len_flat, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err_len_flat:?}"
        );
        assert_eq!(tight_pool.reserved(), 0);

        let err_len_vbv = tight_registry
            .get_or_eval(&vbv_vortex, 1, |res| {
                try_eval_native_char_length(
                    &vbv_vortex,
                    &DataType::Int32,
                    &tight_registry,
                    res,
                    &mut ctx,
                )
                .map(|o| {
                    o.map(|values| CachedEvalResult::Values {
                        values,
                        compacted: None,
                    })
                })
            })
            .err()
            .expect("tight pool must reject VarBinView CharLength");
        assert!(
            matches!(err_len_vbv, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err_len_vbv:?}"
        );
        assert_eq!(tight_pool.reserved(), 0);
        assert_eq!(tight_registry.entry_count(), 0);
        assert_eq!(tight_registry.reserved_bytes(), 0);
    }

    /// Verifies zero-copy `octet_length` / `bit_length` fast paths on `FlatDict`,
    /// nullable Vortex `VarBinView`, compressed `OnPair`, and sliced Arrow
    /// `StringViewArray` / `BinaryViewArray` / `StringArray` covering ASCII,
    /// multi-byte UTF-8, empty strings, and `NULL`s with exact byte lengths and
    /// `VortexColumn::Primitive` output (never `ArrowFallback`).
    ///
    /// # Panics
    ///
    /// Panics if any length, nullability, output column variant, or memory
    /// reservation diverges from expected.
    #[test]
    fn flat_dict_varbinview_and_arrow_octet_length_fast_paths() {
        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());

        // 1. FlatDict (non-null): ASCII, multi-byte UTF-8, empty string, long URL.
        let flat_inputs = [
            "",
            "a",
            "https://example.com/path?x=1&y=2",
            "caf\u{00e9}",               // 5 bytes, 4 chars
            "\u{1f680}\u{4e2d}\u{6587}", // 4 + 3 + 3 = 10 bytes, 3 chars
            "https://www.wyrd.dev/very/long/url/exceeding/twelve/inline/bytes/1234567890",
        ];
        let flat_arr = make_flat_dict_array(&flat_inputs, false);
        assert!(
            crate::storage::file_cache::extract_retained_flat_dict(&flat_arr).is_some(),
            "FlatDict test array must preserve zero-copy RetainedFlatDict"
        );
        let mut res_flat = MemoryConsumer::new("flat_octet_len").register(&pool);
        let flat_out = try_eval_native_byte_length(
            &flat_arr,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &mut res_flat,
            &mut ctx,
        )
        .expect("FlatDict octet_length eval")
        .expect("FlatDict octet_length must return Some");
        let flat_prim = flat_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("FlatDict output primitive");
        let expected_flat: Vec<i32> = flat_inputs
            .iter()
            .map(|s| i32::try_from(s.len()).expect("len fits i32"))
            .collect();
        assert_eq!(flat_prim.as_slice::<i32>(), expected_flat.as_slice());
        drop(res_flat);

        // 2. Nullable Vortex VarBinViewArray (`octet_length` -> Int32, `bit_length` -> Int64).
        let nullable_inputs: &[Option<&str>] = &[
            Some(""),
            None,
            Some("hello"),
            Some("caf\u{00e9}"),
            None,
            Some("\u{1f680}\u{4e2d}\u{6587}"),
            Some("https://example.org/over-twelve-bytes-view-payload"),
        ];
        let vbv_arr =
            VarBinViewArray::from_iter_nullable_str(nullable_inputs.iter().copied()).into_array();
        let mut res_vbv = MemoryConsumer::new("vbv_octet_len").register(&pool);
        let vbv_out = try_eval_native_byte_length(
            &vbv_arr,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &mut res_vbv,
            &mut ctx,
        )
        .expect("VarBinView octet_length eval")
        .expect("VarBinView octet_length must return Some");
        let vbv_prim = vbv_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("VarBinView output primitive");
        let vbv_mask = vbv_prim
            .validity()
            .expect("validity")
            .execute_mask(nullable_inputs.len(), &mut ctx)
            .expect("mask");
        for (i, exp) in nullable_inputs.iter().enumerate() {
            match exp {
                None => assert!(!vbv_mask.value(i), "row {i} must be null"),
                Some(s) => {
                    assert!(vbv_mask.value(i), "row {i} must be valid");
                    assert_eq!(
                        vbv_prim.as_slice::<i32>()[i],
                        i32::try_from(s.len()).expect("fits i32"),
                        "VarBinView octet_length mismatch at row {i}"
                    );
                }
            }
        }
        drop(res_vbv);

        let mut res_bits = MemoryConsumer::new("vbv_bit_len").register(&pool);
        let bits_out = try_eval_native_byte_length(
            &vbv_arr,
            NativeKernel::BitLength,
            &DataType::Int64,
            &mut res_bits,
            &mut ctx,
        )
        .expect("VarBinView bit_length eval")
        .expect("VarBinView bit_length must return Some");
        let bits_prim = bits_out
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("bit_length output primitive");
        for (i, exp) in nullable_inputs.iter().enumerate() {
            if let Some(s) = exp {
                assert_eq!(
                    bits_prim.as_slice::<i64>()[i],
                    i64::try_from(s.len() * 8).expect("fits i64"),
                    "VarBinView bit_length mismatch at row {i}"
                );
            }
        }
        drop(res_bits);

        // 3. Non-Dict sliced ArrowFallback (StringViewArray, BinaryViewArray, StringArray)
        //    must produce `VortexColumn::Primitive` directly with zero string copies.
        let arrow_sv: ArrayRef = Arc::new(StringViewArray::from(nullable_inputs.to_vec()));
        let arrow_bv: ArrayRef = Arc::new(BinaryViewArray::from(
            nullable_inputs
                .iter()
                .map(|o| o.map(str::as_bytes))
                .collect::<Vec<_>>(),
        ));
        let arrow_utf8: ArrayRef = Arc::new(StringArray::from(nullable_inputs.to_vec()));
        let slice_off = 1usize;
        let slice_len = nullable_inputs.len() - 2;
        for (label, arr) in [
            ("StringViewArray", arrow_sv),
            ("BinaryViewArray", arrow_bv),
            ("StringArray", arrow_utf8),
        ] {
            let col = VortexColumn::ArrowFallback {
                array: arr,
                offset: slice_off,
                len: slice_len,
            };
            let (out_col, out_res) = try_eval_native_length_on_col(
                &col,
                NativeKernel::ByteLength,
                &DataType::Int32,
                &pool,
                &mut ctx,
            )
            .expect("arrow length eval")
            .expect("arrow length must take native Primitive fast path");
            assert_eq!(
                out_res.size(),
                slice_len * size_of::<i32>() + slice_len.div_ceil(8),
                "{label}: reservation must retain output + validity bytes while live"
            );
            assert_eq!(pool.reserved(), out_res.size());
            let VortexColumn::Primitive {
                array: prim,
                validity,
                offset,
                len,
            } = out_col
            else {
                panic!("{label}: expected VortexColumn::Primitive, got non-Primitive");
            };
            assert_eq!(offset, 0);
            assert_eq!(len, slice_len);
            for i in 0..slice_len {
                match nullable_inputs[slice_off + i] {
                    None => assert!(!validity.value(i), "{label} row {i} must be null"),
                    Some(s) => {
                        assert!(validity.value(i), "{label} row {i} must be valid");
                        assert_eq!(
                            prim.as_slice::<i32>()[i],
                            i32::try_from(s.len()).expect("fits i32"),
                            "{label} octet_length mismatch at row {i}"
                        );
                    }
                }
            }
            drop(out_res);
            assert_eq!(pool.reserved(), 0);
        }

        // 4. Non-Dict compressed VortexColumn::OnPair must evaluate via native
        //    byte_length into VortexColumn::Primitive without decompressing strings,
        //    shrinking off temporary scratch and retaining only output bytes while live.
        let mut onpair_rows: Vec<String> = flat_inputs.iter().map(|&s| s.to_owned()).collect();
        for i in 0..32 {
            onpair_rows.push(format!(
                "https://www.example-{:02}.org/path/{i}/item",
                i % 4
            ));
        }
        let onpair_vbv =
            VarBinViewArray::from_iter_str(onpair_rows.iter().map(String::as_str)).into_array();
        let onpair_arr =
            vortex_onpair::onpair_compress(&onpair_vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("onpair compress");
        let onpair_col = VortexColumn::OnPair {
            array: onpair_arr,
            offset: 2,
            len: 10,
        };
        let (onpair_out, onpair_res) = try_eval_native_length_on_col(
            &onpair_col,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &pool,
            &mut ctx,
        )
        .expect("onpair byte_length")
        .expect("onpair byte_length must return Some");
        assert_eq!(
            onpair_res.size(),
            10 * size_of::<i32>(),
            "OnPair reservation must shrink scratch and retain only output bytes"
        );
        assert_eq!(pool.reserved(), onpair_res.size());
        let VortexColumn::Primitive {
            array: prim,
            validity,
            offset,
            len,
        } = onpair_out
        else {
            panic!("OnPair: expected VortexColumn::Primitive");
        };
        assert_eq!(offset, 0);
        assert_eq!(len, 10);
        assert!(validity.all_true());
        for i in 0..10 {
            assert_eq!(
                prim.as_slice::<i32>()[i],
                i32::try_from(onpair_rows[2 + i].len()).expect("fits i32"),
                "OnPair octet_length mismatch at row {i}"
            );
        }
        drop(onpair_res);

        // 5. Tight MemoryPool admission: non-Dict ArrowFallback and OnPair must
        //    fail with ResourcesExhausted before allocating and release cleanly.
        let tight_pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8));
        let tight_arrow_col = VortexColumn::ArrowFallback {
            array: Arc::new(StringViewArray::from(nullable_inputs.to_vec())),
            offset: 0,
            len: nullable_inputs.len(),
        };
        let err_arrow = try_eval_native_length_on_col(
            &tight_arrow_col,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &tight_pool,
            &mut ctx,
        )
        .err()
        .expect("tight pool must reject ArrowFallback length");
        assert!(matches!(err_arrow, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tight_pool.reserved(), 0);

        let err_onpair = try_eval_native_length_on_col(
            &onpair_col,
            NativeKernel::ByteLength,
            &DataType::Int32,
            &tight_pool,
            &mut ctx,
        )
        .err()
        .expect("tight pool must reject OnPair length");
        assert!(matches!(err_onpair, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tight_pool.reserved(), 0);

        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn shared_dict_eval_registry_waiter_wakes_on_cancellation() {
        use std::sync::Barrier;
        use std::time::{Duration, Instant};

        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let cancel = CancellationToken::new();
        let registry =
            Arc::new(SharedDictEvalRegistry::new(&pool).with_cancellation(cancel.clone()));
        let dict_vals = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();

        let leader_entered = Arc::new(Barrier::new(2));
        let release_leader = Arc::new(Barrier::new(2));

        let reg_leader = Arc::clone(&registry);
        let vals_leader = dict_vals.clone();
        let entered_leader = Arc::clone(&leader_entered);
        let release_leader_clone = Arc::clone(&release_leader);
        let leader = std::thread::spawn(move || {
            reg_leader.get_or_eval(&vals_leader, 0, |_| {
                entered_leader.wait();
                release_leader_clone.wait();
                Ok(None)
            })
        });

        leader_entered.wait();

        let reg_waiter = Arc::clone(&registry);
        let vals_waiter = dict_vals.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            reg_waiter.get_or_eval(&vals_waiter, 0, |_| {
                panic!("cancelled waiter must not become leader")
            })
        });

        registry.wait_until_waiters(1);
        cancel.cancel();

        let waiter_err = waiter
            .join()
            .expect("waiter thread panicked")
            .err()
            .expect("waiter must fail on cancellation");
        assert!(
            waiter_err.to_string().contains("cancelled"),
            "unexpected waiter error: {waiter_err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "waiter did not wake promptly on cancellation"
        );

        release_leader.wait();
        assert!(
            leader
                .join()
                .expect("leader thread panicked")
                .expect("leader ok")
                .is_none()
        );
    }
}
