//! Per-granule encoded-extent attribution for automatic cost-based Equality
//! Blooms (`wyrd.auto_bloom.v1`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::layout::segments::{SegmentId, SegmentSink, SegmentSinkRef};
use vortex::layout::sequence::SequenceId;
use vortex::layout::{LayoutChildType, LayoutRef};

/// Encoded byte extent captured for one written segment by
/// [`CountingSegmentSink`].
#[derive(Clone, Debug)]
pub(super) enum WrittenSegmentExtent {
    /// Unwrapped or fixed-block segment carrying only its total stored bytes.
    Whole(u64),
    /// Explicit-bounds `WZB1`/`WZB2` segment carrying each independent block's
    /// exact compressed byte length plus total stored bytes.
    Blocks {
        block_bytes: Vec<u64>,
        total_bytes: u64,
    },
}

impl WrittenSegmentExtent {
    pub(super) fn total_bytes(&self) -> u64 {
        match self {
            Self::Whole(total)
            | Self::Blocks {
                total_bytes: total, ..
            } => *total,
        }
    }
}

/// Parses per-block compressed byte lengths from an explicit-bounds `WZB1` or
/// `WZB2` segment written as a single buffer, falling back to `Whole(total)`.
pub(super) fn parse_written_segment_extent(buffers: &[ByteBuffer]) -> WrittenSegmentExtent {
    let total_bytes: u64 = buffers.iter().map(|b| b.len() as u64).sum();
    if buffers.len() != 1 {
        return WrittenSegmentExtent::Whole(total_bytes);
    }
    let bytes = buffers[0].as_slice();
    if bytes.len() < 12 || (&bytes[..4] != b"WZB1" && &bytes[..4] != b"WZB2") {
        return WrittenSegmentExtent::Whole(total_bytes);
    }
    let block_count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let fixed_block_bytes = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if block_count == 0 || fixed_block_bytes != 0 {
        return WrittenSegmentExtent::Whole(total_bytes);
    }
    let offs_end = 12usize.saturating_add(block_count.saturating_add(1).saturating_mul(4));
    if offs_end > bytes.len() {
        return WrittenSegmentExtent::Whole(total_bytes);
    }
    let mut block_bytes = Vec::with_capacity(block_count);
    let mut prev = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    for b in 1..=block_count {
        let pos = 12 + b * 4;
        let cur = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        if cur < prev {
            return WrittenSegmentExtent::Whole(total_bytes);
        }
        block_bytes.push(u64::from(cur - prev));
        prev = cur;
    }
    WrittenSegmentExtent::Blocks {
        block_bytes,
        total_bytes,
    }
}

/// Recording [`SegmentSink`] wrapper that captures exact stored byte lengths
/// (and per-granule `WZB1`/`WZB2` block extents when available) of segments
/// written by `WyrdAutoBloomStrategy`'s child layout so automatic Bloom
/// admission prices real per-granule encoded lane extents.
pub(super) struct CountingSegmentSink {
    pub(super) inner: SegmentSinkRef,
    pub(super) extents: Arc<Mutex<HashMap<SegmentId, WrittenSegmentExtent>>>,
}

#[async_trait]
impl SegmentSink for CountingSegmentSink {
    async fn write(
        &self,
        sequence_id: SequenceId,
        buffers: Vec<ByteBuffer>,
    ) -> VortexResult<SegmentId> {
        let extent = parse_written_segment_extent(&buffers);
        let id = self.inner.write(sequence_id, buffers).await?;
        if let Ok(mut map) = self.extents.lock() {
            map.insert(id, extent);
        }
        Ok(id)
    }
}

/// Computes per-granule encoded byte extents of the primary equality-scanned
/// lane inside `layout` from `seg_extents` aligned with `granule_rows`.
pub(super) fn stored_lane_granule_bytes_for_layout(
    layout: &LayoutRef,
    seg_extents: &HashMap<SegmentId, WrittenSegmentExtent>,
    granule_rows: &[usize],
) -> VortexResult<Vec<u64>> {
    let mut leaves: Vec<(u64, Vec<SegmentId>)> = Vec::new();
    let mut stack = vec![LayoutRef::clone(layout)];
    while let Some(node) = stack.pop() {
        if node.encoding_id().as_ref() == "vortex.flat" {
            leaves.push((node.row_count(), node.segment_ids()));
            continue;
        }
        let children = node.children()?;
        let mut primary_children = Vec::new();
        for (child, ctype) in children.into_iter().zip(node.child_types()) {
            if matches!(
                ctype,
                LayoutChildType::Chunk(_) | LayoutChildType::Transparent(_)
            ) {
                primary_children.push(child);
            }
        }
        for child in primary_children.into_iter().rev() {
            stack.push(child);
        }
    }

    let mut out = vec![0_u64; granule_rows.len()];
    let mut g_idx = 0usize;
    let mut g_rem_rows = granule_rows.first().copied().unwrap_or(0) as u64;

    for (leaf_rows, seg_ids) in leaves {
        if leaf_rows == 0 || g_idx >= granule_rows.len() {
            continue;
        }
        let aligned_start = g_rem_rows == granule_rows[g_idx] as u64;
        if aligned_start
            && seg_ids.len() == 1
            && let Some(WrittenSegmentExtent::Blocks {
                block_bytes,
                total_bytes,
            }) = seg_extents.get(&seg_ids[0])
        {
            let mut sum_rows = 0_u64;
            let mut end_g = g_idx;
            while end_g < granule_rows.len() && sum_rows < leaf_rows {
                sum_rows = sum_rows.saturating_add(granule_rows[end_g] as u64);
                end_g += 1;
            }
            let leaf_granules = end_g - g_idx;
            if sum_rows == leaf_rows
                && (block_bytes.len() == leaf_granules || block_bytes.len() == leaf_granules + 1)
            {
                let blocks_sum: u64 = block_bytes.iter().take(leaf_granules).copied().sum();
                let shared_overhead = total_bytes.saturating_sub(blocks_sum);
                let mut distributed_overhead = 0_u64;
                for (offset, &blk_bytes) in block_bytes.iter().enumerate().take(leaf_granules) {
                    let g = g_idx + offset;
                    let overhead_share =
                        shared_overhead.saturating_mul(granule_rows[g] as u64) / leaf_rows.max(1);
                    distributed_overhead = distributed_overhead.saturating_add(overhead_share);
                    out[g] = out[g]
                        .saturating_add(blk_bytes)
                        .saturating_add(overhead_share);
                }
                let rem = shared_overhead.saturating_sub(distributed_overhead);
                for offset in 0..usize::try_from(rem)
                    .unwrap_or(leaf_granules)
                    .min(leaf_granules)
                {
                    out[g_idx + offset] = out[g_idx + offset].saturating_add(1);
                }
                g_idx = end_g;
                g_rem_rows = granule_rows.get(g_idx).copied().unwrap_or(0) as u64;
                continue;
            }
        }

        let leaf_bytes: u64 = seg_ids
            .iter()
            .map(|id| {
                seg_extents
                    .get(id)
                    .map_or(0, WrittenSegmentExtent::total_bytes)
            })
            .sum();
        let mut rem_leaf = leaf_rows;
        let mut distributed_leaf = 0_u64;
        let mut last_touched_g = g_idx;
        while rem_leaf > 0 && g_idx < granule_rows.len() {
            let take = rem_leaf.min(g_rem_rows);
            let share = leaf_bytes.saturating_mul(take) / leaf_rows.max(1);
            out[g_idx] = out[g_idx].saturating_add(share);
            distributed_leaf = distributed_leaf.saturating_add(share);
            last_touched_g = g_idx;
            rem_leaf -= take;
            g_rem_rows -= take;
            if g_rem_rows == 0 {
                g_idx += 1;
                g_rem_rows = granule_rows.get(g_idx).copied().unwrap_or(0) as u64;
            }
        }
        let rem_bytes = leaf_bytes.saturating_sub(distributed_leaf);
        if rem_bytes > 0 && last_touched_g < out.len() {
            out[last_touched_g] = out[last_touched_g].saturating_add(rem_bytes);
        }
    }
    Ok(out)
}
