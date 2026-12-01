// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! Writer for the `wyrd.bloom.v1` layout.

use std::ops::Range;
use std::sync::Arc;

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
use vortex::mask::Mask;
use vortex::session::VortexSession;

use crate::vortex::bloom::BloomData;
use crate::vortex::bloom::BloomType;
use crate::vortex::bloom::BloomValue;
use crate::vortex::bloom::BloomZone;
use crate::vortex::bloom::MAX_ZONE_ROWS;
use crate::vortex::bloom::WyrdBloom;
use crate::vortex::bloom::filter_bytes;
use crate::vortex::edition::BloomColumn;

/// Writes one column as a `wyrd.bloom.v1` layout over the data layout `child` writes.
///
/// Every incoming chunk is cut into zones of at most [`MAX_ZONE_ROWS`] rows, and each zone with a
/// non-null value gets a filter sized for its non-null value count at the configured
/// false-positive probability. Filters follow the data child in the file.
pub struct WyrdBloomStrategy {
    field_id: i32,
    fpp: f64,
    child: Arc<dyn LayoutStrategy>,
}

impl WyrdBloomStrategy {
    /// A Bloom writer for the column with `field_id`, sizing filters for `fpp`, around `child`.
    ///
    /// # Errors
    ///
    /// Returns an error if `fpp` is not in `(0, 1)` or a full zone's filter would exceed the
    /// maximum filter length.
    pub fn new(field_id: i32, fpp: f64, child: Arc<dyn LayoutStrategy>) -> VortexResult<Self> {
        Ok(Self::from_column(
            &BloomColumn::try_new(FieldPath::root(), field_id, fpp)?,
            child,
        ))
    }

    /// A Bloom writer for `column`, whose parameters are already validated, around `child`.
    pub fn from_column(column: &BloomColumn, child: Arc<dyn LayoutStrategy>) -> Self {
        Self {
            field_id: column.field_id,
            fpp: column.fpp,
            child,
        }
    }
}

/// One zone as the writer builds it, before its filter is written.
struct ZoneFilter {
    count: u64,
    values: u64,
    bitset: Option<ByteBuffer>,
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

        // The zones arrive in stream order and are written once the data child is done.
        // ponytail: holds every filter of the column in memory until the data child finishes;
        // stream filters to the sink as zones complete if columns outgrow that.
        let (zones_tx, zones_rx) = async_channel::unbounded();
        let fpp = self.fpp;
        let compute_session = session.clone();
        let stream = SequentialStreamAdapter::new(
            dtype.clone(),
            stream.map(move |item| {
                let (sequence_id, chunk) = item?;
                let mut exec = compute_session.create_execution_ctx();
                for zone in zone_filters(kind, &chunk, fpp, &mut exec)? {
                    // `zones_rx` outlives this stream, so a send to the unbounded channel cannot
                    // fail.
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
                bitset_length: zone_bitset_length(zone.values, fpp)?,
                segment,
            });
            start += zone.count;
        }

        Ok(LayoutParts::new(
            WyrdBloom,
            dtype,
            data.row_count(),
            segment_ids,
            layout_children(vec![data]),
            Some(BloomData {
                field_id: self.field_id,
                kind,
                fpp,
                zones: zones.into(),
            }),
        )
        .into_layout())
    }
}

fn zone_bitset_length(values: u64, fpp: f64) -> VortexResult<usize> {
    if values == 0 {
        Ok(0)
    } else {
        filter_bytes(values, fpp)
    }
}

/// The non-null values of one chunk, decoded once so every zone reads them by index.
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

/// Cut `chunk` into zones of at most [`MAX_ZONE_ROWS`] rows and build each zone's filter.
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
            let rows = start..end;
            zone_filter(&valid, values.as_ref(), rows, fpp)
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
