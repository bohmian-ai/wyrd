//! General aggregate [`RecordBatch`] emission for both `Final` and `Partial`
//! aggregate output schemas.

use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};

use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, emit_agg_arrays};
use super::german_str::StrStore;

/// Output `RecordBatch` row count when streaming un-truncated groups.
pub(crate) const OUTPUT_BATCH_ROWS: usize = 8192;

/// Builds one or more [`RecordBatch`]es (chunked at [`OUTPUT_BATCH_ROWS`]) from
/// decoded key arrays and flat row-major accumulator `slots`.
///
/// Supports both [`AggregateOutputMode::Final`] and [`AggregateOutputMode::Partial`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array decoding or `RecordBatch` construction fails.
pub(crate) fn build_output_batches(
    schema: &SchemaRef,
    key_arrays: Vec<ArrayRef>,
    aggs: &[AggKind],
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    num_groups: usize,
    store: &StrStore<'_>,
) -> DataFusionResult<Vec<RecordBatch>> {
    if num_groups == 0 {
        return Ok(Vec::new());
    }
    let num_aggs = aggs.len();
    let mut all_cols = Vec::with_capacity(schema.fields().len());
    all_cols.extend(key_arrays);
    for (agg_idx, kind) in aggs.iter().enumerate() {
        let emitted = emit_agg_arrays(kind, mode, slots, num_groups, num_aggs, agg_idx, store)?;
        all_cols.extend(emitted);
    }

    let full = RecordBatch::try_new(Arc::clone(schema), all_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    if num_groups <= OUTPUT_BATCH_ROWS {
        return Ok(vec![full]);
    }
    let mut out = Vec::with_capacity(num_groups.div_ceil(OUTPUT_BATCH_ROWS));
    let mut offset = 0;
    while offset < num_groups {
        let len = (num_groups - offset).min(OUTPUT_BATCH_ROWS);
        out.push(full.slice(offset, len));
        offset += len;
    }
    Ok(out)
}
