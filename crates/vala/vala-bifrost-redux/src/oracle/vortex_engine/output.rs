//! General aggregate [`RecordBatch`] emission for both `Final` and `Partial`
//! aggregate output schemas.

use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::datatypes::{DataType, SchemaRef, UnionMode};
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};

use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, emit_agg_arrays};
use super::german_str::{GermanStr, StrStore};
use super::merge::MergeContext;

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
    #[cfg(any(test, feature = "test-support"))]
    crate::storage::dictionary::diagnostics::record_aggregate_render(store.has_dicts());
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

/// Shares one pre-admitted output charge across all buffers of an immutable batch.
#[derive(Debug)]
struct OutputCharge(Arc<MemoryReservation>);

/// Arrow retains one handle per backing buffer, independent of slice count.
#[derive(Debug)]
struct BufferCharge {
    /// Keeps the entire output alive until the last shared buffer drops.
    _charge: Arc<MemoryReservation>,
    /// Buffer capacity reported to Arrow.
    bytes: usize,
}

impl arrow_buffer::MemoryReservation for BufferCharge {
    fn size(&self) -> usize {
        self.bytes
    }
    fn resize(&mut self, new_size: usize) {
        self.bytes = new_size;
    }
}

impl arrow_buffer::MemoryPool for OutputCharge {
    fn reserve(&self, size: usize) -> Box<dyn arrow_buffer::MemoryReservation> {
        Box::new(BufferCharge {
            _charge: Arc::clone(&self.0),
            bytes: size,
        })
    }
    fn available(&self) -> isize {
        0
    }
    fn used(&self) -> usize {
        self.0.size()
    }
    fn capacity(&self) -> usize {
        self.0.size()
    }
}

/// Reserves `batch.get_array_memory_size()` against `pool` and attaches the
/// [`MemoryReservation`] to `batch`'s backing buffers via [`RecordBatch::claim`]
/// so the charge stays live across downstream clones until every handle drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
/// output batch charge.
pub(crate) fn claim_batch_output_charge(
    batch: &RecordBatch,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<()> {
    let bytes = batch.get_array_memory_size();
    if bytes == 0 {
        return Ok(());
    }
    let charge = MemoryConsumer::new("VortexAggregateExec::output").register(pool);
    charge.try_grow(bytes)?;
    batch.claim(&OutputCharge(Arc::new(charge)));
    Ok(())
}

/// Tracks the out-of-line capacity of one Arrow byte view builder in append order.
#[derive(Clone, Copy)]
struct ViewBlocks {
    /// Capacity requested on the next rollover, before accounting for oversized values.
    next: usize,
    /// Unused bytes in the current block.
    remaining: usize,
}

impl ViewBlocks {
    /// Arrow doubles its 8 KiB seed before the first out-of-line append.
    fn for_type(dt: &DataType) -> Option<Self> {
        matches!(dt, DataType::Utf8View | DataType::BinaryView).then_some(Self {
            next: 16 * 1024,
            remaining: 0,
        })
    }

    /// Charges plain payloads by length and views by whole blocks, including
    /// unused tails. Values up to twelve bytes live in the view itself.
    fn append(blocks: &mut Option<Self>, len: usize) -> usize {
        let Some(blocks) = blocks else { return len };
        if len <= 12 {
            return 0;
        }
        if len <= blocks.remaining {
            blocks.remaining -= len;
            return 0;
        }
        let capacity = blocks.next.max(len);
        blocks.next = (blocks.next * 2).min(2 * 1024 * 1024);
        blocks.remaining = capacity - len;
        capacity
    }
}

/// A Union can encode any arm, but Arrow synthesizes nulls using its first arm.
#[derive(Clone, Copy)]
enum RowWidth {
    /// Lower bound for a value present in the key.
    Minimum,
    /// Encoded size of the null used to fill missing children.
    Null,
}

impl RowWidth {
    /// Includes validity markers and nested variable-length framing.
    fn bytes(self, dt: &DataType) -> usize {
        match dt {
            DataType::Null | DataType::Boolean => 2,
            DataType::FixedSizeBinary(n) => 1usize.saturating_add(usize::try_from(*n).unwrap_or(0)),
            DataType::Struct(fields) => fields.iter().fold(1usize, |bytes, field| {
                bytes.saturating_add(self.bytes(field.data_type()))
            }),
            DataType::Union(fields, _) => {
                let mut widths = fields.iter().map(|(_, f)| self.bytes(f.data_type()));
                let child = match self {
                    Self::Minimum => widths.min(),
                    Self::Null => widths.next(),
                };
                1usize.saturating_add(child.unwrap_or_default())
            }
            DataType::FixedSizeList(_, _) => 1,
            DataType::Dictionary(_, value) => self.bytes(value),
            DataType::RunEndEncoded(_, value) => {
                // Variable encoding starts with four eight-byte miniblocks,
                // then uses 32-byte blocks, each with a continuation byte.
                let len = self.bytes(value.data_type());
                if len <= 32 {
                    1 + len.div_ceil(8) * 9
                } else {
                    4usize.saturating_add(len.div_ceil(32).saturating_mul(33))
                }
            }
            _ => 1 + dt.primitive_width().unwrap_or(0),
        }
    }
}

/// One list payload or dense Union arm, accumulated across all key rows.
#[derive(Clone, Copy, Default)]
struct ChildPayload {
    /// Child rows supplied to this decoder.
    rows: usize,
    /// Child bytes after removing the variable-length block framing.
    bytes: usize,
    /// Longest unwrapped child, for run decoder capacity.
    longest: usize,
}

impl ChildPayload {
    /// Accumulates equal-width child rows without their parent framing.
    fn add_rows(&mut self, count: usize, width: usize) {
        self.rows = self.rows.saturating_add(count);
        self.bytes = self.bytes.saturating_add(count.saturating_mul(width));
        self.longest = self.longest.max(width);
    }
}

/// Counts list slots and dense arm counters in schema order, including nested arms.
fn payload_count(dt: &DataType) -> usize {
    match dt {
        DataType::List(f)
        | DataType::LargeList(f)
        | DataType::ListView(f)
        | DataType::LargeListView(f)
        | DataType::Map(f, _) => 1 + payload_count(f.data_type()),
        DataType::FixedSizeList(f, _) | DataType::RunEndEncoded(_, f) => {
            payload_count(f.data_type())
        }
        DataType::Dictionary(_, value) => payload_count(value),
        DataType::Struct(fields) => fields.iter().map(|f| payload_count(f.data_type())).sum(),
        DataType::Union(fields, mode) => {
            let arms = if *mode == UnionMode::Dense {
                fields.len()
            } else {
                0
            };
            arms + fields
                .iter()
                .map(|(_, f)| payload_count(f.data_type()))
                .sum::<usize>()
        }
        _ => 0,
    }
}

/// Walks default ascending Arrow rows without materializing nested child buffers.
/// Each nested reader skips its parent's block trailers on logical byte access.
struct EncodedRow<'a> {
    /// Reads a byte at a logical offset within this row.
    byte: &'a dyn Fn(usize) -> u8,
    /// Start of the next field or list element.
    offset: usize,
}

impl EncodedRow<'_> {
    /// Consumes one variable value and visits nested decoders using the parent codec.
    /// Four eight-byte blocks precede the full thirty-two-byte blocks.
    fn variable(&mut self, nested: Option<(&DataType, &mut [ChildPayload])>) -> usize {
        let start = self.offset + 1;
        self.offset = start;
        if (self.byte)(start - 1) != 2 {
            return 0;
        }
        let mut len = 0;
        loop {
            let width = if len < 32 { 8 } else { 32 };
            self.offset += width + 1;
            let trailer = (self.byte)(self.offset - 1);
            if trailer != u8::MAX {
                len += usize::from(trailer);
                break;
            }
            len += width;
        }
        if let Some((dt, payloads)) = nested
            && !payloads.is_empty()
        {
            let byte =
                |i: usize| (self.byte)(start + i + i.min(32) / 8 + i.saturating_sub(32) / 32);
            let mut child = EncodedRow {
                byte: &byte,
                offset: 0,
            };
            match dt {
                // Map encodes the two columns directly, without Struct validity.
                DataType::Map(entry, _) => {
                    let DataType::Struct(fields) = entry.data_type() else {
                        unreachable!("Arrow requires Struct map entries")
                    };
                    child.fields(fields.iter().map(|f| f.data_type()), payloads);
                }
                DataType::List(f)
                | DataType::LargeList(f)
                | DataType::ListView(f)
                | DataType::LargeListView(f)
                | DataType::RunEndEncoded(_, f) => child.field(f.data_type(), payloads),
                _ => unreachable!("nested variable codec"),
            }
        }
        len
    }

    /// Advances past exactly one field. Repeated children share their schema slots.
    ///
    /// # Panics
    /// A list requires its schema slot and a complete internally encoded row.
    fn field(&mut self, dt: &DataType, payloads: &mut [ChildPayload]) {
        match dt {
            DataType::List(_)
            | DataType::LargeList(_)
            | DataType::ListView(_)
            | DataType::LargeListView(_)
            | DataType::Map(_, _) => {
                let (payload, nested) = payloads.split_first_mut().expect("one slot per list");
                loop {
                    let len = self.variable(Some((dt, nested)));
                    if len == 0 {
                        break;
                    }
                    payload.add_rows(1, len);
                }
            }
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => {
                self.variable(None);
            }
            DataType::RunEndEncoded(_, _) => {
                self.variable(Some((dt, payloads)));
            }
            DataType::FixedSizeList(f, width) => {
                self.offset += 1;
                if (self.byte)(self.offset - 1) == 1 {
                    for _ in 0..*width {
                        self.field(f.data_type(), payloads);
                    }
                }
            }
            DataType::Dictionary(_, value) => self.field(value, payloads),
            DataType::Struct(fields) => {
                self.offset += 1;
                self.fields(fields.iter().map(|f| f.data_type()), payloads);
            }
            DataType::Union(fields, mode) => {
                let tag = (self.byte)(self.offset).cast_signed();
                self.offset += 1;
                let dense = *mode == UnionMode::Dense;
                let mut start = if dense { fields.len() } else { 0 };
                for (index, (id, f)) in fields.iter().enumerate() {
                    let end = start + payload_count(f.data_type());
                    if id == tag {
                        let child_start = self.offset;
                        self.field(f.data_type(), &mut payloads[start..end]);
                        if dense {
                            payloads[index].add_rows(1, self.offset - child_start);
                        }
                        break;
                    }
                    start = end;
                }
            }
            _ => self.offset += RowWidth::Minimum.bytes(dt),
        }
    }

    /// Assigns disjoint counters to sibling fields in row order.
    ///
    /// # Panics
    /// The counter slice must cover the same schema that encoded the row.
    fn fields<'a>(
        &mut self,
        fields: impl Iterator<Item = &'a DataType>,
        mut payloads: &mut [ChildPayload],
    ) {
        for dt in fields {
            let (current, rest) = payloads.split_at_mut(payload_count(dt));
            self.field(dt, current);
            payloads = rest;
        }
    }
}

/// Bounds construction memory for a sparse or dense Arrow `Union` column.
fn union_construction_bytes(
    fields: &arrow::datatypes::UnionFields,
    mode: UnionMode,
    rows: usize,
    encoded: usize,
    max_row: usize,
    payloads: &mut std::slice::Iter<'_, ChildPayload>,
) -> usize {
    // The per-arm vectors grow geometrically. All indices remain live
    // alongside one child slice vector, tags and dense offsets.
    let sparse = mode == UnionMode::Sparse;
    let tuples = rows
        .saturating_mul(2)
        .saturating_add(fields.len().saturating_mul(3));
    let scratch = tuples
        .saturating_mul(size_of::<(usize, &[u8])>())
        .saturating_add(rows.saturating_mul(
            size_of::<&[u8]>() + size_of::<i8>() + if sparse { 0 } else { size_of::<i32>() },
        ));
    // Dense tags precede nested slots. Missing rows come from null
    // parents (or converter scratch) and select the first arm.
    let mut arms = payloads.clone();
    let mut synthetic = rows;
    if !sparse {
        for arm in payloads.by_ref().take(fields.len()) {
            synthetic = synthetic.saturating_sub(arm.rows);
        }
    }
    fields
        .iter()
        .enumerate()
        .fold(scratch, |bytes, (index, (_, child))| {
            let dt = child.data_type();
            let (occupancy, encoded, longest) = if sparse {
                let null_width = RowWidth::Null.bytes(dt);
                (
                    rows,
                    encoded.saturating_add(rows.saturating_mul(null_width)),
                    max_row.max(null_width),
                )
            } else {
                let mut arm = arms.next().copied().unwrap_or_default();
                if index == 0 && synthetic > 0 {
                    arm.add_rows(synthetic, RowWidth::Null.bytes(dt));
                }
                (arm.rows, arm.bytes, arm.longest)
            };
            bytes.saturating_add(array_construction_bytes(
                dt, occupancy, encoded, longest, payloads,
            ))
        })
}

/// Bounds construction memory for a `RunEndEncoded` column.
fn run_end_construction_bytes(
    ends: &DataType,
    values: &DataType,
    rows: usize,
    encoded: usize,
    max_row: usize,
    payloads: &mut std::slice::Iter<'_, ChildPayload>,
) -> usize {
    // Arrow retains a Vec per run and seeds the next one with the
    // previous capacity. Doubling can reach twice the longest row.
    // Include the spare buffer, run indices, Vec headers and slices.
    let capacity = max_row.saturating_mul(2).max(8);
    let per_run = capacity.saturating_add(
        2 * (size_of::<Vec<u8>>() + size_of::<usize>() + size_of::<i64>()) + size_of::<&[u8]>(),
    );
    rows.saturating_add(1)
        .saturating_mul(per_run)
        .saturating_add(array_construction_bytes(
            ends, rows, encoded, max_row, payloads,
        ))
        .saturating_add(array_construction_bytes(
            values, rows, encoded, max_row, payloads,
        ))
}

/// Bounds array headers, aligned buffers, validity and child conversion space.
/// The encoded rows bound the shared variable payload separately. At each
/// list level Arrow also holds unwrapped child bytes, offsets and row slices
/// while recursively materializing child arrays.
fn array_construction_bytes(
    dt: &DataType,
    rows: usize,
    encoded: usize,
    max_row: usize,
    payloads: &mut std::slice::Iter<'_, ChildPayload>,
) -> usize {
    let backing = match dt {
        DataType::Utf8 | DataType::Binary => {
            rows.saturating_add(1).saturating_mul(size_of::<i32>())
        }
        DataType::LargeUtf8 | DataType::LargeBinary => {
            rows.saturating_add(1).saturating_mul(size_of::<i64>())
        }
        DataType::Utf8View | DataType::BinaryView => rows.saturating_mul(size_of::<u128>()),
        DataType::FixedSizeBinary(width) => {
            rows.saturating_mul(usize::try_from(*width).unwrap_or(usize::MAX))
        }
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::ListView(child)
        | DataType::LargeListView(child)
        | DataType::Map(child, _) => {
            // Synthetic nulls have no list children.
            let payload = payloads.next().copied().unwrap_or_default();
            rows.saturating_add(1)
                .saturating_mul(2 * size_of::<i64>())
                .saturating_add(payload.bytes)
                .saturating_add(
                    payload
                        .rows
                        .saturating_mul(size_of::<usize>() + size_of::<&[u8]>()),
                )
                .saturating_add(array_construction_bytes(
                    child.data_type(),
                    payload.rows,
                    payload.bytes,
                    payload.longest,
                    payloads,
                ))
        }
        DataType::FixedSizeList(child, width) => {
            // Even a null list expands to the declared number of children.
            let children = rows.saturating_mul(usize::try_from(*width).unwrap_or(usize::MAX));
            // The single encoded null row stays live with decoder buffers
            // and the expanded destination. Its slices share the same bytes.
            // A synthetic dense Union selects the first arm even when the
            // parent supplied only a null marker.
            let null_width = RowWidth::Null.bytes(child.data_type());
            let encoded = encoded.saturating_add(children.saturating_mul(null_width));
            let max_row = max_row.max(null_width);
            children
                .saturating_mul(2 * size_of::<&[u8]>())
                .saturating_add(array_construction_bytes(
                    child.data_type(),
                    children,
                    encoded,
                    max_row,
                    payloads,
                ))
        }
        DataType::Struct(fields) => fields.iter().fold(0usize, |bytes, child| {
            bytes.saturating_add(array_construction_bytes(
                child.data_type(),
                rows,
                encoded,
                max_row,
                payloads,
            ))
        }),
        DataType::Union(fields, mode) => {
            union_construction_bytes(fields, *mode, rows, encoded, max_row, payloads)
        }
        DataType::RunEndEncoded(ends, values) => run_end_construction_bytes(
            ends.data_type(),
            values.data_type(),
            rows,
            encoded,
            max_row,
            payloads,
        ),
        DataType::Dictionary(_, value) => {
            array_construction_bytes(value, rows, encoded, max_row, payloads)
        }
        _ => rows.saturating_mul(dt.primitive_width().unwrap_or(32)),
    };
    backing.saturating_add(rows.div_ceil(8)).saturating_add(256)
}

/// Arrow builds child codecs even for empty lists. Struct, union and dictionary
/// codecs encode a null array while retaining the child codecs' own null rows.
fn converter_scratch_bytes(dt: &DataType) -> usize {
    // Allow the null array, its encoded row and the owned copy to coexist.
    let null_field = |child: &DataType| {
        array_construction_bytes(child, 1, RowWidth::Null.bytes(child), 0, &mut [].iter())
            .saturating_mul(3)
            .saturating_add(converter_scratch_bytes(child))
    };
    match dt {
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::ListView(child)
        | DataType::LargeListView(child)
        | DataType::Map(child, _)
        | DataType::RunEndEncoded(_, child) => converter_scratch_bytes(child.data_type()),
        // Fixed-list decode constructs a null element even for zero rows.
        DataType::FixedSizeList(child, _) => null_field(child.data_type()),
        DataType::Struct(fields) => fields.iter().fold(0usize, |bytes, child| {
            bytes.saturating_add(null_field(child.data_type()))
        }),
        DataType::Union(fields, _) => fields.iter().fold(0usize, |bytes, (_, child)| {
            bytes.saturating_add(null_field(child.data_type()))
        }),
        DataType::Dictionary(_, value) => null_field(value),
        _ => 0,
    }
}

/// Resolves one scalar string/binary key's decoded byte contribution and
/// updates `scratch` with the largest compressed value seen so far.
///
/// # Errors
///
/// Propagates lazy dictionary resolution failures.
fn scalar_payload_bytes(
    store: &super::german_str::StrStore<'_>,
    key: GermanStr,
    blocks: &mut Option<ViewBlocks>,
    fp_scratch: &mut crate::oracle::vortex_scan::FrontCodedResolveScratch,
    scratch: &mut usize,
) -> DataFusionResult<usize> {
    let len = store.output_len(key, fp_scratch)?;
    if key.is_compressed_ref() {
        *scratch = (*scratch).max(len);
    }
    Ok(ViewBlocks::append(blocks, len))
}

/// Sums per-column Arrow array construction and row-converter scratch bytes
/// across `ctx.output_schema`.
fn schema_construction_bytes(
    ctx: &MergeContext<'_>,
    rows: usize,
    encoded: usize,
    max_row: usize,
    payloads: &[ChildPayload],
) -> usize {
    // Keep mandatory sibling bytes out of run bounds.
    let minimum = if ctx.arrow_rows {
        ctx.output_schema
            .fields()
            .iter()
            .take(ctx.num_key_cols)
            .fold(0usize, |sum, field| {
                sum.saturating_add(RowWidth::Minimum.bytes(field.data_type()))
            })
    } else {
        0
    };
    let mut bytes = 0usize;
    let mut counters = payloads.iter();
    for (index, field) in ctx.output_schema.fields().iter().enumerate() {
        let dt = field.data_type();
        let siblings = if ctx.arrow_rows && index < ctx.num_key_cols {
            bytes = bytes.saturating_add(converter_scratch_bytes(dt));
            minimum.saturating_sub(RowWidth::Minimum.bytes(dt))
        } else {
            0
        };
        bytes = bytes.saturating_add(array_construction_bytes(
            dt,
            rows,
            encoded.saturating_sub(rows.saturating_mul(siblings)),
            max_row.saturating_sub(siblings),
            &mut counters,
        ));
    }
    bytes
}

/// Accumulates byte-extrema (`MinBytes`/`MaxBytes`) output payload bytes and
/// updates `gather_width` and `scratch` for all aggregate columns.
///
/// # Errors
///
/// Propagates lazy dictionary resolution failures.
fn agg_extrema_payload_bytes(
    ctx: &MergeContext<'_>,
    slots: &[AccSlot],
    fp_scratch: &mut crate::oracle::vortex_scan::FrontCodedResolveScratch,
    scratch: &mut usize,
    gather_width: &mut usize,
) -> DataFusionResult<usize> {
    let mut payload = 0usize;
    for (i, agg) in ctx.aggs.iter().enumerate() {
        if let AggKind::MinBytes { data_type, .. } | AggKind::MaxBytes { data_type, .. } = agg {
            *gather_width = (*gather_width).max(size_of::<GermanStr>());
            let mut blocks = ViewBlocks::for_type(data_type);
            for slot in slots.iter().skip(i).step_by(ctx.aggs.len()) {
                let key = GermanStr::from_u64_pair(slot.lo, slot.hi);
                payload = payload.saturating_add(scalar_payload_bytes(
                    ctx.store,
                    key,
                    &mut blocks,
                    fp_scratch,
                    scratch,
                )?);
            }
        }
    }
    Ok(payload)
}

/// Scans output `keys` to compute decoded payload bytes, encoded row-bytes
/// totals, max encoded row width, compressed decode scratch, and per-column
/// child payload statistics.
///
/// # Errors
///
/// Propagates lazy dictionary resolution failures.
fn scan_key_payload_metrics(
    ctx: &MergeContext<'_>,
    keys: impl IntoIterator<Item = GermanStr>,
    columns: &mut [Option<ViewBlocks>; 64],
    payloads: &mut [ChildPayload],
    fp_scratch: &mut crate::oracle::vortex_scan::FrontCodedResolveScratch,
) -> DataFusionResult<(usize, usize, usize, usize)> {
    let key_types = || {
        ctx.output_schema
            .fields()
            .iter()
            .take(ctx.num_key_cols)
            .map(|f| f.data_type())
    };
    let mut payload = 0usize;
    let mut scratch = 0usize;
    let mut encoded = 0usize;
    let mut max_row = 0usize;
    for key in keys {
        if ctx.arrow_rows {
            let len = if payloads.is_empty() {
                ctx.store.output_len(key, fp_scratch)?
            } else {
                ctx.store.try_with_bytes(key, fp_scratch, |row| {
                    let Some(row) = row else { return 0 };
                    EncodedRow {
                        byte: &|i| row[i],
                        offset: 0,
                    }
                    .fields(key_types(), payloads);
                    row.len()
                })?
            };
            encoded = encoded.saturating_add(len);
            max_row = max_row.max(len);
            if key.is_inline_or_null() {
                payload = payload
                    .saturating_add(size_of::<([u8; super::german_str::INLINE_STR_MAX], usize)>());
            }
        } else if key.is_composite_key() {
            ctx.store.visit_composite_lengths(key, |i, len| {
                payload = payload.saturating_add(ViewBlocks::append(&mut columns[i], len));
            });
        } else {
            payload = payload.saturating_add(scalar_payload_bytes(
                ctx.store,
                key,
                &mut columns[0],
                fp_scratch,
                &mut scratch,
            )?);
        }
    }
    Ok((payload, scratch, encoded, max_row))
}

/// Reserves construction space before decoding, then transfers the reconciled
/// charge to the shared buffers. A failed build drops its reservation locally.
///
/// # Errors
/// Propagates pool refusal, dictionary resolution and emission errors.
pub(crate) fn emit_admitted(
    output: Option<&MemoryReservation>,
    ctx: &MergeContext<'_>,
    rows: usize,
    keys: impl IntoIterator<Item = GermanStr>,
    slots: &[AccSlot],
    build: impl FnOnce() -> DataFusionResult<Vec<RecordBatch>>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let Some(output) = output else {
        return build();
    };
    let mut fp_scratch = ctx.store.resolution_scratch();
    // Composite keys encode up to 64 string columns in validity-mask order.
    let mut columns = [None; 64];
    let mut string_columns = 0;
    for (column, field) in columns.iter_mut().zip(
        ctx.output_schema
            .fields()
            .iter()
            .take(ctx.num_key_cols)
            .filter(|f| super::key_layout::is_str_or_bin_type(f.data_type())),
    ) {
        string_columns += 1;
        *column = ViewBlocks::for_type(field.data_type());
    }
    let count: usize = if ctx.arrow_rows {
        ctx.output_schema
            .fields()
            .iter()
            .take(ctx.num_key_cols)
            .map(|f| payload_count(f.data_type()))
            .sum()
    } else {
        0
    };
    let charge = output.split(0);
    if count > 0 {
        charge.try_grow(count.saturating_mul(size_of::<ChildPayload>()))?;
    }
    let mut payloads = vec![ChildPayload::default(); count];
    let (mut payload, mut scratch, encoded, max_row) =
        scan_key_payload_metrics(ctx, keys, &mut columns, &mut payloads, &mut fp_scratch)?;
    // String keys gather one handle per row. Mixed layouts also gather
    // packed fixed words. Byte extrema reuse this space after key decoding.
    let mut gather_width = if ctx.arrow_rows {
        // Parsed rows stream into Arrow's slice vector without a second row list.
        size_of::<GermanStr>() + size_of::<&[u8]>()
    } else if string_columns == 0 {
        0
    } else if string_columns < ctx.num_key_cols {
        size_of::<GermanStr>() + size_of::<u128>()
    } else {
        size_of::<GermanStr>()
    };
    payload = payload.saturating_add(agg_extrema_payload_bytes(
        ctx,
        slots,
        &mut fp_scratch,
        &mut scratch,
        &mut gather_width,
    )?);
    let bytes = payload
        .saturating_add(encoded)
        .saturating_add(scratch)
        .saturating_add(rows.saturating_mul(gather_width))
        .saturating_add(schema_construction_bytes(
            ctx, rows, encoded, max_row, &payloads,
        ));
    drop(payloads);
    charge.try_resize(bytes)?;
    let slices = build()?;
    if let Some(first) = slices.first() {
        charge.try_resize(first.get_array_memory_size())?;
        first.claim(&OutputCharge(Arc::new(charge)));
    }
    Ok(slices)
}

/// Two view columns sharing a dictionary value still allocate separate blocks.
#[test]
fn composite_views_refuse_before_build() {
    use super::agg_state::ScatterSpec;
    use super::german_str::{SharedBorrowedDictRegistry, StrArena};
    use super::memory::IngestReservationPool;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
    use arrow::datatypes::{Field, Schema};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{
        GreedyMemoryPool, MemoryConsumer, MemoryPool, UnboundedMemoryPool,
    };

    let dict_pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let registry = SharedBorrowedDictRegistry::new(&dict_pool, false);
    let (handle, _) = registry
        .register_constant(&[b'x'; 13])
        .expect("dictionary entry");
    let dicts = registry.freeze().expect("frozen dictionary");
    let mut arena = StrArena::new();
    let mut record = vec![0b11];
    record.extend(handle.to_le_bytes());
    record.extend(handle.to_le_bytes());
    let key = GermanStr::from_composite_bytes_in_arena(&record, 0, 2, [0; 4], &mut arena);
    let schema = Arc::new(Schema::new(vec![
        Field::new("a", DataType::Utf8View, false),
        Field::new("b", DataType::BinaryView, false),
    ]));
    let ctx = MergeContext {
        aggs: &[],
        scatter_spec: &ScatterSpec::build(&[]),
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 2,
        arrow_rows: false,
        store: &StrStore::single(dicts.as_slice(), arena.as_slice()),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        output_schema: &schema,
        ingest_res: &IngestReservationPool::default(),
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(24 * 1024));
    let output = MemoryConsumer::new("composite output").register(&pool);
    let result = emit_admitted(Some(&output), &ctx, 1, [key], &[], || {
        panic!("unadmitted builders")
    });
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);
}

#[cfg(test)]
mod tests {
    use super::super::agg_state::ScatterSpec;
    use super::super::german_str::{BorrowedDict, StrArena, tests::make_onpair_dict};
    use super::super::key_layout::decode_german_str_array;
    use super::super::memory::IngestReservationPool;
    use super::*;
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
    use arrow::datatypes::{Field, Schema};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};

    /// Three independent words exceed packed key width even without string columns.
    #[test]
    fn row_bytes_count_admits_before_gather() {
        use arrow::array::UInt64Array;
        const ROWS: usize = 1024;
        let arrays: Vec<ArrayRef> = (0..3)
            .map(|i| {
                Arc::new(UInt64Array::from_iter_values(
                    (0..ROWS as u64).map(|r| r + i),
                )) as ArrayRef
            })
            .collect();
        row_bytes_output(&arrays, &[(61952, false), (128 * 1024, true)]);
    }

    /// A list decoder keeps the encoded child bytes live while building its string array.
    #[test]
    fn nested_row_bytes_count_admits_before_decode() {
        use arrow::array::{ListBuilder, StringBuilder};
        let mut list = ListBuilder::new(StringBuilder::new());
        list.values().append_value("x".repeat(64 * 1024));
        list.append(true);
        // The middle budget covers the output alone, but not the concurrent child copy.
        row_bytes_output(
            &[Arc::new(list.finish())],
            &[(4096, false), (96 * 1024, false), (512 * 1024, true)],
        );
    }

    /// Empty lists still construct a struct codec with a full-width null row.
    #[test]
    fn empty_list_admits_struct_converter_before_gather() {
        use arrow::array::{ListArray, new_empty_array};
        let child =
            DataType::Struct(vec![Field::new("x", DataType::FixedSizeBinary(65536), true)].into());
        let list = ListArray::new(
            Arc::new(Field::new("item", child.clone(), true)),
            arrow_buffer::OffsetBuffer::new_zeroed(1),
            new_empty_array(&child),
            None,
        );
        row_bytes_output(&[Arc::new(list)], &[(4096, false), (512 * 1024, true)]);
    }

    /// An empty child collection still decodes a fixed list's null element.
    #[test]
    fn empty_list_admits_fixed_list_null_element_before_gather() {
        use arrow::array::{ListArray, new_empty_array};
        for width in [1, 2048] {
            let child = DataType::FixedSizeList(
                Arc::new(Field::new("x", DataType::FixedSizeBinary(65536), true)),
                width,
            );
            let list = ListArray::new(
                Arc::new(Field::new("item", child.clone(), true)),
                arrow_buffer::OffsetBuffer::new_zeroed(1),
                new_empty_array(&child),
                None,
            );
            let other = arrow::array::Int64Array::from(vec![42]);
            row_bytes_output(
                &[Arc::new(list.clone()), Arc::new(other)],
                &[(4096, false), (512 * 1024, true)],
            );
            let budgets = [(4096, false), (512 * 1024, true)];
            let text = Arc::new(arrow::array::StringArray::from(vec!["x"])) as ArrayRef;
            let list = Arc::new(list) as ArrayRef;
            row_bytes_output(std::slice::from_ref(&list), &budgets);
            row_bytes_output(&[list.clone(), text.clone()], &budgets);
            let nested = ListArray::new(
                Arc::new(Field::new("inner", list.data_type().clone(), true)),
                arrow_buffer::OffsetBuffer::from_lengths([1]),
                list,
                None,
            );
            row_bytes_output(&[text, Arc::new(nested)], &budgets);
            let empty = ListArray::new(
                Arc::new(Field::new("item", child.clone(), true)),
                arrow_buffer::OffsetBuffer::new_zeroed(10),
                new_empty_array(&child),
                None,
            );
            row_bytes_output(
                &[
                    Arc::new(empty),
                    Arc::new(arrow::array::Int64Array::from_iter_values(0..10)),
                ],
                &budgets,
            );
        }
    }

    /// Null fixed lists synthesize full run values from a short list marker.
    #[test]
    fn null_fixed_list_admits_run_buffers_before_gather() {
        use arrow::array::{ListArray, new_null_array};
        let runs = DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new("values", DataType::FixedSizeBinary(65536), true)),
        );
        let child = DataType::FixedSizeList(Arc::new(Field::new("x", runs, true)), 1);
        let list = ListArray::new(
            Arc::new(Field::new("item", child.clone(), true)),
            arrow_buffer::OffsetBuffer::from_lengths([1]),
            new_null_array(&child, 1),
            None,
        );
        row_bytes_output(&[Arc::new(list)], &[(288 * 1024, false), (1 << 20, true)]);
    }

    /// Sparse decoding supplies a full null run to the inactive arm.
    #[test]
    fn sparse_union_admits_inactive_run_before_gather() {
        use arrow::array::{Int8Array, UnionArray, new_null_array};
        let runs = DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new("values", DataType::FixedSizeBinary(65536), true)),
        );
        let fields = arrow::datatypes::UnionFields::try_new(
            [0, 1],
            [
                Field::new("active", DataType::Int8, true),
                Field::new("inactive", runs.clone(), true),
            ],
        )
        .expect("fields");
        let union = UnionArray::try_new(
            fields,
            vec![0].into(),
            None,
            vec![Arc::new(Int8Array::from(vec![7])), new_null_array(&runs, 1)],
        )
        .expect("sparse union");
        row_bytes_output(&[Arc::new(union)], &[(288 * 1024, false), (1 << 20, true)]);
    }

    /// Selects the first dense arm in row order, optionally leaving a second arm unused.
    fn dense_union(values: ArrayRef, inactive: Option<DataType>) -> ArrayRef {
        let mut children = vec![values];
        if let Some(dt) = inactive {
            children.push(arrow::array::new_empty_array(&dt));
        }
        let fields = arrow::datatypes::UnionFields::try_new(
            0..i8::try_from(children.len()).expect("small fixture"),
            children
                .iter()
                .map(|a| Field::new("value", a.data_type().clone(), true)),
        )
        .expect("fields");
        let rows = children[0].len();
        let offsets: Vec<_> = (0..i32::try_from(rows).expect("small fixture")).collect();
        Arc::new(
            arrow::array::UnionArray::try_new(
                fields,
                vec![0; rows].into(),
                Some(offsets.into()),
                children,
            )
            .expect("dense union"),
        )
    }

    /// Field indices and temporary child slices coexist during conversion.
    #[test]
    fn dense_union_admits_decode_scratch_before_gather() {
        let values = arrow::array::Int32Array::from_iter_values(0..4096);
        row_bytes_output(
            &[dense_union(Arc::new(values), None)],
            &[(352 * 1024, false), (1 << 20, true)],
        );

        let narrow = Arc::new(arrow::array::Int8Array::from(vec![7; 4096]));
        let wide = DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Int64, true)), 64);
        row_bytes_output(&[dense_union(narrow, Some(wide))], &[(1 << 20, true)]);
    }

    /// A wide binary row must not set the buffer capacity of the narrow runs.
    #[test]
    fn dense_union_isolates_run_buffer_capacity() {
        use arrow::array::{BinaryArray, Int32Array, RunArray, UnionArray};
        use arrow::datatypes::{Int32Type, UnionFields};

        let wide = vec![7; 256 * 1024];
        let binary = BinaryArray::from(vec![wide.as_slice()]);
        let ends = Int32Array::from_iter_values(1..=4095);
        let runs = RunArray::<Int32Type>::try_new(&ends, &ends).expect("one value per run");
        let children: Vec<ArrayRef> = vec![Arc::new(binary), Arc::new(runs)];
        let fields = UnionFields::try_new(
            [0, 1],
            children
                .iter()
                .map(|a| Field::new("value", a.data_type().clone(), true)),
        )
        .expect("fields");
        let mut tags = vec![1; 4096];
        tags[0] = 0;
        let offsets: Vec<_> = std::iter::once(0).chain(0..4095).collect();
        let union = UnionArray::try_new(fields, tags.into(), Some(offsets.into()), children)
            .expect("dense union");
        row_bytes_output(&[Arc::new(union)], &[(1 << 20, false), (4 << 20, true)]);
    }

    /// A flattened Map entry must fund the nested list destination before gathering.
    #[test]
    fn map_admits_nested_list_before_gather() {
        use arrow::array::{
            Array as _, FixedSizeBinaryBuilder, Int8Array, ListArray, MapArray, StructArray,
        };
        use arrow_buffer::OffsetBuffer;

        let mut binary = FixedSizeBinaryBuilder::with_capacity(1, 65536);
        binary.append_value(vec![7; 65536]).expect("fixed width");
        let list = ListArray::new(
            Arc::new(Field::new("item", DataType::FixedSizeBinary(65536), false)),
            OffsetBuffer::from_lengths([1]),
            Arc::new(binary.finish()),
            None,
        );
        let entries = StructArray::from(vec![
            (
                Arc::new(Field::new("key", DataType::Int8, false)),
                Arc::new(Int8Array::from(vec![1])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("value", list.data_type().clone(), false)),
                Arc::new(list) as ArrayRef,
            ),
        ]);
        let map = MapArray::new(
            Arc::new(Field::new("entries", entries.data_type().clone(), false)),
            OffsetBuffer::from_lengths([1]),
            entries,
            None,
            false,
        );
        row_bytes_output(&[Arc::new(map)], &[(192 * 1024, false), (1 << 20, true)]);
    }

    /// Both composite encodings retain the wide field in each list element.
    #[test]
    fn composite_list_admits_one_wide_child() {
        use arrow::array::{FixedSizeBinaryBuilder, ListArray, StructArray};
        let mut binary = FixedSizeBinaryBuilder::with_capacity(1, 65536);
        binary.append_value(vec![7; 65536]).expect("fixed width");
        let values = Arc::new(binary.finish()) as ArrayRef;
        let structure = StructArray::from(vec![(
            Arc::new(Field::new("x", DataType::FixedSizeBinary(65536), true)),
            values.clone(),
        )]);
        for child in [
            dense_union(values.clone(), None),
            dense_union(values, Some(DataType::Int8)),
            Arc::new(structure),
        ] {
            let list = ListArray::new(
                Arc::new(Field::new("item", child.data_type().clone(), true)),
                arrow_buffer::OffsetBuffer::from_lengths([1]),
                child,
                None,
            );
            row_bytes_output(&[Arc::new(list)], &[(4096, false), (1 << 20, true)]);
        }
    }

    /// Each run inherits the capacity established by the first large value.
    #[test]
    fn run_buffers_are_admitted_before_gather() {
        use arrow::array::{Int32Array, RunArray, StringArray};
        use arrow::datatypes::Int32Type;
        let ends = Int32Array::from_iter_values(1..=64);
        let values = StringArray::from_iter_values(
            std::iter::once("x".repeat(65536)).chain((1..64).map(|i| i.to_string())),
        );
        let runs = RunArray::<Int32Type>::try_new(&ends, &values).expect("valid runs");
        row_bytes_output(&[Arc::new(runs)], &[(4 << 20, false), (16 << 20, true)]);
    }

    /// A wide fixed binary value occupies one child slot in the list.
    #[test]
    fn fixed_binary_list_admits_one_wide_child() {
        use arrow::array::{FixedSizeBinaryBuilder, ListBuilder};
        let mut list = ListBuilder::new(FixedSizeBinaryBuilder::with_capacity(1, 65536));
        list.values()
            .append_value(vec![7; 65536])
            .expect("fixed width");
        list.append(true);
        row_bytes_output(
            &[Arc::new(list.finish())],
            &[(4096, false), (1 << 20, true)],
        );
    }

    /// Checks admission before gathering keys, the round trip and full pool settlement.
    fn row_bytes_output(arrays: &[ArrayRef], budgets: &[(usize, bool)]) {
        use super::super::key_layout::KeyLayout;
        use arrow::array::Int64Array;
        let rows = arrays[0].len();
        let fields: Vec<_> = arrays
            .iter()
            .enumerate()
            .map(|(i, array)| {
                (
                    i,
                    Arc::new(Field::new(
                        format!("k{i}"),
                        array.data_type().clone(),
                        false,
                    )),
                )
            })
            .collect();
        let KeyLayout::RowBytes(layout) = KeyLayout::choose(&fields) else {
            panic!("expected row encoding")
        };
        assert!(layout.composite.is_none());
        let encoded = layout
            .converter()
            .expect("converter")
            .convert_columns(arrays)
            .expect("rows");
        let mut arena = StrArena::new();
        let keys: Vec<_> = (0..rows)
            .map(|i| GermanStr::from_bytes_in_arena(encoded.row(i).as_ref(), &mut arena))
            .collect();
        let aggs = [AggKind::CountStar];
        let mut count = AccSlot::init(&aggs[0]);
        count.add_count(1);
        let slots = vec![count; rows];
        let mut columns = layout.fields.clone();
        columns.push(Arc::new(Field::new("n", DataType::Int64, false)));
        let schema = Arc::new(Schema::new(columns));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &ScatterSpec::build(&aggs),
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: arrays.len(),
            arrow_rows: true,
            store: &StrStore::single(&[], arena.as_slice()),
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            output_schema: &schema,
            ingest_res: &IngestReservationPool::default(),
        };
        for &(limit, fits) in budgets {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let output = MemoryConsumer::new("row output").register(&pool);
            let result = emit_admitted(
                Some(&output),
                &ctx,
                rows,
                keys.iter().copied(),
                &slots,
                || {
                    assert!(fits, "gather started before admission");
                    let gathered = keys.clone();
                    build_output_batches(
                        &schema,
                        layout.decode_keys(&gathered, ctx.store)?,
                        &aggs,
                        ctx.mode,
                        &slots,
                        rows,
                        ctx.store,
                    )
                },
            );
            if fits {
                let batches = result.expect("admitted");
                assert_eq!(&batches[0].columns()[..arrays.len()], arrays);
                assert_eq!(
                    batches[0].column(arrays.len()).as_ref(),
                    &Int64Array::from(vec![1; rows]) as &dyn arrow::array::Array
                );
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// Exercises the construction boundary with a string key and count.
    fn string_output(store: &StrStore<'_>, keys: &[GermanStr], limit: usize, refuse: bool) {
        let aggs = [AggKind::CountStar];
        let schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, false),
            Field::new("n", DataType::Int64, false),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &ScatterSpec::build(&aggs),
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store,
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            output_schema: &schema,
            ingest_res: &IngestReservationPool::default(),
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let output = MemoryConsumer::new("string output").register(&pool);
        let slots = vec![AccSlot::init(&aggs[0]); keys.len()];
        let result = emit_admitted(
            Some(&output),
            &ctx,
            keys.len(),
            keys.iter().copied(),
            &slots,
            || {
                assert!(!refuse, "decoder ran before admission");
                let array = decode_german_str_array(&DataType::Utf8, keys, store)?;
                assert_eq!(array.to_data().buffers()[1].capacity(), 8193);
                build_output_batches(
                    &schema,
                    vec![array],
                    &aggs,
                    ctx.mode,
                    &slots,
                    keys.len(),
                    store,
                )
            },
        );
        if refuse {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
        } else {
            assert_eq!(
                result.expect("exact payload fits")[0].num_rows(),
                keys.len()
            );
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// The final byte fits without doubling the first value's backing.
    #[test]
    fn plain_output_sizes_payload_before_append() {
        let mut arena = StrArena::new();
        let keys = [
            GermanStr::from_bytes_in_arena(&[b'x'; 8192], &mut arena),
            GermanStr::from_bytes_in_arena(b"y", &mut arena),
        ];
        let store = StrStore::single(&[], arena.as_slice());
        string_output(&store, &keys, 8193 + 3 * 4 + 2 * 8 - 1, true);
        string_output(&store, &keys, 9 * 1024, false);
    }

    /// A grant covering only the destination must refuse before expansion.
    #[test]
    fn compressed_output_refuses_before_decode() {
        let value = "x".repeat(8193);
        let dict = make_onpair_dict(&[Some(&value)]);
        let key = GermanStr::from_compressed_dict_entry(dict.token_bytes_at(0), 0, 0);
        let dicts = [BorrowedDict::Compressed(Arc::new(dict))];
        let store = StrStore::single(&dicts, &[]);
        string_output(&store, &[key], 9 * 1024, true);
        string_output(&store, &[key], 17 * 1024, false);
    }
}
