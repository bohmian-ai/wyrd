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
use std::sync::Arc;

use arrow::array::{ArrayRef, new_null_array};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::logical_expr::ColumnarValue;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::{ArrowSessionExt as _, ExecuteArrowExt as _};
use vortex::dtype::PType;
use vortex::expr::{ArrayExprExt as _, byte_length, root};
use vortex::mask::Mask;
use vortex::session::VortexSession;

use super::german_str::{SharedBorrowedDictRegistry, varbinview_allocated_bytes};
use super::key_layout::{is_str_or_bin_type, vortex_col_to_arrow_slice};
use super::vector::{DecodedSegment, DictCodes, VortexColumn};

/// Maximum cached `(dict_values, expr_idx)` entries per worker in [`DictEvalCache`].
const MAX_DICT_EVAL_CACHE_ENTRIES: usize = 64;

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
    /// Optional native Vortex kernel fast path for single-column string length.
    pub(crate) native_kernel: Option<NativeKernel>,
    /// Whether evaluating `expr` on a 1-row `NULL` input yields a non-null value
    /// (true for `COALESCE`, `IS NULL`, `CASE WHEN x IS NULL ...`).
    pub(crate) maps_null_to_non_null: bool,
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
        }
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
    None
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
enum CachedEvalResult {
    /// Evaluated Vortex array of length `source_values.len()` (wraps cleanly in `VortexColumn::Dict`).
    Values(VortexArrayRef),
    /// Constant scalar returned by `expr` across the entire dictionary.
    Constant(ScalarValue),
}

/// One MRU entry in [`DictEvalCache`].
struct DictEvalEntry {
    /// Unwrapped dictionary values array handle keyed by pointer identity.
    source_values: VortexArrayRef,
    /// Computed-column expression index in [`VortexAggregateSpec::computed_cols`].
    expr_idx: usize,
    /// Cached evaluated dictionary result (either array or constant scalar).
    result: CachedEvalResult,
    /// Estimated heap bytes retained by [`Self::result`].
    allocated_bytes: usize,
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
}

/// Per-worker MRU cache of dictionary-lifted [`ComputedColSpec`] evaluation
/// results keyed by `(VortexArrayRef::ptr_eq, expr_idx)`.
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
    /// Estimates heap bytes retained by all cached evaluated dictionary values
    /// and decoded input arrays.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let eval_bytes: usize = self.entries.iter().map(|e| e.allocated_bytes).sum();
        let input_bytes: usize = self.decoded_inputs.iter().map(|i| i.allocated_bytes).sum();
        eval_bytes.saturating_add(input_bytes)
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
    fn get_or_decode_arrow_input(
        &mut self,
        source_values: &VortexArrayRef,
        expected_field: &arrow::datatypes::Field,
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

        let (arrow_vals, backed_by_shared_dict) = if is_str_or_bin_type(expected_dt)
            && let Some(registry) = shared_dicts
        {
            let (_, vbv) = registry.get_or_register_decoded(source_values, || {
                let decoded = Arc::new(
                    source_values
                        .clone()
                        .execute::<VarBinViewArray>(ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?,
                );
                let validity = decoded
                    .as_ref()
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                    .execute_mask(decoded.len(), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let decoded_bytes = varbinview_allocated_bytes(&decoded, &validity);
                Ok((decoded, decoded_bytes))
            })?;
            let arr = vbv
                .as_ref()
                .clone()
                .into_array()
                .execute_arrow(Some(expected_field), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            (arr, true)
        } else {
            let arr = source_values
                .clone()
                .execute_arrow(Some(expected_field), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            (arr, false)
        };
        let (arrow_vals, did_cast) = if arrow_vals.data_type() == expected_dt {
            (arrow_vals, false)
        } else {
            (
                arrow::compute::cast(&arrow_vals, expected_dt)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?,
                true,
            )
        };
        // Avoid double-charging zero-copy Arrow views backed by buffers already
        // accounted in `SharedBorrowedDictRegistry`.
        let allocated_bytes = if backed_by_shared_dict && !did_cast {
            0
        } else {
            arrow_vals.get_array_memory_size()
        };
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
        Some(&self.entries[0].result)
    }

    /// Inserts a newly evaluated dictionary result at the MRU head.
    fn insert(&mut self, source_values: VortexArrayRef, expr_idx: usize, result: CachedEvalResult) {
        let allocated_bytes = match &result {
            CachedEvalResult::Values(arr) => usize::try_from(arr.nbytes()).unwrap_or(0),
            CachedEvalResult::Constant(_) => 64,
        };
        if self.entries.len() >= MAX_DICT_EVAL_CACHE_ENTRIES {
            self.entries.pop();
        }
        self.entries.insert(
            0,
            DictEvalEntry {
                source_values,
                expr_idx,
                result,
                allocated_bytes,
            },
        );
    }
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
    cache: &mut DictEvalCache,
    shared_dicts: Option<&SharedBorrowedDictRegistry>,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    if computed_cols.is_empty() || seg.len == 0 {
        return Ok(());
    }
    let mut new_cols = Vec::with_capacity(computed_cols.len());
    for (expr_idx, spec) in computed_cols.iter().enumerate() {
        let col = eval_computed_col(seg, expr_idx, spec, cache, shared_dicts, session, ctx)?;
        new_cols.push(col);
    }
    seg.columns.extend(new_cols);
    Ok(())
}

/// Evaluates one [`ComputedColSpec`] against `seg`, lifting over
/// [`VortexColumn::Dict`] or executing native primitive kernels when eligible
/// and falling back cleanly otherwise.
fn eval_computed_col(
    seg: &DecodedSegment,
    expr_idx: usize,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    shared_dicts: Option<&SharedBorrowedDictRegistry>,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<VortexColumn> {
    if let Some(NativeKernel::TimestampSecondsPart(part)) = spec.native_kernel
        && spec.input_proj_cols.len() == 1
        && let VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } = &seg.columns[spec.input_proj_cols[0]]
        && let Some(col) = try_eval_native_timestamp_part(
            array,
            validity,
            *offset,
            *len,
            part,
            spec.output_field.data_type(),
        )
    {
        return Ok(col);
    }
    if spec.input_proj_cols.len() == 1
        && !matches!(spec.output_field.data_type(), DataType::Boolean)
        && let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            len,
        } = &seg.columns[spec.input_proj_cols[0]]
    {
        // When the expression maps NULL -> non-null (e.g. COALESCE) and this
        // segment actually contains null codes, evaluate on the segment directly
        // to preserve exact SQL null semantics.
        let needs_null_remap = spec.maps_null_to_non_null && !codes_validity.all_true();
        if !needs_null_remap {
            if let Some(cached) = cache.get(values, expr_idx) {
                return cached_result_to_col(cached, codes, codes_validity, *offset, *len);
            }
            // Sparsity gate: skip full-dict evaluation on tiny point queries,
            // but lift immediately on native kernels, small dicts, dense segments,
            // or once cumulative filtered rows for this dict reach `dict_len / 8`.
            let dict_len = values.len();
            let cumulative_rows = cache.record_seen_rows(values, expr_idx, *len);
            let allow_full_dict = spec.native_kernel.is_some()
                || dict_len <= 256
                || cumulative_rows.saturating_mul(8) >= dict_len;
            if allow_full_dict
                && let Some(eval_res) =
                    try_eval_on_dict_values(values, spec, cache, shared_dicts, session, ctx)?
            {
                cache.insert(values.clone(), expr_idx, eval_res);
                if let Some(cached) = cache.get(values, expr_idx) {
                    return cached_result_to_col(cached, codes, codes_validity, *offset, *len);
                }
            }
        }
    }
    eval_segment_rowwise(seg, spec, ctx)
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
        CachedEvalResult::Values(eval_vals) => Ok(VortexColumn::Dict {
            codes: codes.clone(),
            codes_validity: codes_validity.clone(),
            values: eval_vals.clone(),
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

/// Attempts to evaluate `spec` once over the dictionary's `values` array.
///
/// Returns `Ok(None)` if full-dict evaluation returns an error (e.g. a fallible
/// `CAST` on an unreferenced filtered-out dictionary entry), signaling the caller
/// to fall back cleanly to segment row-wise evaluation.
fn try_eval_on_dict_values(
    values: &VortexArrayRef,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    shared_dicts: Option<&SharedBorrowedDictRegistry>,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    // 1. Native Vortex ByteLength / BitLength kernel fast path (zero OnPair decompression!).
    if let Some(kernel @ (NativeKernel::ByteLength | NativeKernel::BitLength)) = spec.native_kernel
        && let Some(res) =
            try_eval_native_byte_length(values, kernel, spec.output_field.data_type(), ctx)?
    {
        return Ok(Some(CachedEvalResult::Values(res)));
    }

    // 2. Generic DataFusion PhysicalExpr evaluation over 1-column Arrow batch of `values`,
    // reusing the cached decoded Arrow input array across multiple expressions on the same dict.
    let expected_field = spec.input_schema.field(0);
    let arrow_vals = cache.get_or_decode_arrow_input(values, expected_field, shared_dicts, ctx)?;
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
            Ok(Some(CachedEvalResult::Values(vx_arr)))
        }
    }
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` directly on `values`
/// via Vortex's native [`byte_length`] kernel without decompressing `OnPair` strings.
fn try_eval_native_byte_length(
    values: &VortexArrayRef,
    kernel: NativeKernel,
    output_dt: &DataType,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        return Ok(None);
    };
    let mul: u64 = match kernel {
        NativeKernel::ByteLength => 1,
        NativeKernel::BitLength => 8,
        NativeKernel::TimestampSecondsPart(_) => return Ok(None),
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
    let vx_validity = validity;
    let out_arr = match output_dt {
        DataType::Int32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i32::try_from(x) else {
                    return Ok(None);
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::Int64 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i64::try_from(x) else {
                    return Ok(None);
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = u32::try_from(x) else {
                    return Ok(None);
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt64 => {
            PrimitiveArray::new(vortex::buffer::Buffer::from(vals_u64), vx_validity).into_array()
        }
        _ => return Ok(None),
    };
    Ok(Some(out_arr))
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
