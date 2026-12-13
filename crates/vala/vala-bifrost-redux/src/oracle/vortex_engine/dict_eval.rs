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
//!   - For uncached generic expressions, compare cumulative row-wise input
//!     and output bytes with the cost of retaining dictionary results.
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

use arrow::array::{
    Array as _, ArrayRef, BinaryArray, BinaryViewArray, BooleanBuilder, ByteView, LargeBinaryArray,
    LargeStringArray, StringArray, StringViewArray, new_null_array,
};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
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
use crate::oracle::memory::{
    estimate_flat_tag_table_bytes, flat_tag_table_next_growth_peak, vec_growth_bytes_for,
};
use crate::storage::DecodedOnPairCache;

pub mod cache;
pub mod compact;
pub use cache::{CacheMap, CachedEvalResult, ChargedDictResult};
use cache::{
    estimate_arrow_output_bytes, estimate_scalar_array_bytes, eval_var_width_expr_chunked,
};
pub mod length;

#[cfg(test)]
pub(crate) use compact::eval_native_prefix_delim_with_stats;
pub(crate) use compact::extract_prefix_delim_bytes;
use compact::{
    eval_native_prefix_delim_flat, eval_native_prefix_delim_inner,
    eval_native_prefix_delim_varbinview, try_compact_str_values,
};
use length::{
    build_scaled_length_from_cached, compute_native_dict_byte_lengths,
    compute_native_dict_char_lengths, try_eval_native_byte_length, try_eval_native_char_length,
    try_eval_native_emptiness_dict, try_eval_native_emptiness_on_col,
    try_eval_native_length_on_col, try_eval_native_timestamp_part,
    try_eval_native_timestamp_part_packed,
};
pub(crate) use length::{length_and_emptiness_only_col_ids, utf8_char_len};

/// Sentinel compacted dictionary ID representing a SQL `NULL` value.
pub const COMPACT_NULL_ID: u32 = u32::MAX;

/// Deduplicated representation of a dictionary-lifted GROUP BY key column.
///
/// When remapping saves descriptor bytes, maps each raw code to a unique ID in
/// `0..unique_values.len()` or [`COMPACT_NULL_ID`] for `NULL`.
#[derive(Clone)]
pub struct CompactedDict {
    /// Raw code -> compacted unique index (`0..unique_values.len()`) or [`COMPACT_NULL_ID`].
    pub remap: Arc<Vec<u32>>,
    /// Deduplicated non-null dictionary values.
    pub unique_values: VortexArrayRef,
}

/// Computes the buffer byte footprint of `array` without heap-allocating
/// Vortex's generic `depth_first_traversal()` and `buffers()` vectors for
/// common dictionary value encodings (`VarBinView` and `Primitive`).
fn array_nbytes(array: &VortexArrayRef) -> usize {
    if let Some(vbv) = array.as_opt::<VarBinView>() {
        let views_bytes = vbv.views().len().saturating_mul(size_of::<u128>());
        let payload_bytes = vbv
            .data_buffers()
            .iter()
            .map(vortex::array::buffer::BufferHandle::len)
            .fold(0usize, usize::saturating_add);
        let validity_bytes = match vbv.validity() {
            Ok(vortex::array::validity::Validity::Array(a)) => {
                usize::try_from(a.nbytes()).unwrap_or(usize::MAX)
            }
            _ => 0,
        };
        return views_bytes
            .saturating_add(payload_bytes)
            .saturating_add(validity_bytes);
    }
    if let Some(prim) = array.as_opt::<vortex::array::arrays::Primitive>() {
        let data_bytes = prim.len().saturating_mul(prim.ptype().byte_width());
        let validity_bytes = match prim.validity() {
            Ok(vortex::array::validity::Validity::Array(a)) => {
                usize::try_from(a.nbytes()).unwrap_or(usize::MAX)
            }
            _ => 0,
        };
        return data_bytes.saturating_add(validity_bytes);
    }
    usize::try_from(array.nbytes()).unwrap_or(usize::MAX)
}

impl CompactedDict {
    /// Estimates heap bytes retained by the remap table and compacted values array.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.remap
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(array_nbytes(&self.unique_values))
    }
}

/// Anchored URL-host `regexp_replace` pattern evaluated directly over
/// compressed `OnPair` dictionaries via prefix-only token expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixDelimPattern {
    /// When `true`, strips an optional leading `"www."` prefix from the host
    /// (`^https?://(?:www\.)?([^/]+)/.*$`), backtracking to keep `"www."` when
    /// it is the entire host (`http://www./...`).
    pub strip_www: bool,
}

/// UTC time-of-day component extracted natively from Unix epoch seconds via
/// exact Euclidean arithmetic (valid for both positive and negative timestamps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimePart {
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
pub enum NativeKernel {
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
    /// automatic dictionary compaction when it saves bytes).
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

/// Identity of a live dictionary allocation and its computed expression.
/// The registry retains the source for as long as the identity is indexed.
type DictEvalKey = (usize, usize);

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
    reservation: MemoryReservation,
}

impl CachedDictByteLengths {
    /// Account for the shared handle before publishing native lengths.
    ///
    /// # Errors
    ///
    /// Propagates unexpected pool failures. Refusal skips this optional table.
    fn into_shared(self) -> DataFusionResult<Option<Arc<Self>>> {
        let bytes = size_of::<Self>() + 2 * size_of::<usize>();
        Ok(optional_cache(self.reservation.try_grow(bytes))?.map(|()| Arc::new(self)))
    }

    /// Returns the shared per-entry length slice (for unit tests).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn lengths(&self) -> &Arc<[u32]> {
        &self.lengths
    }
}

/// Refused optional metadata leaves the caller free to use its uncached path.
///
/// # Errors
///
/// Propagates every failure other than a pool refusal.
pub(crate) fn optional_cache<T>(admission: DataFusionResult<T>) -> DataFusionResult<Option<T>> {
    match admission {
        Ok(value) => Ok(Some(value)),
        Err(DataFusionError::ResourcesExhausted(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Fast-path check avoiding `DataFusionError::ResourcesExhausted(format!(...))`
/// heap allocations on expected optional-cache refusals when a finite pool
/// already lacks headroom for `delta` bytes.
#[inline]
fn pool_can_fit(pool: &Arc<dyn MemoryPool>, delta: usize) -> bool {
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => pool.reserved().saturating_add(delta) <= limit,
        _ => true,
    }
}

/// Peers retain the single-flight allocation and its charge until the last
/// waiter has observed completion, even after the registry removes the key.
pub(crate) struct DictFlight {
    /// Original blocking-work gate with cancellation-aware waits.
    pub(crate) completion: crate::storage::SingleFlightGate,
    /// Query charge covering the shared gate and its reference counts.
    _charge: MemoryReservation,
}

impl DictFlight {
    /// Bytes charged for the shared gate allocation and its `Arc` counters.
    const CHARGE_BYTES: usize = size_of::<Self>() + 2 * size_of::<usize>();

    /// Admit the shared gate before creating the allocation.
    ///
    /// # Errors
    ///
    /// Returns the query pool refusal when the gate cannot fit.
    pub(crate) fn new(slots: &MemoryReservation) -> DataFusionResult<Arc<Self>> {
        let charge = slots.new_empty();
        charge.try_grow(Self::CHARGE_BYTES)?;
        Ok(Arc::new(Self {
            completion: crate::storage::SingleFlightGate::new(),
            _charge: charge,
        }))
    }
}

/// One retained source owns the pointer identity shared by every expression
/// and native view. Its backing bytes are admitted once per registry.
struct CachedSource {
    /// Pin the allocation so its address cannot be reused.
    values: VortexArrayRef,
    /// Unpacked compressed dictionary, shared by prefix and lazy comparisons.
    onpair: Option<Arc<CompressedOnPairDict>>,
    /// Shared per-entry byte lengths.
    bytes: Option<Arc<CachedDictByteLengths>>,
    /// Shared per-entry character lengths.
    chars: Option<Arc<CachedDictByteLengths>>,
}

/// Native per-dictionary length table kind for single-flight coordination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LengthKind {
    /// UTF-8 byte lengths (`octet_length` / `bit_length` / emptiness).
    Bytes,
    /// UTF-8 character lengths (`char_length` / `character_length`).
    Chars,
}

/// Interior mutable state of [`SharedDictEvalRegistry`].
struct DictEvalRegistryState {
    /// Each shared result owns the reservation acquired by the evaluator.
    entries: CacheMap<DictEvalKey, Arc<ChargedDictResult>>,
    /// Thread currently evaluating each pending expression.
    in_flight: CacheMap<DictEvalKey, std::thread::ThreadId>,
    /// Thread currently unpacking each pending dictionary.
    in_flight_onpair: CacheMap<usize, std::thread::ThreadId>,
    /// Thread currently computing each pending native byte- or char-length table.
    in_flight_lengths: CacheMap<(usize, LengthKind), std::thread::ThreadId>,
    /// Source identity index for all evaluated and native dictionary views.
    sources: CacheMap<usize, CachedSource>,
    /// Retained sources, view payloads, and index storage.
    reservation: MemoryReservation,
    /// Number of threads parked waiting for a leader.
    #[cfg(test)]
    waiters: usize,
}

impl DictEvalRegistryState {
    /// Admit the source and any additional view payload before publishing a handle.
    ///
    /// # Errors
    ///
    /// Returns the pool refusal with no newly retained source or payload.
    ///
    /// # Panics
    ///
    /// A source found under this exclusive borrow must remain indexed.
    fn retain_source(
        &mut self,
        source: &VortexArrayRef,
        extra: usize,
    ) -> DataFusionResult<&mut CachedSource> {
        let key = source.addr();
        if self.sources.get(&key).is_some() {
            self.reservation.try_grow(extra)?;
            return Ok(self
                .sources
                .get_mut(&key)
                .expect("retained source is still indexed"));
        }
        let payload = extra.saturating_add(array_nbytes(source));
        self.reservation.try_grow(payload)?;
        if let Err(error) = self.sources.try_reserve_slot(&self.reservation) {
            self.reservation.shrink(payload);
            return Err(error);
        }
        Ok(self.sources.insert(
            key,
            CachedSource {
                values: source.clone(),
                onpair: None,
                bytes: None,
                chars: None,
            },
        ))
    }

    /// Retire the expression flight before its guard wakes any peers.
    fn finish_eval(&mut self, key: DictEvalKey) {
        self.in_flight.finish_flight(&key, &self.reservation);
    }

    /// Retire the unpack flight before its guard wakes any peers.
    fn finish_onpair(&mut self, key: usize) {
        self.in_flight_onpair.finish_flight(&key, &self.reservation);
    }

    /// Retire the length-table flight before its guard wakes any peers.
    fn finish_length(&mut self, key: (usize, LengthKind)) {
        self.in_flight_lengths
            .finish_flight(&key, &self.reservation);
    }
}

/// RAII guard removing a key from [`DictEvalRegistryState::in_flight`] and
/// waking parked peers via [`SharedDictEvalRegistry::flight_done`] on scope
/// exit (success, error, cancellation, or panic).
struct InFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Key currently held in `in_flight`.
    key: DictEvalKey,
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
            guard.finish_eval(self.key);
        }
        self.registry.flight_done.notify_all();
    }
}

/// RAII guard removing a `source_values` entry from
/// [`DictEvalRegistryState::in_flight_onpair`] and waking parked peers via
/// [`SharedDictEvalRegistry::flight_done`] on scope exit (success, error,
/// cancellation, or panic).
struct OnPairFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Source address currently held in `in_flight_onpair`.
    key: usize,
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
            guard.finish_onpair(self.key);
        }
        self.registry.flight_done.notify_all();
    }
}

/// RAII guard removing a `(source_addr, LengthKind)` entry from
/// [`DictEvalRegistryState::in_flight_lengths`] and waking parked peers via
/// [`SharedDictEvalRegistry::flight_done`] on scope exit.
struct LengthFlightGuard<'a> {
    /// Owning registry.
    registry: &'a SharedDictEvalRegistry,
    /// Key currently held in `in_flight_lengths`.
    key: (usize, LengthKind),
    /// Set to `true` once the normal completion path already removed the slot.
    removed: bool,
}

impl Drop for LengthFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.removed {
            let mut guard = self
                .registry
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.finish_length(self.key);
        }
        self.registry.flight_done.notify_all();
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
pub struct SharedDictEvalRegistry {
    /// Query execution memory pool used to pre-charge newly allocated Arrow
    /// dictionary input descriptors (such as `Utf8View` `BinaryView` buffers).
    pool: Arc<dyn MemoryPool>,
    /// Zero-size template reservation sharing the registry's registration so
    /// per-flight scratch and decoded-input reservations clone the registration
    /// with zero heap allocations.
    reservation_template: MemoryReservation,
    /// Optional node-wide LRU cache of immutable unpacked [`CompressedOnPairDict`]s.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query-attempt cancellation token checked on single-flight waits.
    cancellation: Option<CancellationToken>,
    /// Optional counter incremented whenever string/binary evaluation falls back
    /// to Arrow string materialization or row-wise segment evaluation.
    full_string_fallback_rows: Option<Count>,
    /// Mutex-protected entry table, in-flight owners, retained sources, and reservation.
    inner: Mutex<DictEvalRegistryState>,
    /// Condition variable signaled whenever any in-flight leader settles.
    flight_done: Condvar,
    /// Test-only condition variable signaled whenever a peer parks on a flight.
    #[cfg(test)]
    waiter_arrived: Condvar,
    /// Test-only hook invoked once per leader native length-table build.
    #[cfg(test)]
    on_length_build: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SharedDictEvalRegistry {
    /// Creates an empty registry charging `pool` under a single shared reservation.
    #[must_use]
    pub fn new(pool: &Arc<dyn MemoryPool>) -> Self {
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
        let reservation_template = reservation.new_empty();
        Self {
            pool: Arc::clone(pool),
            reservation_template,
            onpair_cache,
            cancellation: None,
            full_string_fallback_rows: None,
            inner: Mutex::new(DictEvalRegistryState {
                entries: CacheMap::default(),
                in_flight: CacheMap::default(),
                in_flight_onpair: CacheMap::default(),
                in_flight_lengths: CacheMap::default(),
                sources: CacheMap::default(),
                reservation,
                #[cfg(test)]
                waiters: 0,
            }),
            flight_done: Condvar::new(),
            #[cfg(test)]
            waiter_arrived: Condvar::new(),
            #[cfg(test)]
            on_length_build: None,
        }
    }

    /// Attaches a test-only callback invoked once per leader native length-table build.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_on_length_build(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_length_build = Some(hook);
        self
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
        self.reservation_template.new_empty()
    }

    /// Creates an empty [`MemoryReservation`] against this query's execution
    /// pool for pre-reserving scratch and output allocations during
    /// dictionary-lifted expression evaluation.
    #[must_use]
    pub(crate) fn new_eval_scratch_reservation(&self) -> MemoryReservation {
        self.reservation_template.new_empty()
    }

    /// Returns the bytes currently reserved by this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.inner.lock().map_or(0, |g| {
            let entry_bytes: usize = g.entries.values().map(|e| e.reserved_bytes()).sum();
            g.reservation.size().saturating_add(entry_bytes)
        })
    }

    /// Return live index bytes separately from the retained source and result payloads.
    #[cfg(test)]
    pub(crate) fn index_bytes(&self) -> usize {
        self.inner.lock().map_or(0, |g| {
            g.entries.bytes()
                + g.sources.bytes()
                + g.in_flight.bytes()
                + g.in_flight_onpair.bytes()
                + g.in_flight_lengths.bytes()
                + g.entries.len() * ChargedDictResult::HANDLE_BYTES
        })
    }

    /// Returns the number of cached evaluated entries stored in this registry.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.entries.len())
    }

    /// Returns the number of cached [`CompressedOnPairDict`]s stored in this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn onpair_view_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| {
            g.sources.values().filter(|s| s.onpair.is_some()).count()
        })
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
    ) -> DataFusionResult<Option<Arc<ChargedDictResult>>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        Ok(guard
            .entries
            .get(&(source_values.addr(), expr_idx))
            .map(Arc::clone))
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
    ) -> DataFusionResult<Option<Arc<ChargedDictResult>>> {
        self.get_or_eval_with_cancel(source_values, expr_idx, self.cancellation.as_ref(), build)
    }

    /// Checks cancellation before starting work and before publishing a built
    /// result. A leader declining evaluation still returns `None` to its caller.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on
    /// cancellation or lock poisoning.
    pub fn get_or_eval_with_cancel(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce(&mut MemoryReservation) -> DataFusionResult<Option<CachedEvalResult>>,
    ) -> DataFusionResult<Option<Arc<ChargedDictResult>>> {
        let key = (source_values.addr(), expr_idx);
        let current_tid = std::thread::current().id();
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            loop {
                if let Some(existing) = guard.entries.get(&key) {
                    return Ok(Some(Arc::clone(existing)));
                }
                if let Some(&owner) = guard.in_flight.get(&key) {
                    if owner == current_tid {
                        return Err(DataFusionError::Execution(
                            "re-entrant dictionary evaluation on same thread".to_owned(),
                        ));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    #[cfg(test)]
                    {
                        guard.waiters += 1;
                        self.waiter_arrived.notify_all();
                    }
                    guard = if cancel.is_some() {
                        let (next_guard, _) = self
                            .flight_done
                            .wait_timeout(
                                guard,
                                crate::storage::single_flight::SYNC_CANCEL_POLL_INTERVAL,
                            )
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        next_guard
                    } else {
                        self.flight_done
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    };
                    #[cfg(test)]
                    {
                        guard.waiters = guard.waiters.saturating_sub(1);
                    }
                } else {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    if !pool_can_fit(&self.pool, ChargedDictResult::HANDLE_BYTES) {
                        return Ok(None);
                    }
                    let DictEvalRegistryState {
                        in_flight,
                        reservation,
                        ..
                    } = &mut *guard;
                    if optional_cache(in_flight.try_reserve_slot(reservation))?.is_none() {
                        return Ok(None);
                    }
                    in_flight.insert(key, current_tid);
                    break;
                }
            }
        }

        let mut flight_guard = InFlightGuard {
            registry: self,
            key,
            removed: false,
        };

        let mut eval_reservation = self.new_eval_scratch_reservation();
        let built = build(&mut eval_reservation);
        // Publish the entry and remove `in_flight` under `self.inner` BEFORE
        // `flight_guard` drops and wakes waiting peers via `flight_done.notify_all()`.
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard.finish_eval(key);
        flight_guard.removed = true;

        match built? {
            Some(result) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution(
                        "dictionary evaluation cancelled".into(),
                    ));
                }
                let arc = ChargedDictResult::try_into_shared(result, eval_reservation)?;
                let peak = guard.entries.slot_peak();
                if optional_cache(guard.retain_source(source_values, peak))?.is_none() {
                    return Ok(None);
                }
                let DictEvalRegistryState {
                    entries,
                    reservation,
                    ..
                } = &mut *guard;
                entries.reserve_admitted_slot(reservation);
                guard.entries.insert(key, Arc::clone(&arc));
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
        let key = source_values.addr();
        let current_tid = std::thread::current().id();
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            loop {
                if let Some(existing) = guard.sources.get(&key).and_then(|s| s.onpair.as_ref()) {
                    return Ok(Some(Arc::clone(existing)));
                }
                if let Some(&owner) = guard.in_flight_onpair.get(&key) {
                    if owner == current_tid {
                        return Err(DataFusionError::Execution(
                            "re-entrant dictionary unpack on same thread".to_owned(),
                        ));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    guard = if cancel.is_some() {
                        let (next_guard, _) = self
                            .flight_done
                            .wait_timeout(
                                guard,
                                crate::storage::single_flight::SYNC_CANCEL_POLL_INTERVAL,
                            )
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        next_guard
                    } else {
                        self.flight_done
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    };
                } else {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    let DictEvalRegistryState {
                        in_flight_onpair,
                        reservation,
                        ..
                    } = &mut *guard;
                    in_flight_onpair.try_reserve_slot(reservation)?;
                    in_flight_onpair.insert(key, current_tid);
                    break;
                }
            }
        }

        let mut flight_guard = OnPairFlightGuard {
            registry: self,
            key,
            removed: false,
        };

        let built = if let Some(cache) = &self.onpair_cache {
            cache.get_or_try_build(source_values, ctx)
        } else {
            CompressedOnPairDict::try_new(source_values, ctx).map(|o| o.map(Arc::new))
        };

        // Publish the view and remove `in_flight_onpair` under `self.inner`
        // BEFORE `flight_guard` drops and wakes waiting peers via `flight_done.notify_all()`.
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard.finish_onpair(key);
        flight_guard.removed = true;

        match built? {
            Some(arc) => {
                let view_bytes = if arc.is_cache_charged() {
                    0
                } else {
                    arc.allocated_bytes()
                };
                guard.retain_source(source_values, view_bytes)?.onpair = Some(Arc::clone(&arc));
                Ok(Some(arc))
            }
            None => Ok(None),
        }
    }

    /// Single-flight optional lookup-or-compute for native per-entry byte or
    /// character lengths. Refusal from memory admission degrades cleanly to
    /// `Ok(None)` so callers fall back to the direct uncached path.
    fn get_or_compute_length_table(
        &self,
        kind: LengthKind,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CachedDictByteLengths>>> {
        let cancel = self.cancellation.as_ref();
        let addr = source_values.addr();
        let flight_key = (addr, kind);
        let current_tid = std::thread::current().id();
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
            })?;
            loop {
                if let Some(existing) = guard.sources.get(&addr).and_then(|s| match kind {
                    LengthKind::Bytes => s.bytes.as_ref(),
                    LengthKind::Chars => s.chars.as_ref(),
                }) {
                    return Ok(Some(Arc::clone(existing)));
                }
                if let Some(&owner) = guard.in_flight_lengths.get(&flight_key) {
                    if owner == current_tid {
                        return Err(DataFusionError::Execution(
                            "re-entrant dictionary length computation on same thread".to_owned(),
                        ));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    guard = if cancel.is_some() {
                        let (next_guard, _) = self
                            .flight_done
                            .wait_timeout(
                                guard,
                                crate::storage::single_flight::SYNC_CANCEL_POLL_INTERVAL,
                            )
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        next_guard
                    } else {
                        self.flight_done
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    };
                } else {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary evaluation cancelled".to_owned(),
                        ));
                    }
                    if !pool_can_fit(
                        &self.pool,
                        size_of::<CachedDictByteLengths>() + 2 * size_of::<usize>(),
                    ) {
                        return Ok(None);
                    }
                    let DictEvalRegistryState {
                        in_flight_lengths,
                        reservation,
                        ..
                    } = &mut *guard;
                    if optional_cache(in_flight_lengths.try_reserve_slot(reservation))?.is_none() {
                        return Ok(None);
                    }
                    in_flight_lengths.insert(flight_key, current_tid);
                    break;
                }
            }
        }

        let mut flight_guard = LengthFlightGuard {
            registry: self,
            key: flight_key,
            removed: false,
        };

        #[cfg(test)]
        if let Some(hook) = &self.on_length_build {
            hook();
        }

        let built = match kind {
            LengthKind::Bytes => compute_native_dict_byte_lengths(source_values, &self.pool, ctx),
            LengthKind::Chars => {
                compute_native_dict_char_lengths(source_values, self, &self.pool, ctx)
            }
        };
        let shared = match optional_cache(built)? {
            Some(Some(computed)) => optional_cache(computed.into_shared())?.flatten(),
            _ => None,
        };

        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedDictEvalRegistry lock poisoned".to_owned())
        })?;
        guard.finish_length(flight_key);
        flight_guard.removed = true;

        let Some(arc) = shared else {
            return Ok(None);
        };
        if let Some(existing) = guard.sources.get(&addr).and_then(|s| match kind {
            LengthKind::Bytes => s.bytes.as_ref(),
            LengthKind::Chars => s.chars.as_ref(),
        }) {
            return Ok(Some(Arc::clone(existing)));
        }
        if let Some(source) = optional_cache(guard.retain_source(source_values, 0))? {
            match kind {
                LengthKind::Bytes => source.bytes = Some(Arc::clone(&arc)),
                LengthKind::Chars => source.chars = Some(Arc::clone(&arc)),
            }
        }
        Ok(Some(arc))
    }

    /// Drops an optional cached byte- or char-length table for `source_values`,
    /// releasing the retained source entry when no other cached views or
    /// results reference `source_values`.
    pub(super) fn evict_optional_length_cache(
        &self,
        source_values: &VortexArrayRef,
        kind: LengthKind,
    ) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let addr = source_values.addr();
        let should_remove_source = if let Some(src) = guard.sources.get_mut(&addr) {
            match kind {
                LengthKind::Bytes => src.bytes = None,
                LengthKind::Chars => src.chars = None,
            }
            src.onpair.is_none()
                && src.bytes.is_none()
                && src.chars.is_none()
                && !guard.entries.any_key(|&(s, _)| s == addr)
        } else {
            false
        };
        if should_remove_source {
            let DictEvalRegistryState {
                sources,
                reservation,
                ..
            } = &mut *guard;
            if let Some(removed) = sources.remove(&addr, reservation) {
                let nbytes = array_nbytes(&removed.values);
                drop(removed);
                reservation.shrink(nbytes.min(reservation.size()));
            }
        }
    }

    /// Computes or retrieves shared per-entry native byte lengths for
    /// `source_values`, avoiding `OnPair` string decompression and charging
    /// the cached length buffer against `self.pool`.
    ///
    /// Coordinates concurrent builds via single-flight and degrades cleanly to
    /// `Ok(None)` on memory admission refusal so callers fall back to direct
    /// uncached evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is
    /// poisoned, cancelled, or Vortex execution fails.
    pub(crate) fn get_or_compute_byte_lengths(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CachedDictByteLengths>>> {
        self.get_or_compute_length_table(LengthKind::Bytes, source_values, ctx)
    }

    /// Returns cached native per-entry UTF-8 character lengths (`u32`) for
    /// `source_values`, computing them once per dictionary via `FlatDict`
    /// (with ASCII fast path), compressed `OnPair` token lengths, or
    /// `VarBinView` without per-row string materialization.
    ///
    /// Coordinates concurrent builds via single-flight and degrades cleanly to
    /// `Ok(None)` on memory admission refusal so callers fall back to direct
    /// uncached evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is
    /// poisoned, cancelled, or Vortex execution fails.
    pub(crate) fn get_or_compute_char_lengths(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CachedDictByteLengths>>> {
        self.get_or_compute_length_table(LengthKind::Chars, source_values, ctx)
    }

    /// Returns the number of cached shared native byte-length tables (for unit tests).
    #[cfg(test)]
    pub(crate) fn byte_length_cache_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| {
            g.sources.values().filter(|s| s.bytes.is_some()).count()
        })
    }
}

/// One cached decoded Arrow input array for a dictionary `values` array so
/// multiple expressions over the same `Dict` column (e.g. `REGEXP_REPLACE(Referer)`
/// and `length(Referer)`) decompress `Shared(OnPair)` at most once per dictionary.
struct CachedDecodedInput {
    /// Unwrapped dictionary values array handle keyed by pointer identity.
    _source_values: VortexArrayRef,
    /// Decoded Arrow array backing expression evaluation.
    array: ArrayRef,
    /// Live charge for the retained Arrow buffers.
    _reservation: Option<MemoryReservation>,
}

/// Per-worker lightweight L1 index of [`SharedDictEvalRegistry`] handles
/// keyed by `(VortexArrayRef::ptr_eq, expr_idx)` plus per-worker sparsity tracking.
#[derive(Default)]
pub(crate) struct DictEvalCache {
    /// Shared results indexed by identity. The registry keeps the source alive.
    entries: CacheMap<DictEvalKey, (VortexArrayRef, Arc<ChargedDictResult>)>,
    /// Cumulative filtered rows observed per `(source_ptr, dict_len, expr_idx)`
    /// without retaining any `VortexArrayRef` buffers, so filtered scans (e.g.
    /// `WHERE Referer <> ''`) lift after a few segments while tiny point queries
    /// skip full-dictionary evaluation.
    seen_rows: CacheMap<(usize, usize, usize), usize>,
    /// Cached decoded Arrow input arrays keyed by `(source_values, DataType)`.
    decoded_inputs: CacheMap<(usize, DataType), CachedDecodedInput>,
    /// Live query-pool reservations backing transient non-dictionary computed
    /// columns (`VortexColumn::Primitive`) materialized for live segments.
    /// Released via [`Self::release_segment_reservations`] once the owning
    /// [`DecodedSegment`] has been dropped, and on [`Self::clear`] / drop.
    segment_reservations: Vec<MemoryReservation>,
    /// Admits worker-local lookup slots independently of shared value buffers.
    slots: Option<MemoryReservation>,
}

impl DictEvalCache {
    /// Report worker-owned decoded Arrow payload bytes separately from lookup
    /// slots and shared dictionary buffers for descriptor reuse checks.
    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.decoded_inputs
            .values()
            .filter_map(
                |CachedDecodedInput {
                     _reservation: charge,
                     ..
                 }| charge.as_ref(),
            )
            .map(MemoryReservation::size)
            .sum()
    }

    /// Admit segment reservation handles before retaining transient output buffers.
    ///
    /// # Errors
    ///
    /// Returns a pool error if the additional handles cannot fit.
    fn retain_segment(
        &mut self,
        reservation: MemoryReservation,
        shared: &SharedDictEvalRegistry,
    ) -> DataFusionResult<()> {
        let growth = vec_growth_bytes_for(&self.segment_reservations, 1);
        if growth != 0 {
            self.slots
                .get_or_insert_with(|| shared.new_eval_scratch_reservation())
                .try_grow(growth)?;
            self.segment_reservations.reserve(1);
        }
        self.segment_reservations.push(reservation);
        Ok(())
    }

    /// Releases transient computed-column reservations after the owning
    /// [`DecodedSegment`]s have been dropped.
    pub(crate) fn release_segment_reservations(&mut self) {
        self.segment_reservations.clear();
    }

    /// Drops all cached dictionary evaluation results and transient segment reservations.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Records `rows` seen for `(source_values, expr_idx)` by raw pointer
    /// identity (retaining zero array references) and returns the updated
    /// cumulative row count.
    fn record_seen_rows(
        &mut self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        rows: usize,
        shared: &SharedDictEvalRegistry,
    ) -> usize {
        let key = (source_values.addr(), source_values.len(), expr_idx);
        if let Some(total) = self.seen_rows.get_mut(&key) {
            *total = total.saturating_add(rows);
            return *total;
        }
        let slots = self
            .slots
            .get_or_insert_with(|| shared.new_eval_scratch_reservation());
        if self.seen_rows.try_reserve_slot(slots).is_ok() {
            self.seen_rows.insert(key, rows);
        }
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
        let key = (source_values.addr(), expected_dt.clone());
        if let Some(entry) = self.decoded_inputs.get(&key) {
            return Ok(Arc::clone(&entry.array));
        }

        let reservation = shared_eval.new_decoded_input_reservation();
        let slots = self
            .slots
            .get_or_insert_with(|| shared_eval.new_eval_scratch_reservation());
        let mut admit = |bytes| {
            if let Err(error) = reservation.try_grow(bytes) {
                if self.decoded_inputs.is_empty() {
                    return Err(error);
                }
                self.decoded_inputs.clear(slots);
                reservation.try_grow(bytes)?;
            }
            Ok(())
        };
        let (arrow_vals, did_cast, descriptor_bytes, backed_by_shared_dict) =
            if is_str_or_bin_type(expected_dt)
                && let Some(registry) = shared_dicts
            {
                let (_, vbv) = registry.get_or_decode_varbinview(source_values, ctx)?;
                let pre_alloc = vbv.arrow_allocation_bytes(expected_dt);
                if pre_alloc > 0 {
                    admit(pre_alloc)?;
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
                    admit(pre_alloc)?;
                }
                let (arr, did_cast_inner) = vbv.to_arrow_array(expected_dt, expected_field, ctx)?;
                (arr, did_cast_inner, pre_alloc, is_charged)
            } else {
                let pre_alloc = usize::try_from(source_values.nbytes()).unwrap_or(0);
                if pre_alloc > 0 {
                    admit(pre_alloc)?;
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
            admit(allocated_bytes - current_reserved)?;
        } else if allocated_bytes < current_reserved {
            reservation.shrink(current_reserved - allocated_bytes);
        }
        let held_reservation = (allocated_bytes > 0).then_some(reservation);
        if self.decoded_inputs.try_reserve_slot(slots).is_err() {
            if let Some(held) = held_reservation {
                self.retain_segment(held, shared_eval)?;
            }
            return Ok(arrow_vals);
        }
        self.decoded_inputs.insert(
            key,
            CachedDecodedInput {
                _source_values: source_values.clone(),
                array: Arc::clone(&arrow_vals),
                _reservation: held_reservation,
            },
        );
        Ok(arrow_vals)
    }

    /// Look up a shared dictionary result by allocation identity and expression.
    fn get(
        &self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
    ) -> Option<&Arc<ChargedDictResult>> {
        self.entries
            .get(&(source_values.addr(), expr_idx))
            .map(|(_, result)| result)
    }

    /// Skip an optional L1 entry if the query cannot admit its index.
    fn insert(
        &mut self,
        source_values: &VortexArrayRef,
        expr_idx: usize,
        result: Arc<ChargedDictResult>,
        shared: &SharedDictEvalRegistry,
    ) {
        let slots = self
            .slots
            .get_or_insert_with(|| shared.new_eval_scratch_reservation());
        if self.entries.try_reserve_slot(slots).is_ok() {
            self.entries.insert(
                (source_values.addr(), expr_idx),
                (source_values.clone(), result),
            );
        }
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
                ..
            } => {
                if let Some((col, reservation)) = try_eval_native_emptiness_dict(
                    (codes, codes_validity, values, *offset, *len),
                    kernel,
                    eval_ctx.shared_eval,
                    eval_ctx.ctx,
                )? {
                    eval_ctx
                        .cache
                        .retain_segment(reservation, eval_ctx.shared_eval)?;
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
                    eval_ctx
                        .cache
                        .retain_segment(reservation, eval_ctx.shared_eval)?;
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
                let (col, maybe_res) = cached_result_to_col(
                    cached,
                    codes,
                    codes_validity,
                    *offset,
                    *len,
                    eval_ctx.shared_eval,
                )?;
                if let Some(res) = maybe_res {
                    eval_ctx.cache.retain_segment(res, eval_ctx.shared_eval)?;
                }
                return Ok(col);
            }
            if let Some(shared_hit) = eval_ctx.shared_eval.get_if_cached(values, expr_idx)? {
                eval_ctx.cache.insert(
                    values,
                    expr_idx,
                    Arc::clone(&shared_hit),
                    eval_ctx.shared_eval,
                );
                let (col, maybe_res) = cached_result_to_col(
                    &shared_hit,
                    codes,
                    codes_validity,
                    *offset,
                    *len,
                    eval_ctx.shared_eval,
                )?;
                if let Some(res) = maybe_res {
                    eval_ctx.cache.retain_segment(res, eval_ctx.shared_eval)?;
                }
                return Ok(col);
            }
            // Native kernels operate on the encoded input. Generic expressions
            // pay for gathering the input and materializing the output per row.
            let allow_full_dict = spec.native_kernel.is_some() || {
                let rows =
                    eval_ctx
                        .cache
                        .record_seen_rows(values, expr_idx, *len, eval_ctx.shared_eval);
                let input = spec
                    .input_schema
                    .field(0)
                    .data_type()
                    .primitive_width()
                    .unwrap_or(size_of::<ByteView>());
                let output = spec
                    .output_field
                    .data_type()
                    .primitive_width()
                    .unwrap_or(size_of::<ByteView>());
                rows.saturating_mul(input.saturating_add(output))
                    >= values.len().saturating_mul(output)
            };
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
                eval_ctx.cache.insert(
                    values,
                    expr_idx,
                    Arc::clone(&eval_res),
                    eval_ctx.shared_eval,
                );
                let (col, maybe_res) = cached_result_to_col(
                    &eval_res,
                    codes,
                    codes_validity,
                    *offset,
                    *len,
                    eval_ctx.shared_eval,
                )?;
                if let Some(res) = maybe_res {
                    eval_ctx.cache.retain_segment(res, eval_ctx.shared_eval)?;
                }
                return Ok(col);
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
        eval_ctx
            .cache
            .retain_segment(reservation, eval_ctx.shared_eval)?;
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
    let (col, rowwise_res) =
        eval_segment_rowwise(seg, spec, &eval_ctx.shared_eval.pool, eval_ctx.ctx)?;
    eval_ctx
        .cache
        .retain_segment(rowwise_res, eval_ctx.shared_eval)?;
    Ok(col)
}

/// Converts a [`ChargedDictResult`] into a [`VortexColumn`] sharing the
/// dictionary's original `codes` and `codes_validity`.
///
/// For dictionary value results, binds a cloned `Arc<ChargedDictResult>` onto
/// `DictCodes::Charged` so memory remains charged until the returned column is
/// dropped. For constant scalars, pre-admits the expanded array footprint
/// against `shared_eval`'s query memory pool BEFORE calling
/// `ScalarValue::to_array_of_size(len)` and returns the reservation for
/// segment retention.
fn cached_result_to_col(
    cached: &Arc<ChargedDictResult>,
    codes: &DictCodes,
    codes_validity: &Mask,
    offset: usize,
    len: usize,
    shared_eval: &SharedDictEvalRegistry,
) -> DataFusionResult<(VortexColumn, Option<MemoryReservation>)> {
    match cached.as_ref().as_ref() {
        CachedEvalResult::Values { values, compacted } => Ok((
            VortexColumn::Dict {
                codes: codes.with_charged(Arc::clone(cached)),
                codes_validity: codes_validity.clone(),
                values: values.clone(),
                compacted: compacted.clone(),
                offset,
                len,
            },
            None,
        )),
        CachedEvalResult::Constant(scalar) => {
            let res = shared_eval.new_eval_scratch_reservation();
            let est_bytes = estimate_scalar_array_bytes(scalar, len);
            res.try_grow(est_bytes)?;
            let arr = scalar.to_array_of_size(len)?;
            res.try_resize(arr.get_array_memory_size())?;
            Ok((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                Some(res),
            ))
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
/// when the remap and unique values cost less than plain views.
///
/// Pre-reserves scratch and output capacity on `eval_reservation` before
/// allocating so tight query memory pools fail cleanly with
/// [`DataFusionError::ResourcesExhausted`].
///
/// Returns `Ok(None)` if full-dict evaluation returns an error (e.g. a fallible
/// `CAST` on an unreferenced filtered-out dictionary entry), signaling the caller
/// to fall back cleanly to segment row-wise evaluation.
///
/// # Errors
///
/// Returns decoding, conversion, or required allocation failures.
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
        if let Some(cached_lens) = env.shared_eval.get_or_compute_byte_lengths(values, ctx)? {
            match build_scaled_length_from_cached(
                &cached_lens,
                kernel,
                spec.output_field.data_type(),
                eval_reservation,
            ) {
                Ok(Some(res)) => {
                    return Ok(Some(CachedEvalResult::Values {
                        values: res,
                        compacted: None,
                    }));
                }
                Ok(None) => {}
                Err(DataFusionError::ResourcesExhausted(_)) => {
                    drop(cached_lens);
                    env.shared_eval
                        .evict_optional_length_cache(values, LengthKind::Bytes);
                }
                Err(err) => return Err(err),
            }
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
        if let Some(cached_lens) = env.shared_eval.get_or_compute_char_lengths(values, ctx)? {
            match build_scaled_length_from_cached(
                &cached_lens,
                NativeKernel::CharLength,
                spec.output_field.data_type(),
                eval_reservation,
            ) {
                Ok(Some(res)) => {
                    return Ok(Some(CachedEvalResult::Values {
                        values: res,
                        compacted: None,
                    }));
                }
                Ok(None) => {}
                Err(DataFusionError::ResourcesExhausted(_)) => {
                    drop(cached_lens);
                    env.shared_eval
                        .evict_optional_length_cache(values, LengthKind::Chars);
                }
                Err(err) => return Err(err),
            }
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
        if let Some(view) =
            optional_cache(env.shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
        {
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

    let target_dt = spec.output_field.data_type();
    let col_val = if is_str_or_bin_type(target_dt) {
        let Some(val) = eval_var_width_expr_chunked(
            spec.expr.as_ref(),
            &dict_batch,
            target_dt,
            eval_reservation,
        )?
        else {
            return Ok(None);
        };
        val
    } else {
        let est_eval = estimate_arrow_output_bytes(
            values.len(),
            target_dt,
            dict_batch.get_array_memory_size(),
        );
        eval_reservation.try_grow(est_eval)?;
        let Ok(val) = spec.expr.evaluate(&dict_batch) else {
            eval_reservation.shrink(est_eval.min(eval_reservation.size()));
            // Fallible expression on an unreferenced dict entry: fall back to segment row-wise eval!
            return Ok(None);
        };
        if matches!(val, ColumnarValue::Scalar(_)) {
            eval_reservation.shrink(est_eval.min(eval_reservation.size()));
        }
        val
    };
    match col_val {
        ColumnarValue::Scalar(s) => Ok(Some(CachedEvalResult::Constant(s))),
        ColumnarValue::Array(arr) => {
            eval_reservation.try_resize(arr.get_array_memory_size())?;
            let arr = if arr.data_type() == target_dt {
                arr
            } else {
                let est_cast =
                    estimate_arrow_output_bytes(arr.len(), target_dt, arr.get_array_memory_size());
                eval_reservation.try_grow(est_cast)?;
                let cast_arr = arrow::compute::cast(&arr, target_dt)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                drop(arr);
                eval_reservation.try_resize(cast_arr.get_array_memory_size())?;
                cast_arr
            };
            let arr_bytes = arr.get_array_memory_size();
            eval_reservation.try_grow(arr_bytes)?;
            let vx_arr = env
                .session
                .arrow()
                .from_arrow_array(arr, spec.output_field.as_ref())
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let vx_bytes = usize::try_from(vx_arr.nbytes()).unwrap_or(0);
            eval_reservation.try_resize(vx_bytes)?;
            let compacted = if spec.is_group_key {
                try_compact_str_values(&vx_arr, ctx, eval_reservation)?
            } else {
                None
            };
            let values = match &compacted {
                Some(dict) => {
                    drop(vx_arr);
                    eval_reservation.shrink(vx_bytes.min(eval_reservation.size()));
                    dict.unique_values.clone()
                }
                None => vx_arr,
            };
            Ok(Some(CachedEvalResult::Values { values, compacted }))
        }
    }
}

/// Evaluates `spec.expr` directly on the materialized Arrow slice of `seg`,
/// pre-admitting evaluation and cast peaks against `pool` and returning the
/// retained reservation alongside the output column.
fn eval_segment_rowwise(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(VortexColumn, MemoryReservation)> {
    let reservation = MemoryConsumer::new("VortexAggregateExec[rowwise_eval]").register(pool);
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(spec.input_proj_cols.len());
    for (&proj_col, field) in spec.input_proj_cols.iter().zip(spec.input_schema.fields()) {
        let col_arr = vortex_col_to_arrow_slice(&seg.columns[proj_col], field.data_type(), ctx)?;
        reservation.try_grow(col_arr.get_array_memory_size())?;
        cols.push(col_arr);
    }
    let batch = if cols.is_empty() {
        RecordBatch::new_empty(Arc::new(Schema::empty()))
    } else {
        RecordBatch::try_new(Arc::clone(&spec.input_schema), cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
    };
    let target_dt = spec.output_field.data_type();
    let est_eval = estimate_arrow_output_bytes(seg.len, target_dt, batch.get_array_memory_size());
    reservation.try_grow(est_eval)?;
    let col_val = spec.expr.evaluate(&batch)?;
    let arr = col_val.into_array(seg.len)?;
    drop(batch);
    reservation.try_resize(arr.get_array_memory_size())?;
    let arr = if arr.data_type() == target_dt {
        arr
    } else {
        let est_cast =
            estimate_arrow_output_bytes(arr.len(), target_dt, arr.get_array_memory_size());
        reservation.try_grow(est_cast)?;
        let cast_arr = arrow::compute::cast(&arr, target_dt)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(arr);
        reservation.try_resize(cast_arr.get_array_memory_size())?;
        cast_arr
    };
    Ok((
        VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len: seg.len,
        },
        reservation,
    ))
}

/// Builds a 1-column Arrow [`SchemaRef`] for `field`.
#[cfg(test)]
#[must_use]
pub(crate) fn single_col_schema(field: &arrow::datatypes::Field) -> SchemaRef {
    Arc::new(Schema::new(vec![field.clone()]))
}

#[cfg(test)]
mod tests;
