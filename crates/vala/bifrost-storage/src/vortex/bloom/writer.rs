// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Writers for the `wyrd.bloom.v2` (default) and `wyrd.bloom.v1` (test-only) layouts.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt;
use parquet::bloom_filter::Sbbf;
use vortex::array::ArrayRef;
use vortex::array::ExecutionCtx;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ExtensionArray;
use vortex::array::arrays::FixedSizeListArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::arrays::extension::ExtensionArrayExt;
use vortex::array::arrays::fixed_size_list::FixedSizeListArraySlotsExt;
use vortex::array::dtype::DType;
use vortex::array::dtype::FieldPath;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_err;
use vortex::layout::LayoutParts;
use vortex::layout::LayoutRef;
use vortex::layout::LayoutStrategy;
use vortex::layout::LayoutWriterContext;
use vortex::layout::VTable;
use vortex::layout::layout_children;
use vortex::layout::segments::SegmentSinkRef;
use vortex::layout::sequence::SendableSequentialStream;
use vortex::layout::sequence::SequencePointer;
use vortex::layout::sequence::SequentialStreamAdapter;
use vortex::layout::sequence::SequentialStreamExt;
use vortex::session::VortexSession;

use crate::vortex::bloom::ALGORITHM_V1;
use crate::vortex::bloom::BLOOM_V2_BLOCK_ROWS;
use crate::vortex::bloom::BLOOM_V2_MAX_PACKED_BYTES;
use crate::vortex::bloom::BLOOM_V2_SUMMARY_INITIAL_BYTES;
use crate::vortex::bloom::BloomBlock;
use crate::vortex::bloom::BloomData;
use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::BloomValue;
use crate::vortex::bloom::PACKED_HEADER_BYTES;
use crate::vortex::bloom::PACKED_MAGIC;
use crate::vortex::bloom::WyrdBloom;
use crate::vortex::bloom::filter_bytes;
use crate::vortex::edition::BloomColumn;

/// Writes one column as a `wyrd.bloom.v2` layout over the data layout `child` writes.
///
/// Incoming chunks are streamed directly into a bounded-memory accumulator that maintains one
/// file-level summary split-block Bloom filter and coarse sub-block filters covering at most
/// [`BLOOM_V2_BLOCK_ROWS`] rows each. At EOF all filters are folded to the configured
/// false-positive probability and written as **at most one packed segment** following the data
/// child in the file.
pub struct WyrdBloomStrategy {
    field_id: i32,
    fpp: f64,
    child: Arc<dyn LayoutStrategy>,
}

impl WyrdBloomStrategy {
    /// A Bloom v2 writer for the column with `field_id`, sizing filters for `fpp`, around `child`.
    ///
    /// # Errors
    ///
    /// Returns an error if `fpp` is not in `(0, 1)` or a block's filter would exceed the maximum
    /// filter length.
    pub fn new(field_id: i32, fpp: f64, child: Arc<dyn LayoutStrategy>) -> VortexResult<Self> {
        Ok(Self::from_column(
            &BloomColumn::try_new(FieldPath::root(), field_id, fpp)?,
            child,
        ))
    }

    /// A Bloom v2 writer for `column`, whose parameters are already validated, around `child`.
    #[must_use]
    pub fn from_column(column: &BloomColumn, child: Arc<dyn LayoutStrategy>) -> Self {
        Self {
            field_id: column.field_id,
            fpp: column.fpp,
            child,
        }
    }
}

/// One completed coarse block before assembly into the packed segment.
struct CompletedBlock {
    start: u64,
    count: u64,
    values: u64,
    /// Folded `Sbbf` bitset bytes for this block, or `None` when the block has no non-null values
    /// or its per-block bitset was dropped to stay within [`BLOOM_V2_MAX_PACKED_BYTES`].
    bitset: Option<Vec<u8>>,
}

/// Bounded-memory streaming accumulator for one `wyrd.bloom.v2` column.
///
/// Keeps at most one active summary filter (`<= BLOOM_V2_SUMMARY_INITIAL_BYTES`), one active
/// sub-block filter, and completed sub-block bitsets capped so the packed output never exceeds
/// [`BLOOM_V2_MAX_PACKED_BYTES`].
struct BloomV2Accumulator {
    kind: BloomType,
    fpp: f64,
    summary_initial_bytes: usize,
    block_initial_bytes: usize,
    total_rows: u64,
    total_values: u64,
    summary: Option<Sbbf>,
    current_start: u64,
    current_rows: u64,
    current_values: u64,
    current_filter: Option<Sbbf>,
    completed_blocks: Vec<CompletedBlock>,
    retained_block_bytes: usize,
    drop_block_bitsets: bool,
}

impl BloomV2Accumulator {
    fn try_new(kind: BloomType, fpp: f64) -> VortexResult<Self> {
        let block_initial_bytes = filter_bytes(BLOOM_V2_BLOCK_ROWS as u64, fpp)?;
        let summary_initial_bytes = filter_bytes(BLOOM_V2_BLOCK_ROWS as u64 * 4, fpp)
            .unwrap_or(BLOOM_V2_SUMMARY_INITIAL_BYTES)
            .min(BLOOM_V2_SUMMARY_INITIAL_BYTES);
        Ok(Self {
            kind,
            fpp,
            summary_initial_bytes,
            block_initial_bytes,
            total_rows: 0,
            total_values: 0,
            summary: None,
            current_start: 0,
            current_rows: 0,
            current_values: 0,
            current_filter: None,
            completed_blocks: Vec::new(),
            retained_block_bytes: 0,
            drop_block_bitsets: false,
        })
    }

    /// Streams one incoming chunk into the summary and coarse block filters.
    fn push_chunk(&mut self, chunk: &ArrayRef, exec: &mut ExecutionCtx) -> VortexResult<()> {
        let len = chunk.len();
        if len == 0 {
            return Ok(());
        }
        let valid = chunk.validity()?.execute_mask(len, exec)?;
        let values = (valid.true_count() > 0)
            .then(|| ChunkValues::try_new(self.kind, chunk, exec))
            .transpose()?;

        let mut offset = 0usize;
        while offset < len {
            let remaining_in_block =
                BLOOM_V2_BLOCK_ROWS - usize::try_from(self.current_rows).unwrap_or(0);
            let take = (len - offset).min(remaining_in_block);
            let end = offset + take;

            if let Some(values) = values.as_ref() {
                for idx in offset..end {
                    if valid.value(idx) {
                        let summary = self.summary.get_or_insert_with(|| {
                            Sbbf::new_with_num_of_bytes(self.summary_initial_bytes)
                        });
                        if self.drop_block_bitsets {
                            values.with_bytes(idx, |bytes| {
                                summary.insert(bytes);
                            });
                        } else {
                            let block = self.current_filter.get_or_insert_with(|| {
                                Sbbf::new_with_num_of_bytes(self.block_initial_bytes)
                            });
                            values.with_bytes(idx, |bytes| {
                                summary.insert(bytes);
                                block.insert(bytes);
                            });
                        }
                        self.current_values += 1;
                        self.total_values += 1;
                    }
                }
            }

            self.current_rows += take as u64;
            self.total_rows += take as u64;
            offset = end;

            if self.current_rows == BLOOM_V2_BLOCK_ROWS as u64 {
                self.finish_current_block()?;
            }
        }
        Ok(())
    }

    /// Folds and records the active coarse block, enforcing the packed-size memory ceiling.
    fn finish_current_block(&mut self) -> VortexResult<()> {
        if self.current_rows == 0 {
            return Ok(());
        }
        let bitset = match self.current_filter.take() {
            Some(mut filter) if !self.drop_block_bitsets => {
                filter.fold_to_target_fpp(self.fpp);
                let mut bytes = Vec::new();
                filter
                    .write_bitset(&mut bytes)
                    .map_err(|err| vortex_err!("Failed to write Bloom v2 block filter: {err}"))?;
                let next_retained = self.retained_block_bytes.saturating_add(bytes.len());
                // Reserve room for header + summary so memory stays strictly bounded.
                let block_budget = BLOOM_V2_MAX_PACKED_BYTES
                    .saturating_sub(PACKED_HEADER_BYTES + self.summary_initial_bytes);
                if next_retained > block_budget {
                    // Drop retained per-block bitsets and fall back to file-level summary only.
                    self.drop_block_bitsets = true;
                    self.retained_block_bytes = 0;
                    for block in &mut self.completed_blocks {
                        block.bitset = None;
                    }
                    None
                } else {
                    self.retained_block_bytes = next_retained;
                    Some(bytes)
                }
            }
            _ => None,
        };
        self.completed_blocks.push(CompletedBlock {
            start: self.current_start,
            count: self.current_rows,
            values: self.current_values,
            bitset,
        });
        self.current_start = self.total_rows;
        self.current_rows = 0;
        self.current_values = 0;
        Ok(())
    }

    /// Finalizes the accumulator into the optional packed segment and block directory.
    fn finish(mut self) -> VortexResult<(Option<ByteBuffer>, usize, Vec<BloomBlock>)> {
        self.finish_current_block()?;

        if self.total_values == 0 {
            let blocks = self
                .completed_blocks
                .into_iter()
                .map(|block| BloomBlock {
                    start: block.start,
                    count: block.count,
                    values: 0,
                    bitset_offset: 0,
                    bitset_length: 0,
                })
                .collect();
            return Ok((None, 0, blocks));
        }

        let mut summary = self
            .summary
            .ok_or_else(|| vortex_err!("Bloom v2 summary missing for non-empty column"))?;
        summary.fold_to_target_fpp(self.fpp);
        let mut summary_bytes = Vec::new();
        summary
            .write_bitset(&mut summary_bytes)
            .map_err(|err| vortex_err!("Failed to write Bloom v2 summary filter: {err}"))?;
        let summary_len = summary_bytes.len();
        let single_block = self.completed_blocks.len() == 1;

        // Check whether header + summary + all sub-block bitsets fit in BLOOM_V2_MAX_PACKED_BYTES.
        let sub_blocks_total: usize = if single_block {
            0
        } else {
            self.completed_blocks
                .iter()
                .filter_map(|b| b.bitset.as_ref().map(Vec::len))
                .sum()
        };
        let include_sub_blocks = !single_block
            && !self.drop_block_bitsets
            && PACKED_HEADER_BYTES
                .saturating_add(summary_len)
                .saturating_add(sub_blocks_total)
                <= BLOOM_V2_MAX_PACKED_BYTES;

        let total_packed_len = PACKED_HEADER_BYTES
            + summary_len
            + if include_sub_blocks {
                sub_blocks_total
            } else {
                0
            };
        let mut packed = Vec::with_capacity(total_packed_len);
        packed.extend_from_slice(&PACKED_MAGIC);
        packed.extend_from_slice(&ALGORITHM_V1.to_le_bytes());
        packed.extend_from_slice(&u32::try_from(summary_len)?.to_le_bytes());
        packed.extend_from_slice(&u32::try_from(self.completed_blocks.len())?.to_le_bytes());
        packed.extend_from_slice(&summary_bytes);

        let mut blocks = Vec::with_capacity(self.completed_blocks.len());
        for block in self.completed_blocks {
            if block.values == 0 {
                blocks.push(BloomBlock {
                    start: block.start,
                    count: block.count,
                    values: 0,
                    bitset_offset: 0,
                    bitset_length: 0,
                });
            } else if single_block {
                // Single-block file: block 0 shares the summary bitset with zero duplication.
                blocks.push(BloomBlock {
                    start: block.start,
                    count: block.count,
                    values: block.values,
                    bitset_offset: PACKED_HEADER_BYTES,
                    bitset_length: summary_len,
                });
            } else if include_sub_blocks && let Some(bitset) = block.bitset {
                let offset = packed.len();
                let len = bitset.len();
                packed.extend_from_slice(&bitset);
                blocks.push(BloomBlock {
                    start: block.start,
                    count: block.count,
                    values: block.values,
                    bitset_offset: offset,
                    bitset_length: len,
                });
            } else {
                blocks.push(BloomBlock {
                    start: block.start,
                    count: block.count,
                    values: block.values,
                    bitset_offset: 0,
                    bitset_length: 0,
                });
            }
        }

        Ok((Some(ByteBuffer::from(packed)), summary_len, blocks))
    }
}

#[async_trait]
impl LayoutStrategy for WyrdBloomStrategy {
    async fn write_stream(
        &self,
        ctx: LayoutWriterContext,
        segment_sink: SegmentSinkRef,
        stream: SendableSequentialStream,
        mut eof: SequencePointer,
        session: &VortexSession,
    ) -> VortexResult<LayoutRef> {
        let dtype = stream.dtype().clone();
        let Some(kind) = BloomType::for_dtype(&dtype) else {
            vortex_bail!("Bloom filters do not index column type {dtype}");
        };
        if !ctx.allows_layout(&WyrdBloom.id()) {
            vortex_bail!("Layout {} not permitted by ctx", WyrdBloom.id());
        }

        let accumulator = Arc::new(Mutex::new(BloomV2Accumulator::try_new(kind, self.fpp)?));
        let acc_stream = Arc::clone(&accumulator);
        let compute_session = session.clone();
        let stream = SequentialStreamAdapter::new(
            dtype.clone(),
            stream.map(move |item| {
                let (sequence_id, chunk) = item?;
                let mut exec = compute_session.create_execution_ctx();
                let mut guard = acc_stream
                    .lock()
                    .map_err(|_| vortex_err!("Bloom v2 accumulator lock poisoned"))?;
                guard.push_chunk(&chunk, &mut exec)?;
                drop(guard);
                Ok((sequence_id, chunk))
            }),
        )
        .sendable();

        let data = self
            .child
            .write_stream(
                ctx,
                Arc::clone(&segment_sink),
                stream,
                eof.split_off(),
                session,
            )
            .await?;

        let accumulator = Arc::try_unwrap(accumulator)
            .map_err(|_| vortex_err!("Bloom v2 accumulator still shared after stream ended"))?
            .into_inner()
            .map_err(|_| vortex_err!("Bloom v2 accumulator lock poisoned"))?;
        let total_values = accumulator.total_values;
        let (packed, summary_bitset_length, blocks) = accumulator.finish()?;

        let (segment_ids, segment, packed_segment_length) = match packed {
            Some(buffer) => {
                let len = buffer.len();
                let id = segment_sink.write(eof.advance(), vec![buffer]).await?;
                (vec![id], Some(id), len)
            }
            None => (Vec::new(), None, 0),
        };

        Ok(LayoutParts::new(
            WyrdBloom,
            dtype,
            data.row_count(),
            segment_ids,
            layout_children(vec![data]),
            Some(BloomData {
                field_id: self.field_id,
                kind,
                fpp: self.fpp,
                total_values,
                summary_bitset_length,
                packed_segment_length,
                segment,
                blocks: blocks.into(),
            }),
        )
        .into_layout())
    }
}

/// The non-null values of one chunk, decoded once so every row reads them by index.
enum ChunkValues {
    Int32(PrimitiveArray),
    Int64(PrimitiveArray),
    Bytes(VarBinViewArray),
    Fixed(PrimitiveArray, usize),
}

impl ChunkValues {
    fn try_new(kind: BloomType, chunk: &ArrayRef, exec: &mut ExecutionCtx) -> VortexResult<Self> {
        Ok(match kind {
            BloomType::Int32 => Self::Int32(chunk.clone().execute::<PrimitiveArray>(exec)?),
            BloomType::Int64 => Self::Int64(chunk.clone().execute::<PrimitiveArray>(exec)?),
            BloomType::Utf8 | BloomType::Binary => {
                Self::Bytes(chunk.clone().execute::<VarBinViewArray>(exec)?)
            }
            BloomType::FixedSizeBinary(width) => {
                let storage = match chunk.dtype() {
                    DType::Extension(_) => chunk
                        .clone()
                        .execute::<ExtensionArray>(exec)?
                        .storage_array()
                        .clone(),
                    _ => chunk.clone(),
                };
                let elements = storage
                    .execute::<FixedSizeListArray>(exec)?
                    .elements()
                    .clone()
                    .execute::<PrimitiveArray>(exec)?;
                Self::Fixed(elements, usize::try_from(width)?)
            }
        })
    }

    /// Call `f` with the bytes the value at `idx` is hashed as.
    fn with_bytes(&self, idx: usize, f: impl FnOnce(&[u8])) {
        match self {
            Self::Int32(array) => BloomValue::Int32(array.as_slice::<i32>()[idx]).with_bytes(f),
            Self::Int64(array) => BloomValue::Int64(array.as_slice::<i64>()[idx]).with_bytes(f),
            Self::Bytes(array) => BloomValue::Bytes(array.bytes_at(idx).as_slice()).with_bytes(f),
            Self::Fixed(elements, width) => {
                BloomValue::Bytes(&elements.as_slice::<u8>()[idx * width..(idx + 1) * width])
                    .with_bytes(f);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod v1_test_writer {
    //! Test-only `wyrd.bloom.v1` writer used to verify backwards-compatible reading of legacy
    //! per-zone Bloom files.

    use std::ops::Range;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::StreamExt;
    use parquet::bloom_filter::Sbbf;
    use vortex::array::ArrayRef;
    use vortex::array::ExecutionCtx;
    use vortex::array::VortexSessionExecute;
    use vortex::buffer::ByteBuffer;
    use vortex::error::VortexResult;
    use vortex::error::vortex_bail;
    use vortex::error::vortex_err;
    use vortex::layout::LayoutParts;
    use vortex::layout::LayoutRef;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::LayoutWriterContext;
    use vortex::layout::VTable;
    use vortex::layout::layout_children;
    use vortex::layout::segments::SegmentSinkRef;
    use vortex::layout::sequence::SendableSequentialStream;
    use vortex::layout::sequence::SequencePointer;
    use vortex::layout::sequence::SequentialStreamAdapter;
    use vortex::layout::sequence::SequentialStreamExt;
    use vortex::mask::Mask;
    use vortex::session::VortexSession;

    use super::ChunkValues;
    use crate::vortex::bloom::BloomType;
    use crate::vortex::bloom::BloomV1Data;
    use crate::vortex::bloom::BloomZone;
    use crate::vortex::bloom::MAX_ZONE_ROWS;
    use crate::vortex::bloom::WyrdBloomV1;
    use crate::vortex::bloom::filter_bytes;

    /// Legacy `wyrd.bloom.v1` writer for backwards-compatibility tests.
    pub(in crate::vortex::bloom) struct WyrdBloomV1Strategy {
        field_id: i32,
        fpp: f64,
        child: Arc<dyn LayoutStrategy>,
    }

    impl WyrdBloomV1Strategy {
        pub(in crate::vortex::bloom) fn new(
            field_id: i32,
            fpp: f64,
            child: Arc<dyn LayoutStrategy>,
        ) -> VortexResult<Self> {
            filter_bytes(MAX_ZONE_ROWS as u64, fpp)?;
            Ok(Self {
                field_id,
                fpp,
                child,
            })
        }
    }

    struct ZoneFilter {
        count: u64,
        values: u64,
        bitset: Option<ByteBuffer>,
    }

    #[async_trait]
    impl LayoutStrategy for WyrdBloomV1Strategy {
        async fn write_stream(
            &self,
            ctx: LayoutWriterContext,
            segment_sink: SegmentSinkRef,
            stream: SendableSequentialStream,
            mut eof: SequencePointer,
            session: &VortexSession,
        ) -> VortexResult<LayoutRef> {
            let dtype = stream.dtype().clone();
            let Some(kind) = BloomType::for_dtype(&dtype) else {
                vortex_bail!("Bloom filters do not index column type {dtype}");
            };
            if !ctx.allows_layout(&WyrdBloomV1.id()) {
                vortex_bail!("Layout {} not permitted by ctx", WyrdBloomV1.id());
            }

            let (zones_tx, zones_rx) = async_channel::unbounded();
            let fpp = self.fpp;
            let compute_session = session.clone();
            let stream = SequentialStreamAdapter::new(
                dtype.clone(),
                stream.map(move |item| {
                    let (sequence_id, chunk) = item?;
                    let mut exec = compute_session.create_execution_ctx();
                    for zone in zone_filters(kind, &chunk, fpp, &mut exec)? {
                        let _ = zones_tx.try_send(zone);
                    }
                    Ok((sequence_id, chunk))
                }),
            )
            .sendable();

            let data = self
                .child
                .write_stream(
                    ctx,
                    Arc::clone(&segment_sink),
                    stream,
                    eof.split_off(),
                    session,
                )
                .await?;

            let mut zones = Vec::new();
            let mut segment_ids = Vec::new();
            let mut start = 0u64;
            while let Ok(zone) = zones_rx.try_recv() {
                let segment = match zone.bitset {
                    Some(bitset) => {
                        let id = segment_sink.write(eof.advance(), vec![bitset]).await?;
                        segment_ids.push(id);
                        Some(id)
                    }
                    None => None,
                };
                zones.push(BloomZone {
                    start,
                    count: zone.count,
                    values: zone.values,
                    bitset_length: if zone.values == 0 {
                        0
                    } else {
                        filter_bytes(zone.values, fpp)?
                    },
                    segment,
                });
                start += zone.count;
            }

            Ok(LayoutParts::new(
                WyrdBloomV1,
                dtype,
                data.row_count(),
                segment_ids,
                layout_children(vec![data]),
                Some(BloomV1Data {
                    field_id: self.field_id,
                    kind,
                    fpp,
                    zones: zones.into(),
                }),
            )
            .into_layout())
        }
    }

    fn zone_filters(
        kind: BloomType,
        chunk: &ArrayRef,
        fpp: f64,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<Vec<ZoneFilter>> {
        let len = chunk.len();
        let valid = chunk.validity()?.execute_mask(len, exec)?;
        let values = (valid.true_count() > 0)
            .then(|| ChunkValues::try_new(kind, chunk, exec))
            .transpose()?;
        (0..len)
            .step_by(MAX_ZONE_ROWS)
            .map(|start| {
                let end = (start + MAX_ZONE_ROWS).min(len);
                zone_filter(&valid, values.as_ref(), start..end, fpp)
            })
            .collect()
    }

    fn zone_filter(
        valid: &Mask,
        values: Option<&ChunkValues>,
        rows: Range<usize>,
        fpp: f64,
    ) -> VortexResult<ZoneFilter> {
        let count = u64::try_from(rows.len())?;
        let present: Vec<usize> = rows.filter(|idx| valid.value(*idx)).collect();
        let value_count = u64::try_from(present.len())?;
        let bitset = match values {
            Some(values) if !present.is_empty() => {
                let mut filter = Sbbf::new_with_num_of_bytes(filter_bytes(value_count, fpp)?);
                for idx in present {
                    values.with_bytes(idx, |bytes| filter.insert(bytes));
                }
                let mut bitset = Vec::new();
                filter
                    .write_bitset(&mut bitset)
                    .map_err(|err| vortex_err!("Failed to write Bloom filter: {err}"))?;
                Some(ByteBuffer::from(bitset))
            }
            _ => None,
        };
        Ok(ZoneFilter {
            count,
            values: value_count,
            bitset,
        })
    }
}
