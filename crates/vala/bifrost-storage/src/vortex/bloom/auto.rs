//! `wyrd.auto_bloom.v1`: automatic type/data-driven per-8,192-row-granule
//! split-block Equality Bloom filters using cost-based admission and
//! independently Zstd-3-compressed per-field segments.
//!
//! Unlike explicit DDL-declared [`super::WyrdBloom`] (`wyrd.bloom.v2`),
//! automatic Blooms are emitted transparently for eligible non-declared columns
//! only when at least one unsorted granule (`Sortedness::Unknown`, `ndv >= 2`)
//! strictly wins the part-level read-vs-storage cost model using Bifrost's
//! native Parquet split-block Bloom filter (`Sbbf`) 8-bit-probe FPP model.
//! Columns where zero granules win emit no `wyrd.auto_bloom.v1` layout node and
//! zero segment bytes.

use std::any::Any;
use std::collections::HashMap;
use std::ops::BitAnd;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt;
use parquet::bloom_filter::{BITSET_MAX_LENGTH, Sbbf};
use prost::Message;
use tokio::sync::OnceCell;
use twox_hash::XxHash64;
use vortex::array::arrays::ConstantArray;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::dict::{Dict, DictArraySlotsExt as _};
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::{DType, FieldMask, PType};
use vortex::array::{
    ArrayRef, ArrayView, DeserializeMetadata, ExecutionCtx, IntoArray, MaskFuture,
    SerializeMetadata, VortexSessionExecute,
};
use vortex::buffer::{BitBufferMut, ByteBuffer};
use vortex::error::{VortexResult, vortex_ensure, vortex_ensure_eq, vortex_err};
use vortex::expr::BoundExpression;
use vortex::layout::layouts::flat::{
    zstd_unwrap_segment, zstd_wrap_segment, zstd_wrap_segment_peak_bytes,
};
use vortex::layout::segments::{SegmentId, SegmentSinkRef, SegmentSource};
use vortex::layout::sequence::{
    SendableSequentialStream, SequencePointer, SequentialStreamAdapter, SequentialStreamExt,
};
use vortex::layout::{
    ArrayFuture, Layout, LayoutChildType, LayoutDeserializeArgs, LayoutId, LayoutParts,
    LayoutReader, LayoutReaderContext, LayoutReaderRef, LayoutRef, LayoutStrategy,
    LayoutWriterContext, RowSplits, SplitRange, VTable, layout_children,
};
use vortex::mask::Mask;
use vortex::scan::plan::PlanRef;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use crate::vortex::bloom::reader::Probe;
use crate::vortex::bloom::writer::ChunkValues;
use crate::vortex::bloom::{
    ALGORITHM_V1, BLOOM_V2_MAX_PACKED_BYTES, BloomType, filter_bytes, is_valid_bitset_length,
};
use crate::vortex::hll::Hll10;

/// Parent rows covered by each automatic Bloom granule (`8,192` rows, matching
/// Bifrost's zone-map granule size).
pub const AUTO_BLOOM_GRANULE_ROWS: usize = 8_192;

/// Minimum power-of-two `Sbbf` bitset length (64 B) considered during
/// automatic cost-based block-size election.
pub const AUTO_BLOOM_MIN_BYTES: usize = 64;

/// 4-byte magic prefix of an unwrapped `wyrd.auto_bloom.v1` packed segment.
pub const AUTO_BLOOM_MAGIC: [u8; 4] = *b"WAB1";

/// Fixed uncompressed header length:
/// `magic(4) + algo(4) + granule_rows(4) + granule_count(4) + block_bytes(4) + blake3_tag(8) = 28`.
pub const AUTO_BLOOM_HEADER_BYTES: usize = 28;

/// Native 8-bit-probe split-block Bloom false-positive probability for `ndv`
/// distinct values in a `bytes`-byte Parquet `Sbbf` (`32`-byte blocks, `8`
/// probed bits per block).
#[must_use]
pub fn sbbf_false_positive_prob(ndv: f64, bytes: usize) -> f64 {
    if ndv <= 0.0 {
        return 0.0;
    }
    if bytes < 32 {
        return 1.0;
    }
    let num_blocks = (bytes / 32) as f64;
    let lambda = ndv / num_blocks;
    // Expected set-bit fraction in a 256-bit block after `lambda` keys each
    // setting 8 bits, raised to the 8th power for an 8-bit probe.
    let p_bit = 1.0 - (-8.0 * lambda / 256.0).exp();
    p_bit.clamp(0.0, 1.0).powi(8)
}

/// Optimal power-of-two `Sbbf` byte length (`>= 64 B`) for `ndv` distinct
/// values at 1% target FPP.
#[must_use]
pub fn own_sbbf_bytes(ndv: u64) -> usize {
    filter_bytes(ndv.max(1), 0.01)
        .unwrap_or(BITSET_MAX_LENGTH)
        .clamp(AUTO_BLOOM_MIN_BYTES, BITSET_MAX_LENGTH)
}

/// One sealed 8,192-row granule candidate evaluated during part-level
/// automatic Bloom block-size election.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoBloomCandidate {
    /// Granule NDV estimate clamped to `min(ndv_est, max(non_null_rows, 1))`.
    pub ndv: u32,
    /// Granule's own optimal power-of-two `Sbbf` length (`>= 64 B`).
    pub own_bytes: usize,
    /// Bytes a scan without the Bloom reads for this granule (encoded or raw).
    pub lane_bytes: u64,
}

/// Evaluates power-of-two part block sizes from [`AUTO_BLOOM_MIN_BYTES`] (64 B)
/// through the largest candidate's `own_bytes` using the reference two-regime
/// cost model (`W = 620 + 0.037 * lane_bytes`, `with_filter = 1.62 * B + fpp * W`),
/// returning `Some((block_bytes, armed_flags))` for the smallest minimizing `B`
/// when at least one candidate strictly wins and net savings cover
/// `header_overhead_bytes`.
#[must_use]
pub fn choose_auto_bloom_block_size(
    candidates: &[Option<AutoBloomCandidate>],
    header_overhead_bytes: usize,
) -> Option<(usize, Vec<bool>)> {
    let max_own = candidates.iter().flatten().map(|c| c.own_bytes).max()?;
    if max_own < AUTO_BLOOM_MIN_BYTES {
        return None;
    }
    let wasted = |c: &AutoBloomCandidate| 620.0 + 0.037 * (c.lane_bytes as f64);
    let with_filter = |c: &AutoBloomCandidate, b: usize| {
        let eff_b = b.min(c.own_bytes);
        1.62 * (b as f64) + sbbf_false_positive_prob(f64::from(c.ndv), eff_b) * wasted(c)
    };

    let mut best: Option<(f64, usize)> = None;
    let mut b = AUTO_BLOOM_MIN_BYTES.min(max_own);
    loop {
        let total: f64 = candidates
            .iter()
            .flatten()
            .map(|c| with_filter(c, b).min(wasted(c)))
            .sum();
        if best.is_none_or(|(best_total, _)| total < best_total) {
            best = Some((total, b));
        }
        if b >= max_own {
            break;
        }
        b = b.saturating_mul(2);
    }
    let (_, chosen_b) = best?;
    let mut armed = Vec::with_capacity(candidates.len());
    let mut net_savings = 0.0_f64;
    for cand in candidates {
        if let Some(c) = cand {
            let w = wasted(c);
            let wf = with_filter(c, chosen_b);
            if wf < w {
                armed.push(true);
                net_savings += w - wf;
            } else {
                armed.push(false);
            }
        } else {
            armed.push(false);
        }
    }
    let header_cost = 1.62 * (header_overhead_bytes as f64);
    (armed.iter().any(|&a| a) && net_savings > header_cost).then_some((chosen_b, armed))
}

/// Observed ordering within a single 8,192-row granule.
///
/// Proven `Constant`, `Ascending`, `Descending`, and `Empty` granules are
/// suppressed from automatic Bloom arming because zone-map min/max pruning
/// already decides equality on them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GranuleSortedness {
    Empty,
    Constant,
    Ascending,
    Descending,
    Unknown,
}

impl GranuleSortedness {
    #[inline]
    fn observe_cmp(self, ord: std::cmp::Ordering) -> Self {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match (self, ord) {
            (Self::Empty, _) | (Self::Constant, Equal) => Self::Constant,
            (Self::Constant, Greater) | (Self::Ascending, Greater | Equal) => Self::Ascending,
            (Self::Constant, Less) | (Self::Descending, Less | Equal) => Self::Descending,
            _ => Self::Unknown,
        }
    }
}

/// Last observed non-null value in the active granule for domain-order
/// sortedness tracking.
enum LastGranuleValue {
    Signed(i64),
    Unsigned(u64),
    Bool(bool),
    Bytes(Vec<u8>),
}

/// Parquet split-block Bloom filter odd-integer salt constants
/// (`parquet::bloom_filter::SALT`).
const SBBF_SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// Writes a Parquet split-block Bloom filter (`Sbbf`) bitset directly into
/// pre-zeroed `dst` (whose length must be a valid power-of-two `>= 32`) from
/// precomputed `XxHash64(seed = 0)` value hashes with zero intermediate heap
/// allocations.
///
/// Produces bit-for-bit identical bytes to inserting the corresponding values
/// into `parquet::bloom_filter::Sbbf::new_with_num_of_bytes(dst.len())` and
/// writing its bitset.
///
/// # Errors
///
/// Returns an error if `dst.len()` is not a valid power-of-two `Sbbf` bitset
/// length (`>= 32` and `<= BITSET_MAX_LENGTH`).
pub(crate) fn write_sbbf_bitset_from_hashes(hashes: &[u64], dst: &mut [u8]) -> VortexResult<()> {
    let num_bytes = dst.len();
    vortex_ensure!(
        is_valid_bitset_length(num_bytes),
        "invalid Sbbf bitset length {num_bytes}"
    );
    let num_blocks = num_bytes / 32;
    let num_blocks_u64 = num_blocks as u64;
    for &hash in hashes {
        let block_idx = usize::try_from(((hash >> 32).wrapping_mul(num_blocks_u64)) >> 32)
            .unwrap_or(0)
            .min(num_blocks - 1);
        let h_lo = u32::try_from(hash & u64::from(u32::MAX)).unwrap_or(0);
        let blk_off = block_idx * 32;
        for (word_idx, &salt) in SBBF_SALT.iter().enumerate() {
            let bit = (h_lo.wrapping_mul(salt) >> 27) as usize;
            let byte_off = blk_off + word_idx * 4 + (bit >> 3);
            dst[byte_off] |= 1_u8 << (bit & 7);
        }
    }
    Ok(())
}

/// Builds a Parquet split-block Bloom filter (`Sbbf`) bitset of exact
/// power-of-two byte length `num_bytes` (`>= 32`) directly from precomputed
/// `XxHash64(seed = 0)` value hashes.
///
/// # Errors
///
/// Returns an error if `num_bytes` is not a valid power-of-two `Sbbf` bitset
/// length (`>= 32` and `<= BITSET_MAX_LENGTH`).
#[cfg(test)]
pub(crate) fn sbbf_bitset_from_hashes(hashes: &[u64], num_bytes: usize) -> VortexResult<Vec<u8>> {
    let mut out = vec![0_u8; num_bytes];
    write_sbbf_bitset_from_hashes(hashes, &mut out)?;
    Ok(out)
}

/// One finalized 8,192-row granule retained until part-level cost election
/// (which runs after the child layout finishes writing so exact stored lane
/// bytes are known).
///
/// SBBF bitset construction is deferred until [`AutoBloomAccumulator::finish`]
/// so rejected granules incur zero bitset construction cost; only bounded
/// deduplicated `XxHash64` hashes are staged until admission.
struct FinishedAutoGranule {
    rows: usize,
    ndv: u32,
    own_bytes: usize,
    /// Deduplicated `XxHash64(seed = 0)` value hashes retained only when the
    /// granule is unsorted (`Sortedness::Unknown`), `ndv >= 2`, and within the
    /// combined staging memory budget.
    staged_hashes: Option<Vec<u64>>,
}

/// Shared handoff cell delivering a column's finalized full-row dense
/// [`Hll10`] register state, exact non-null row count, and fused
/// [`crate::vortex::col_stats::ColumnSketchSummary`] from
/// [`WyrdAutoBloomStrategy`] to its parent [`crate::vortex::ndv::WyrdNdvStrategy`]
/// with zero duplicate hashing or batch re-traversal.
pub type SharedColumnHll = Arc<
    Mutex<
        Option<(
            Hll10,
            u64,
            Option<crate::vortex::col_stats::ColumnSketchSummary>,
        )>,
    >,
>;

/// Fast 8-bit set index for out-of-line byte slices (`len > 12`) feeding the
/// 2-way set-associative (256 × 2) stack hash cache.
///
/// Folds every 8-byte word for strings up to 64 bytes (zero blind spots for
/// short/medium URLs and path segments) and probes 8 evenly spaced 8-byte
/// windows for longer strings, followed by a full SplitMix64 avalanche.
#[inline]
fn ool_bytes_cache_set(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let load8 = |off: usize| -> u64 {
        u64::from_le_bytes([
            bytes[off],
            bytes[off + 1],
            bytes[off + 2],
            bytes[off + 3],
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ])
    };
    let mut h = (len as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if len <= 64 {
        let mut off = 0usize;
        while off + 8 <= len {
            h ^= load8(off);
            h = h.rotate_left(27).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            off += 8;
        }
        if off < len && len >= 8 {
            h ^= load8(len - 8);
            h = h.rotate_left(27).wrapping_mul(0x94D0_49BB_1331_11EB);
        }
    } else {
        let max_off = len - 8;
        for i in 0..8usize {
            let off = (max_off * i) / 7;
            h ^= load8(off);
            h = h.rotate_left(27).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        }
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    usize::try_from(h & 255).unwrap_or(0)
}

/// Fast 8-bit slot index for 128-bit inlined `BinaryView` payloads.
#[inline]
fn inlined_u128_cache_slot(bits: u128) -> usize {
    let lo = u64::try_from(bits & u128::from(u64::MAX)).unwrap_or(0);
    let hi = u64::try_from(bits >> 64).unwrap_or(0);
    let folded = lo ^ hi;
    let mixed = folded.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    usize::try_from((mixed >> 56) & 255).unwrap_or(0)
}

/// Bounded dictionary code-to-hash cache storing `(xxh64, xxh3_or_0)` so
/// Bloom/HLL and inline reservoir sketches share one bounded lookup per code
/// (`0` = uncomputed sketch hash). Uses direct-indexed `Vec` when the
/// dictionary fits within both [`MAX_HEAP_DICT_HASH_ENTRIES`] and half of the
/// remaining staging budget, falling back to a caller-stack-backed 256-slot
/// cache (`0` heap bytes) for large or sparsely referenced dictionaries.
enum DictHashCache<'a> {
    Heap(Vec<Option<(u64, u64)>>),
    Stack(&'a mut [(u32, u64, u64); 256]),
}

impl<'a> DictHashCache<'a> {
    fn new(
        dict_len: usize,
        remaining_budget: usize,
        stack_backing: &'a mut [(u32, u64, u64); 256],
    ) -> (Self, usize) {
        let heap_bytes = dict_len.saturating_mul(size_of::<Option<(u64, u64)>>());
        if dict_len <= MAX_HEAP_DICT_HASH_ENTRIES && heap_bytes <= remaining_budget / 2 {
            (Self::Heap(vec![None; dict_len]), heap_bytes)
        } else {
            (Self::Stack(stack_backing), 0)
        }
    }

    #[inline]
    fn resolve(
        &mut self,
        code: usize,
        values: &ChunkValues,
        need_sketch: bool,
        hashes_computed: &mut u64,
    ) -> (u64, u64) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        match self {
            Self::Heap(slots) => {
                if let Some((h, mut sh)) = slots[code] {
                    if need_sketch && sh == 0 {
                        values.with_bytes(code, |bytes| sh = hash_sketch_bytes(bytes));
                        slots[code] = Some((h, sh));
                    }
                    (h, sh)
                } else {
                    *hashes_computed = hashes_computed.saturating_add(1);
                    let (mut h, mut sh) = (0_u64, 0_u64);
                    values.with_bytes(code, |bytes| {
                        h = XxHash64::oneshot(0, bytes);
                        if need_sketch {
                            sh = hash_sketch_bytes(bytes);
                        }
                    });
                    slots[code] = Some((h, sh));
                    (h, sh)
                }
            }
            Self::Stack(slots) => {
                let code_u32 = u32::try_from(code).unwrap_or(u32::MAX);
                let slot = (code.wrapping_mul(0x9E37_79B9) >> 24) & 255;
                if code_u32 != u32::MAX && slots[slot].0 == code_u32 {
                    let h = slots[slot].1;
                    let mut sh = slots[slot].2;
                    if need_sketch && sh == 0 {
                        values.with_bytes(code, |bytes| sh = hash_sketch_bytes(bytes));
                        slots[slot].2 = sh;
                    }
                    (h, sh)
                } else {
                    *hashes_computed = hashes_computed.saturating_add(1);
                    let (mut h, mut sh) = (0_u64, 0_u64);
                    values.with_bytes(code, |bytes| {
                        h = XxHash64::oneshot(0, bytes);
                        if need_sketch {
                            sh = hash_sketch_bytes(bytes);
                        }
                    });
                    if code_u32 != u32::MAX {
                        slots[slot] = (code_u32, h, sh);
                    }
                    (h, sh)
                }
            }
        }
    }
}

/// Reads dictionary code at `idx` from `codes_prim` and checks `code < dict_len`.
#[inline]
fn read_dict_code(
    codes_prim: &vortex::array::arrays::PrimitiveArray,
    idx: usize,
    dict_len: usize,
) -> VortexResult<usize> {
    let code = match codes_prim.ptype() {
        PType::U8 => usize::from(codes_prim.as_slice::<u8>()[idx]),
        PType::U16 => usize::from(codes_prim.as_slice::<u16>()[idx]),
        PType::U32 => codes_prim.as_slice::<u32>()[idx] as usize,
        PType::U64 => usize::try_from(codes_prim.as_slice::<u64>()[idx]).unwrap_or(usize::MAX),
        PType::I8 => usize::try_from(codes_prim.as_slice::<i8>()[idx]).unwrap_or(usize::MAX),
        PType::I16 => usize::try_from(codes_prim.as_slice::<i16>()[idx]).unwrap_or(usize::MAX),
        PType::I32 => usize::try_from(codes_prim.as_slice::<i32>()[idx]).unwrap_or(usize::MAX),
        PType::I64 => usize::try_from(codes_prim.as_slice::<i64>()[idx]).unwrap_or(usize::MAX),
        _ => return Err(vortex_err!("unsupported Dict code ptype")),
    };
    if code >= dict_len {
        return Err(vortex_err!("Dict code {code} out of bounds ({dict_len})"));
    }
    Ok(code)
}

/// Maximum direct-indexed dictionary hash cache entries allocated on the heap;
/// larger dictionaries (or tight budgets) use a zero-heap stack-resident cache.
const MAX_HEAP_DICT_HASH_ENTRIES: usize = 4_096;

/// Single-pass streaming accumulator for automatic per-granule Equality Blooms
/// and full-column dense HLL-10 NDV sketches.
///
/// Hashes each distinct dictionary entry once (for dictionary chunks) or uses
/// a stack-resident exact-match cache plus O(1) consecutive-duplicate skipping
/// (for raw chunks) with `XxHash64(seed = 0)`, feeding both the granule
/// HLL-10 + bounded `staged_hashes` scratch buffer and merging each sealed
/// granule's registers into the file-level `file_hll`. SBBF bitsets are
/// constructed lazily in [`Self::finish`] ONLY for armed winning granules.
struct AutoBloomAccumulator {
    kind: BloomType,
    max_packed_bytes: usize,
    total_rows: u64,
    total_non_null: u64,
    hashes_computed: u64,
    bitsets_built: u64,
    peak_staging_bytes: usize,
    cur_rows: usize,
    cur_non_null: u32,
    cur_sortedness: GranuleSortedness,
    cur_last: Option<LastGranuleValue>,
    cur_hll: Hll10,
    file_hll: Hll10,
    staged_hashes: Vec<u64>,
    granules: Vec<FinishedAutoGranule>,
    retained_bytes: usize,
    active_dict_cache_bytes: usize,
    budget_exceeded: bool,
    sketch_feeder: Option<crate::vortex::col_stats::ColumnSketchFeeder>,
    #[cfg(test)]
    row_visits: u64,
    #[cfg(test)]
    dict_code_reads: u64,
}

impl AutoBloomAccumulator {
    #[cfg(test)]
    fn new(kind: BloomType, max_packed_bytes: usize) -> Self {
        Self::new_with_column(kind, max_packed_bytes, None)
    }

    fn new_with_column(
        kind: BloomType,
        max_packed_bytes: usize,
        column_name: Option<String>,
    ) -> Self {
        Self {
            kind,
            max_packed_bytes,
            total_rows: 0,
            total_non_null: 0,
            hashes_computed: 0,
            bitsets_built: 0,
            peak_staging_bytes: 0,
            cur_rows: 0,
            cur_non_null: 0,
            cur_sortedness: GranuleSortedness::Empty,
            cur_last: None,
            cur_hll: Hll10::new(),
            file_hll: Hll10::new(),
            staged_hashes: Vec::new(),
            granules: Vec::new(),
            retained_bytes: 0,
            active_dict_cache_bytes: 0,
            budget_exceeded: false,
            sketch_feeder: column_name.map(crate::vortex::col_stats::ColumnSketchFeeder::new),
            #[cfg(test)]
            row_visits: 0,
            #[cfg(test)]
            dict_code_reads: 0,
        }
    }

    #[inline]
    fn last_bytes_capacity(&self) -> usize {
        match &self.cur_last {
            Some(LastGranuleValue::Bytes(prev)) => prev.capacity(),
            _ => 0,
        }
    }

    #[inline]
    fn current_live_staging_bytes(&self) -> usize {
        self.retained_bytes
            .saturating_add(
                self.staged_hashes
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(self.active_dict_cache_bytes)
            .saturating_add(self.last_bytes_capacity())
    }

    #[inline]
    fn record_peak(&mut self, live: usize) {
        if live > self.peak_staging_bytes {
            self.peak_staging_bytes = live;
        }
    }

    #[inline]
    fn abort_staging_budget(&mut self) {
        self.budget_exceeded = true;
        self.staged_hashes = Vec::new();
        for g in &mut self.granules {
            g.staged_hashes = None;
        }
        self.retained_bytes = 0;
    }

    #[inline]
    fn record_hash(&mut self, h: u64) {
        self.cur_non_null = self.cur_non_null.saturating_add(1);
        self.cur_hll.observe_hash(h);
        if !self.budget_exceeded {
            if self.staged_hashes.len() == self.staged_hashes.capacity() {
                let other_live = self
                    .retained_bytes
                    .saturating_add(self.active_dict_cache_bytes)
                    .saturating_add(self.last_bytes_capacity());
                let avail_bytes = self.max_packed_bytes.saturating_sub(other_live);
                let max_cap = (avail_bytes / size_of::<u64>()).min(AUTO_BLOOM_GRANULE_ROWS);
                let next_len = self.staged_hashes.len().saturating_add(1);
                if next_len > max_cap {
                    self.abort_staging_budget();
                    return;
                }
                let cur_cap = self.staged_hashes.capacity();
                // Rust `Vec<u64>::push` jumps from 0 to 4 elements (32 B); size
                // the exact capacity within `max_cap` and `reserve_exact` so
                // real backing capacity never exceeds `self.max_packed_bytes`.
                let desired_cap = if cur_cap == 0 {
                    4_usize.min(max_cap)
                } else {
                    cur_cap.saturating_mul(2).min(max_cap)
                };
                let additional = desired_cap.saturating_sub(self.staged_hashes.len());
                self.staged_hashes.reserve_exact(additional);
            }
            self.staged_hashes.push(h);
            let live = self.current_live_staging_bytes();
            self.record_peak(live);
        }
    }

    #[inline]
    fn observe_bytes_first_or_sorted(&mut self, bytes: &[u8], hash: u64) {
        if let Some(LastGranuleValue::Bytes(ref prev)) = self.cur_last {
            if bytes == prev.as_slice() {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                return;
            }
            self.cur_sortedness = self.cur_sortedness.observe_cmp(bytes.cmp(prev.as_slice()));
        } else {
            self.cur_sortedness = GranuleSortedness::Constant;
        }
        if self.cur_sortedness == GranuleSortedness::Unknown {
            // Release comparison buffer immediately once unsorted.
            self.cur_last = None;
        } else {
            let base_live = self
                .current_live_staging_bytes()
                .saturating_sub(self.last_bytes_capacity());
            if base_live.saturating_add(bytes.len()) > self.max_packed_bytes {
                // Never allocate an unbounded byte comparison copy outside the
                // staging budget: treat the granule as unsorted and drop `cur_last`.
                self.cur_sortedness = GranuleSortedness::Unknown;
                self.cur_last = None;
            } else {
                match &mut self.cur_last {
                    Some(LastGranuleValue::Bytes(prev)) if prev.capacity() >= bytes.len() => {
                        prev.clear();
                        prev.extend_from_slice(bytes);
                    }
                    _ => {
                        // Drop the old comparison buffer BEFORE allocating its
                        // replacement so both buffers are never live at once.
                        self.cur_last = None;
                        // Record exact simultaneous live bytes at the instant
                        // `buf` is allocated (would include old `cur_last` if
                        // not dropped first).
                        let alloc_peak = self
                            .current_live_staging_bytes()
                            .saturating_add(bytes.len());
                        self.record_peak(alloc_peak);
                        let mut buf = Vec::new();
                        buf.reserve_exact(bytes.len());
                        buf.extend_from_slice(bytes);
                        self.cur_last = Some(LastGranuleValue::Bytes(buf));
                    }
                }
                let live = self.current_live_staging_bytes();
                self.record_peak(live);
            }
        }
        self.record_hash(hash);
    }

    fn observe_signed_slice<T: Copy + Into<i64>>(
        &mut self,
        slice: &[T],
        valid: &Mask,
        all_valid: bool,
        range: Range<usize>,
        hash_val: impl Fn(T) -> u64,
        sketch_val: impl Fn(T) -> u64,
    ) {
        let mut prev = match self.cur_last {
            Some(LastGranuleValue::Signed(p)) => Some(p),
            _ => None,
        };
        let mut prev_sketch: Option<u64> = None;
        let mut sortedness = self.cur_sortedness;
        let offset = range.start;
        for (i, &v) in slice[range].iter().enumerate() {
            let row = offset + i;
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(row) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(row);
                }
                continue;
            }
            let signed = v.into();
            if let Some(p) = prev {
                if signed == p {
                    self.cur_non_null = self.cur_non_null.saturating_add(1);
                    if let Some(feeder) = self.sketch_feeder.as_mut()
                        && let Some(slot) = feeder.next_slot_for(row)
                    {
                        let sh = *prev_sketch.get_or_insert_with(|| sketch_val(v));
                        feeder.record_sample(slot, sh);
                    }
                    continue;
                }
                if sortedness != GranuleSortedness::Unknown {
                    sortedness = sortedness.observe_cmp(signed.cmp(&p));
                }
            } else {
                sortedness = GranuleSortedness::Constant;
            }
            prev = Some(signed);
            prev_sketch = None;
            if let Some(feeder) = self.sketch_feeder.as_mut()
                && let Some(slot) = feeder.next_slot_for(row)
            {
                let sh = sketch_val(v);
                prev_sketch = Some(sh);
                feeder.record_sample(slot, sh);
            }
            self.record_hash(hash_val(v));
        }
        self.cur_sortedness = sortedness;
        if let Some(p) = prev {
            self.cur_last = Some(LastGranuleValue::Signed(p));
        }
    }

    fn observe_unsigned_slice<T: Copy + Into<u64>>(
        &mut self,
        slice: &[T],
        valid: &Mask,
        all_valid: bool,
        range: Range<usize>,
        hash_val: impl Fn(T) -> u64,
        sketch_val: impl Fn(T) -> u64,
    ) {
        let mut prev = match self.cur_last {
            Some(LastGranuleValue::Unsigned(p)) => Some(p),
            _ => None,
        };
        let mut prev_sketch: Option<u64> = None;
        let mut sortedness = self.cur_sortedness;
        let offset = range.start;
        for (i, &v) in slice[range].iter().enumerate() {
            let row = offset + i;
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(row) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(row);
                }
                continue;
            }
            let unsigned = v.into();
            if let Some(p) = prev {
                if unsigned == p {
                    self.cur_non_null = self.cur_non_null.saturating_add(1);
                    if let Some(feeder) = self.sketch_feeder.as_mut()
                        && let Some(slot) = feeder.next_slot_for(row)
                    {
                        let sh = *prev_sketch.get_or_insert_with(|| sketch_val(v));
                        feeder.record_sample(slot, sh);
                    }
                    continue;
                }
                if sortedness != GranuleSortedness::Unknown {
                    sortedness = sortedness.observe_cmp(unsigned.cmp(&p));
                }
            } else {
                sortedness = GranuleSortedness::Constant;
            }
            prev = Some(unsigned);
            prev_sketch = None;
            if let Some(feeder) = self.sketch_feeder.as_mut()
                && let Some(slot) = feeder.next_slot_for(row)
            {
                let sh = sketch_val(v);
                prev_sketch = Some(sh);
                feeder.record_sample(slot, sh);
            }
            self.record_hash(hash_val(v));
        }
        self.cur_sortedness = sortedness;
        if let Some(p) = prev {
            self.cur_last = Some(LastGranuleValue::Unsigned(p));
        }
    }

    fn observe_bool_range(
        &mut self,
        arr: &vortex::array::arrays::BoolArray,
        valid: &Mask,
        all_valid: bool,
        offset: usize,
        end: usize,
    ) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        let bits = arr.to_bit_buffer();
        let false_sh = hash_sketch_bytes(&[0_u8]);
        let true_sh = hash_sketch_bytes(&[1_u8]);
        for idx in offset..end {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(idx);
                }
                continue;
            }
            let v = bits.value(idx);
            if let Some(feeder) = self.sketch_feeder.as_mut()
                && let Some(slot) = feeder.next_slot_for(idx)
            {
                feeder.record_sample(slot, if v { true_sh } else { false_sh });
            }
            if let Some(LastGranuleValue::Bool(prev)) = self.cur_last {
                if v == prev {
                    self.cur_non_null = self.cur_non_null.saturating_add(1);
                    continue;
                }
                if self.cur_sortedness != GranuleSortedness::Unknown {
                    self.cur_sortedness = self.cur_sortedness.observe_cmp(v.cmp(&prev));
                }
            } else {
                self.cur_sortedness = GranuleSortedness::Constant;
            }
            self.cur_last = Some(LastGranuleValue::Bool(v));
            self.record_hash(XxHash64::oneshot(0, &[u8::from(v)]));
        }
    }

    fn record_bytes_hashes(
        &mut self,
        bytes: &[u8],
        hash: u64,
        sketch: u64,
        slot: Option<crate::vortex::col_stats::SampleSlot>,
    ) {
        if let (Some(slot), Some(feeder)) = (slot, self.sketch_feeder.as_mut()) {
            feeder.record_sample(slot, sketch);
        }
        if self.cur_sortedness == GranuleSortedness::Unknown {
            self.record_hash(hash);
        } else {
            self.observe_bytes_first_or_sorted(bytes, hash);
        }
    }

    fn resolve_inlined_hashes(
        hashes_computed: &mut u64,
        inlined_cache: &mut [(u128, u64, u64); 256],
        inlined_occ: &mut [bool; 256],
        bits: u128,
        bytes: &[u8],
        need_sketch: bool,
        empty_hashes: (u64, u64),
    ) -> (u64, u64) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        if bytes.is_empty() {
            return empty_hashes;
        }
        let cache_slot = inlined_u128_cache_slot(bits);
        if inlined_occ[cache_slot] && inlined_cache[cache_slot].0 == bits {
            let mut sh = inlined_cache[cache_slot].2;
            if need_sketch && sh == 0 {
                sh = hash_sketch_bytes(bytes);
                inlined_cache[cache_slot].2 = sh;
            }
            return (inlined_cache[cache_slot].1, sh);
        }
        *hashes_computed = hashes_computed.saturating_add(1);
        let h = XxHash64::oneshot(0, bytes);
        let sh = if need_sketch {
            hash_sketch_bytes(bytes)
        } else {
            0
        };
        inlined_cache[cache_slot] = (bits, h, sh);
        inlined_occ[cache_slot] = true;
        (h, sh)
    }

    fn resolve_ool_hashes<'a>(
        hashes_computed: &mut u64,
        ool_cache: &mut OolByteHashCache<'a>,
        bytes: &'a [u8],
        need_sketch: bool,
    ) -> (u64, u64) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        let ways = &mut ool_cache[ool_bytes_cache_set(bytes)];
        if let Some((cached, h, mut sh)) = ways[0]
            && cached == bytes
        {
            if need_sketch && sh == 0 {
                sh = hash_sketch_bytes(bytes);
                ways[0] = Some((cached, h, sh));
            }
            return (h, sh);
        }
        if let Some((cached, h, mut sh)) = ways[1]
            && cached == bytes
        {
            if need_sketch && sh == 0 {
                sh = hash_sketch_bytes(bytes);
                ways[1] = Some((cached, h, sh));
            }
            ways.swap(0, 1);
            return (h, sh);
        }
        *hashes_computed = hashes_computed.saturating_add(1);
        let h = XxHash64::oneshot(0, bytes);
        let sh = if need_sketch {
            hash_sketch_bytes(bytes)
        } else {
            0
        };
        ways[1] = ways[0];
        ways[0] = Some((bytes, h, sh));
        (h, sh)
    }

    fn observe_bytes_range(
        &mut self,
        arr: &vortex::array::arrays::VarBinViewArray,
        valid: &Mask,
        all_valid: bool,
        offset: usize,
        end: usize,
    ) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        let empty_hashes = (XxHash64::oneshot(0, b""), hash_sketch_bytes(b""));
        let raw_views = arr.views();
        let views = arr.resolved_views();
        let mut prev_in_chunk: Option<&[u8]> = None;
        let mut prev_inlined_u128: Option<u128> = None;
        let mut prev_sketch: u64 = 0;
        let mut inlined_cache: [(u128, u64, u64); 256] = [(0, 0, 0); 256];
        let mut inlined_occ = [false; 256];
        let mut ool_cache: OolByteHashCache<'_> = [[None; 2]; 256];
        for (i, view) in raw_views[offset..end].iter().enumerate() {
            let idx = offset + i;
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(idx);
                }
                continue;
            }
            let sample_slot = self
                .sketch_feeder
                .as_mut()
                .and_then(|f| f.next_slot_for(idx));
            if view.is_inlined() {
                let bits = view.as_u128();
                if prev_inlined_u128 == Some(bits) {
                    self.cur_non_null = self.cur_non_null.saturating_add(1);
                    if let Some(slot) = sample_slot {
                        if prev_sketch == 0 {
                            prev_sketch = hash_sketch_bytes(view.as_inlined().value());
                        }
                        if let Some(feeder) = self.sketch_feeder.as_mut() {
                            feeder.record_sample(slot, prev_sketch);
                        }
                    }
                    continue;
                }
                prev_inlined_u128 = Some(bits);
                let bytes = view.as_inlined().value();
                prev_in_chunk = Some(bytes);
                let (hash, sh) = Self::resolve_inlined_hashes(
                    &mut self.hashes_computed,
                    &mut inlined_cache,
                    &mut inlined_occ,
                    bits,
                    bytes,
                    sample_slot.is_some(),
                    empty_hashes,
                );
                prev_sketch = sh;
                self.record_bytes_hashes(bytes, hash, sh, sample_slot);
                continue;
            }
            prev_inlined_u128 = None;
            let bytes = views.bytes(idx);
            if prev_in_chunk == Some(bytes) {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                if let Some(slot) = sample_slot {
                    if prev_sketch == 0 {
                        prev_sketch = hash_sketch_bytes(bytes);
                    }
                    if let Some(feeder) = self.sketch_feeder.as_mut() {
                        feeder.record_sample(slot, prev_sketch);
                    }
                }
                continue;
            }
            prev_in_chunk = Some(bytes);
            let (hash, sh) = Self::resolve_ool_hashes(
                &mut self.hashes_computed,
                &mut ool_cache,
                bytes,
                sample_slot.is_some(),
            );
            prev_sketch = sh;
            self.record_bytes_hashes(bytes, hash, sh, sample_slot);
        }
    }

    fn observe_dict_granule_range(
        &mut self,
        input: &DictGranuleInput<'_>,
        range: Range<usize>,
        dict_cache: &mut DictHashCache<'_>,
    ) -> VortexResult<u64> {
        let mut prev_code: Option<usize> = None;
        let mut prev_sketch: u64 = 0;
        let mut non_null_rows = 0_u64;
        for idx in range {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !input.codes_all_valid && !input.codes_valid.value(idx) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(idx);
                }
                continue;
            }
            #[cfg(test)]
            {
                self.dict_code_reads = self.dict_code_reads.saturating_add(1);
            }
            let code = read_dict_code(input.codes_prim, idx, input.dict_len)?;
            if !input.values_all_valid && !input.values_valid.value(code) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(idx);
                }
                continue;
            }
            non_null_rows = non_null_rows.saturating_add(1);
            let sample_slot = self
                .sketch_feeder
                .as_mut()
                .and_then(|f| f.next_slot_for(idx));
            if prev_code == Some(code) {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                if let Some(slot) = sample_slot {
                    if prev_sketch == 0 {
                        prev_sketch = dict_cache
                            .resolve(code, input.dict_vals, true, &mut self.hashes_computed)
                            .1;
                    }
                    if let Some(feeder) = self.sketch_feeder.as_mut() {
                        feeder.record_sample(slot, prev_sketch);
                    }
                }
                continue;
            }
            prev_code = Some(code);
            let (hash, sh) = dict_cache.resolve(
                code,
                input.dict_vals,
                sample_slot.is_some(),
                &mut self.hashes_computed,
            );
            prev_sketch = sh;
            if let (Some(slot), Some(feeder)) = (sample_slot, self.sketch_feeder.as_mut()) {
                feeder.record_sample(slot, sh);
            }
            if self.cur_sortedness == GranuleSortedness::Unknown {
                self.record_hash(hash);
            } else {
                self.observe_dict_entry_with_hash(input.dict_vals, code, hash);
            }
        }
        Ok(non_null_rows)
    }

    /// Observes a dictionary-encoded chunk in a single code pass, resolving
    /// both code validity and dictionary-entry validity inline (never calling
    /// `dict.as_ref().validity()`, which gathers through `codes` when
    /// dictionary values are nullable), hashing each distinct dictionary entry
    /// at most once for Bloom/HLL and feeding the inline reservoir sketch from
    /// the same bounded cache.
    fn push_dict_chunk(
        &mut self,
        dict: ArrayView<'_, Dict>,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<()> {
        let len = dict.len();
        if len == 0 {
            return Ok(());
        }
        let codes_valid = dict.codes().validity()?.execute_mask(len, exec)?;
        let codes_all_valid = codes_valid.all_true();
        let codes_non_null = if codes_all_valid {
            len
        } else {
            codes_valid.true_count()
        };
        let dict_len = dict.values().len();
        let values_valid = dict.values().validity()?.execute_mask(dict_len, exec)?;
        let values_all_valid = values_valid.all_true();
        let values_non_null = if values_all_valid {
            dict_len
        } else {
            values_valid.true_count()
        };
        if codes_non_null == 0 || values_non_null == 0 {
            if let Some(feeder) = self.sketch_feeder.as_mut() {
                feeder.observe_all_null(len);
            }
            let mut remaining = len;
            while remaining > 0 {
                let take = remaining.min(AUTO_BLOOM_GRANULE_ROWS - self.cur_rows);
                self.cur_rows += take;
                self.total_rows = self.total_rows.saturating_add(take as u64);
                remaining -= take;
                if self.cur_rows == AUTO_BLOOM_GRANULE_ROWS {
                    self.finish_granule();
                }
            }
            return Ok(());
        }
        let dict_vals = ChunkValues::try_new(self.kind, dict.values(), exec)?;
        let codes_prim = dict
            .codes()
            .clone()
            .execute::<vortex::array::arrays::PrimitiveArray>(exec)?;
        if let Some(feeder) = self.sketch_feeder.as_mut() {
            feeder.begin_chunk_streaming(len);
        }
        let remaining_budget = self
            .max_packed_bytes
            .saturating_sub(self.current_live_staging_bytes());
        let mut stack_backing = [(u32::MAX, 0_u64, 0_u64); 256];
        let (mut dict_cache, dict_cache_bytes) =
            DictHashCache::new(dict_len, remaining_budget, &mut stack_backing);
        self.active_dict_cache_bytes = dict_cache_bytes;
        let live = self.current_live_staging_bytes();
        self.record_peak(live);

        let dict_input = DictGranuleInput {
            dict_vals: &dict_vals,
            codes_prim: &codes_prim,
            dict_len,
            codes_valid: &codes_valid,
            codes_all_valid,
            values_valid: &values_valid,
            values_all_valid,
        };
        let mut offset = 0usize;
        let mut chunk_non_null = 0_u64;
        let res = (|| -> VortexResult<()> {
            while offset < len {
                let rem = AUTO_BLOOM_GRANULE_ROWS - self.cur_rows;
                let take = (len - offset).min(rem);
                let end = offset + take;
                let range_non_null =
                    self.observe_dict_granule_range(&dict_input, offset..end, &mut dict_cache)?;
                chunk_non_null = chunk_non_null.saturating_add(range_non_null);
                self.cur_rows += take;
                self.total_rows = self.total_rows.saturating_add(take as u64);
                offset = end;
                if self.cur_rows == AUTO_BLOOM_GRANULE_ROWS {
                    self.finish_granule();
                }
            }
            Ok(())
        })();
        self.active_dict_cache_bytes = 0;
        if res.is_ok()
            && let Some(feeder) = self.sketch_feeder.as_mut()
        {
            feeder.finish_chunk_non_null(chunk_non_null);
        }
        res
    }

    fn observe_signed_with_hash(&mut self, signed: i64, hash: u64) {
        if let Some(LastGranuleValue::Signed(p)) = self.cur_last {
            if signed == p {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                return;
            }
            self.cur_sortedness = self.cur_sortedness.observe_cmp(signed.cmp(&p));
        } else {
            self.cur_sortedness = GranuleSortedness::Constant;
        }
        self.cur_last = Some(LastGranuleValue::Signed(signed));
        self.record_hash(hash);
    }

    fn observe_unsigned_with_hash(&mut self, unsigned: u64, hash: u64) {
        if let Some(LastGranuleValue::Unsigned(p)) = self.cur_last {
            if unsigned == p {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                return;
            }
            self.cur_sortedness = self.cur_sortedness.observe_cmp(unsigned.cmp(&p));
        } else {
            self.cur_sortedness = GranuleSortedness::Constant;
        }
        self.cur_last = Some(LastGranuleValue::Unsigned(unsigned));
        self.record_hash(hash);
    }

    /// Updates granule sortedness for one dictionary value `code` using its
    /// already-computed `hash` without re-hashing the dictionary entry.
    fn observe_dict_entry_with_hash(&mut self, values: &ChunkValues, code: usize, hash: u64) {
        match values {
            ChunkValues::Bool(arr) => {
                let v = arr.to_bit_buffer().value(code);
                if let Some(LastGranuleValue::Bool(prev)) = self.cur_last {
                    if v == prev {
                        self.cur_non_null = self.cur_non_null.saturating_add(1);
                        return;
                    }
                    self.cur_sortedness = self.cur_sortedness.observe_cmp(v.cmp(&prev));
                } else {
                    self.cur_sortedness = GranuleSortedness::Constant;
                }
                self.cur_last = Some(LastGranuleValue::Bool(v));
                self.record_hash(hash);
            }
            ChunkValues::Int8(a) => {
                self.observe_signed_with_hash(i64::from(a.as_slice::<i8>()[code]), hash);
            }
            ChunkValues::Int16(a) => {
                self.observe_signed_with_hash(i64::from(a.as_slice::<i16>()[code]), hash);
            }
            ChunkValues::Int32(a) => {
                self.observe_signed_with_hash(i64::from(a.as_slice::<i32>()[code]), hash);
            }
            ChunkValues::Int64(a) => self.observe_signed_with_hash(a.as_slice::<i64>()[code], hash),
            ChunkValues::UInt8(a) => {
                self.observe_unsigned_with_hash(u64::from(a.as_slice::<u8>()[code]), hash);
            }
            ChunkValues::UInt16(a) => {
                self.observe_unsigned_with_hash(u64::from(a.as_slice::<u16>()[code]), hash);
            }
            ChunkValues::UInt32(a) => {
                self.observe_unsigned_with_hash(u64::from(a.as_slice::<u32>()[code]), hash);
            }
            ChunkValues::UInt64(a) => {
                self.observe_unsigned_with_hash(a.as_slice::<u64>()[code], hash);
            }
            ChunkValues::Bytes(a) => {
                let bytes = a.resolved_views().bytes(code);
                self.observe_bytes_first_or_sorted(bytes, hash);
            }
            ChunkValues::Fixed(elems, width) => {
                let raw = elems.as_slice::<u8>();
                let bytes = &raw[code * width..(code + 1) * width];
                self.observe_bytes_first_or_sorted(bytes, hash);
            }
        }
    }

    fn observe_fixed_range(
        &mut self,
        elements: &vortex::array::arrays::PrimitiveArray,
        width: usize,
        valid: &Mask,
        all_valid: bool,
        offset: usize,
        end: usize,
    ) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        let raw = elements.as_slice::<u8>();
        let mut prev_in_chunk: Option<&[u8]> = None;
        let mut prev_sketch: u64 = 0;
        for idx in offset..end {
            #[cfg(test)]
            {
                self.row_visits = self.row_visits.saturating_add(1);
            }
            if !all_valid && !valid.value(idx) {
                if let Some(feeder) = self.sketch_feeder.as_mut() {
                    feeder.record_null_if_sampled(idx);
                }
                continue;
            }
            let bytes = &raw[idx * width..(idx + 1) * width];
            let sample_slot = self
                .sketch_feeder
                .as_mut()
                .and_then(|f| f.next_slot_for(idx));
            if prev_in_chunk == Some(bytes) {
                self.cur_non_null = self.cur_non_null.saturating_add(1);
                if let Some(slot) = sample_slot {
                    if prev_sketch == 0 {
                        prev_sketch = hash_sketch_bytes(bytes);
                    }
                    if let Some(feeder) = self.sketch_feeder.as_mut() {
                        feeder.record_sample(slot, prev_sketch);
                    }
                }
                continue;
            }
            prev_in_chunk = Some(bytes);
            let sh = if sample_slot.is_some() {
                hash_sketch_bytes(bytes)
            } else {
                0
            };
            prev_sketch = sh;
            if let (Some(slot), Some(feeder)) = (sample_slot, self.sketch_feeder.as_mut()) {
                feeder.record_sample(slot, sh);
            }
            let hash = XxHash64::oneshot(0, bytes);
            if self.cur_sortedness == GranuleSortedness::Unknown {
                self.record_hash(hash);
            } else {
                self.observe_bytes_first_or_sorted(bytes, hash);
            }
        }
    }

    fn observe_range(
        &mut self,
        values: &ChunkValues,
        valid: &Mask,
        all_valid: bool,
        offset: usize,
        end: usize,
    ) {
        use crate::vortex::col_stats::hash_sketch_bytes;
        match values {
            ChunkValues::Bool(arr) => self.observe_bool_range(arr, valid, all_valid, offset, end),
            ChunkValues::Int8(arr) => self.observe_signed_slice(
                arr.as_slice::<i8>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::Int16(arr) => self.observe_signed_slice(
                arr.as_slice::<i16>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::Int32(arr) => self.observe_signed_slice(
                arr.as_slice::<i32>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::Int64(arr) => self.observe_signed_slice(
                arr.as_slice::<i64>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::UInt8(arr) => self.observe_unsigned_slice(
                arr.as_slice::<u8>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::UInt16(arr) => self.observe_unsigned_slice(
                arr.as_slice::<u16>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::UInt32(arr) => self.observe_unsigned_slice(
                arr.as_slice::<u32>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::UInt64(arr) => self.observe_unsigned_slice(
                arr.as_slice::<u64>(),
                valid,
                all_valid,
                offset..end,
                |v| XxHash64::oneshot(0, &v.to_le_bytes()),
                |v| hash_sketch_bytes(&v.to_le_bytes()),
            ),
            ChunkValues::Bytes(arr) => self.observe_bytes_range(arr, valid, all_valid, offset, end),
            ChunkValues::Fixed(elements, width) => {
                self.observe_fixed_range(elements, *width, valid, all_valid, offset, end);
            }
        }
    }

    fn push_constant_chunk(
        &mut self,
        chunk: &ArrayRef,
        exec: &mut ExecutionCtx,
    ) -> VortexResult<()> {
        let len = chunk.len();
        let Some(constant) = chunk.as_opt::<vortex::array::arrays::Constant>() else {
            return Ok(());
        };
        let is_null = constant.scalar().is_null();
        let single_values = (!is_null)
            .then(|| {
                let single = chunk.slice(0..1)?;
                ChunkValues::try_new(self.kind, &single, exec)
            })
            .transpose()?;
        if let Some(feeder) = self.sketch_feeder.as_mut() {
            if let Some(ref single) = single_values {
                single.with_bytes(0, |bytes| feeder.observe_constant_bytes(len, Some(bytes)));
            } else {
                feeder.observe_all_null(len);
            }
        }
        let single_mask = Mask::new_true(1);
        // Temporarily detach `sketch_feeder` so per-granule `observe_range(0..1)`
        // does not double-feed the already-recorded constant chunk.
        let saved_feeder = self.sketch_feeder.take();

        let mut remaining = len;
        while remaining > 0 {
            let rem = AUTO_BLOOM_GRANULE_ROWS - self.cur_rows;
            let take = remaining.min(rem);
            if let Some(ref single) = single_values {
                self.observe_range(single, &single_mask, true, 0, 1);
                if take > 1 {
                    let extra = u32::try_from(take - 1).unwrap_or(u32::MAX);
                    self.cur_non_null = self.cur_non_null.saturating_add(extra);
                }
            }
            self.cur_rows += take;
            self.total_rows = self.total_rows.saturating_add(take as u64);
            remaining -= take;
            if self.cur_rows == AUTO_BLOOM_GRANULE_ROWS {
                self.finish_granule();
            }
        }
        self.sketch_feeder = saved_feeder;
        Ok(())
    }

    fn push_chunk(&mut self, chunk: &ArrayRef, exec: &mut ExecutionCtx) -> VortexResult<()> {
        let len = chunk.len();
        if len == 0 {
            return Ok(());
        }
        if chunk.as_opt::<vortex::array::arrays::Constant>().is_some() {
            return self.push_constant_chunk(chunk, exec);
        }
        if let Some(dict) = chunk.as_opt::<Dict>() {
            return self.push_dict_chunk(dict, exec);
        }
        let valid = chunk.validity()?.execute_mask(len, exec)?;
        let all_valid = valid.all_true();
        let non_null_count = if all_valid { len } else { valid.true_count() };
        let values = (non_null_count > 0)
            .then(|| ChunkValues::try_new(self.kind, chunk, exec))
            .transpose()?;
        if let Some(feeder) = self.sketch_feeder.as_mut() {
            if values.is_some() {
                feeder.begin_chunk(len, u64::try_from(non_null_count).unwrap_or(u64::MAX));
            } else {
                feeder.observe_all_null(len);
            }
        }

        let mut offset = 0usize;
        while offset < len {
            let rem = AUTO_BLOOM_GRANULE_ROWS - self.cur_rows;
            let take = (len - offset).min(rem);
            let end = offset + take;

            if let Some(values) = values.as_ref() {
                self.observe_range(values, &valid, all_valid, offset, end);
            }

            self.cur_rows += take;
            self.total_rows = self.total_rows.saturating_add(take as u64);
            offset = end;

            if self.cur_rows == AUTO_BLOOM_GRANULE_ROWS {
                self.finish_granule();
            }
        }
        Ok(())
    }

    fn finish_granule(&mut self) {
        if self.cur_rows == 0 {
            return;
        }
        let rows = self.cur_rows;
        self.total_non_null = self
            .total_non_null
            .saturating_add(u64::from(self.cur_non_null));
        if self.cur_non_null > 0 {
            self.file_hll.merge(&self.cur_hll);
        }
        let ndv_est = self
            .cur_hll
            .estimate()
            .min(u64::from(self.cur_non_null.max(1)));
        let eligible = self.cur_sortedness == GranuleSortedness::Unknown
            && self.cur_non_null >= 2
            && ndv_est >= 2
            && !self.budget_exceeded;

        let finished = if eligible {
            let own = own_sbbf_bytes(ndv_est);
            let mut deduped = std::mem::take(&mut self.staged_hashes);
            deduped.sort_unstable();
            deduped.dedup();
            deduped.shrink_to_fit();
            let stored_bytes = deduped.capacity().saturating_mul(size_of::<u64>());
            let next_retained = self.retained_bytes.saturating_add(stored_bytes);
            if next_retained.saturating_add(self.active_dict_cache_bytes) > self.max_packed_bytes
                || self.retained_bytes.saturating_add(own) > self.max_packed_bytes
            {
                drop(deduped);
                self.abort_staging_budget();
                FinishedAutoGranule {
                    rows,
                    ndv: 0,
                    own_bytes: 0,
                    staged_hashes: None,
                }
            } else {
                self.retained_bytes = next_retained;
                let live = self.current_live_staging_bytes();
                if live > self.peak_staging_bytes {
                    self.peak_staging_bytes = live;
                }
                FinishedAutoGranule {
                    rows,
                    ndv: u32::try_from(ndv_est).unwrap_or(u32::MAX),
                    own_bytes: own,
                    staged_hashes: Some(deduped),
                }
            }
        } else {
            // Release staging buffer capacity on ineligible granules so
            // `Vec::clear()` never leaves unused hash capacity resident.
            self.staged_hashes = Vec::new();
            FinishedAutoGranule {
                rows,
                ndv: 0,
                own_bytes: 0,
                staged_hashes: None,
            }
        };
        self.granules.push(finished);
        self.cur_rows = 0;
        self.cur_non_null = 0;
        self.cur_sortedness = GranuleSortedness::Empty;
        self.cur_last = None;
        self.cur_hll.clear();
    }

    /// Returns the row counts of all finalized granules (after flushing any
    /// partial trailing granule) for per-granule encoded-extent attribution.
    fn granule_row_counts(&self) -> Vec<usize> {
        self.granules.iter().map(|g| g.rows).collect()
    }

    /// Runs part-level cost election using per-granule encoded lane byte
    /// extents (`granule_lane_bytes`, aligned with `self.granules`) from the
    /// column's primary equality-scanned lane and lazily builds `Sbbf` bitsets
    /// ONLY for armed winning granules into a validated `WAB1` buffer (Zstd-3
    /// wrapped if ≥ 20% smaller). Returns `Ok(None)` if zero granules win.
    fn finish(mut self, granule_lane_bytes: &[u64]) -> VortexResult<Option<FinishedAutoBloom>> {
        self.finish_granule();
        if self.granules.is_empty() || self.budget_exceeded {
            return Ok(None);
        }
        let granule_count = self.granules.len();
        let bitmap_bytes = granule_count.div_ceil(8);
        let header_overhead = AUTO_BLOOM_HEADER_BYTES + bitmap_bytes;
        let candidates: Vec<Option<AutoBloomCandidate>> = self
            .granules
            .iter()
            .enumerate()
            .map(|(g_idx, g)| {
                g.staged_hashes.as_ref().map(|_| AutoBloomCandidate {
                    ndv: g.ndv,
                    own_bytes: g.own_bytes,
                    lane_bytes: granule_lane_bytes.get(g_idx).copied().unwrap_or(0),
                })
            })
            .collect();
        let Some((block_bytes, armed)) = choose_auto_bloom_block_size(&candidates, header_overhead)
        else {
            return Ok(None);
        };

        let armed_count = armed.iter().filter(|&&a| a).count();
        let raw_len = header_overhead
            .checked_add(armed_count.saturating_mul(block_bytes))
            .ok_or_else(|| vortex_err!("auto-bloom packed length overflow"))?;
        // Release unarmed granules' staged hashes BEFORE checking peak live
        // finalization memory (`armed_staged_bytes + raw_len <= max_packed_bytes`).
        let mut armed_staged_bytes = 0_usize;
        for (granule, &is_armed) in self.granules.iter_mut().zip(&armed) {
            if is_armed {
                if let Some(ref hashes) = granule.staged_hashes {
                    armed_staged_bytes = armed_staged_bytes
                        .saturating_add(hashes.capacity().saturating_mul(size_of::<u64>()));
                }
            } else {
                granule.staged_hashes = None;
            }
        }
        let peak_during_finish = armed_staged_bytes.saturating_add(raw_len);
        if peak_during_finish > self.max_packed_bytes {
            return Ok(None);
        }
        self.record_peak(peak_during_finish);

        let mut packed = vec![0_u8; raw_len];
        packed[0..4].copy_from_slice(&AUTO_BLOOM_MAGIC);
        packed[4..8].copy_from_slice(&ALGORITHM_V1.to_le_bytes());
        packed[8..12].copy_from_slice(&u32::try_from(AUTO_BLOOM_GRANULE_ROWS)?.to_le_bytes());
        packed[12..16].copy_from_slice(&u32::try_from(granule_count)?.to_le_bytes());
        packed[16..20].copy_from_slice(&u32::try_from(block_bytes)?.to_le_bytes());
        let bitmap_start = AUTO_BLOOM_HEADER_BYTES;
        let mut write_off = header_overhead;

        for (g_idx, (granule, is_armed)) in std::mem::take(&mut self.granules)
            .into_iter()
            .zip(armed)
            .enumerate()
        {
            if !is_armed {
                continue;
            }
            let Some(hashes) = granule.staged_hashes else {
                continue;
            };
            write_sbbf_bitset_from_hashes(
                &hashes,
                &mut packed[write_off..write_off + block_bytes],
            )?;
            drop(hashes);
            self.bitsets_built = self.bitsets_built.saturating_add(1);
            packed[bitmap_start + g_idx / 8] |= 1_u8 << (g_idx % 8);
            write_off += block_bytes;
        }
        let payload_tag = blake3::hash(&packed[AUTO_BLOOM_HEADER_BYTES..]);
        packed[20..28].copy_from_slice(&payload_tag.as_bytes()[..8]);

        let (segment_bytes, uncompressed_len, zstd_uncompressed_len) =
            self.wrap_packed_segment(packed)?;

        Ok(Some(FinishedAutoBloom {
            segment_bytes,
            uncompressed_len,
            zstd_uncompressed_len,
            granule_count,
            armed_count,
            block_bytes,
            #[cfg(test)]
            bitsets_built: self.bitsets_built,
            #[cfg(test)]
            peak_staging_bytes: self.peak_staging_bytes,
        }))
    }

    fn wrap_packed_segment(
        &mut self,
        packed: Vec<u8>,
    ) -> VortexResult<(ByteBuffer, usize, Option<u64>)> {
        let raw_buf = ByteBuffer::from(packed);
        let uncompressed_len = raw_buf.len();
        // Use Vortex's canonical `WZB1` wrap peak bound (64 KiB blocks,
        // `compress_bound`-sized output capacity, offset-table Vec, and caller
        // `raw_buf` live simultaneously). Skip wrapping if it exceeds budget.
        let zstd_wrap_peak = zstd_wrap_segment_peak_bytes(uncompressed_len);
        let (segment_bytes, zstd_uncompressed_len) = if zstd_wrap_peak <= self.max_packed_bytes {
            self.record_peak(zstd_wrap_peak);
            if let Some((wrapped, unc)) = zstd_wrap_segment(std::slice::from_ref(&raw_buf), None)? {
                (wrapped, Some(unc))
            } else {
                (raw_buf, None)
            }
        } else {
            (raw_buf, None)
        };
        Ok((segment_bytes, uncompressed_len, zstd_uncompressed_len))
    }
}

#[path = "auto_extents.rs"]
mod extents;
#[cfg(test)]
use extents::parse_written_segment_extent;
use extents::{CountingSegmentSink, WrittenSegmentExtent, stored_lane_granule_bytes_for_layout};

type OolByteHashCache<'a> = [[Option<(&'a [u8], u64, u64)>; 2]; 256];

struct DictGranuleInput<'a> {
    dict_vals: &'a ChunkValues,
    codes_prim: &'a vortex::array::arrays::PrimitiveArray,
    dict_len: usize,
    codes_valid: &'a Mask,
    codes_all_valid: bool,
    values_valid: &'a Mask,
    values_all_valid: bool,
}

struct FinishedAutoBloom {
    segment_bytes: ByteBuffer,
    uncompressed_len: usize,
    zstd_uncompressed_len: Option<u64>,
    granule_count: usize,
    armed_count: usize,
    block_bytes: usize,
    #[cfg(test)]
    bitsets_built: u64,
    #[cfg(test)]
    peak_staging_bytes: usize,
}

/// Validated metadata of a [`WyrdAutoBloomLayout`] (`wyrd.auto_bloom.v1`).
#[derive(Clone, Debug)]
pub struct AutoBloomData {
    field_id: i32,
    kind: BloomType,
    granule_rows: usize,
    granule_count: usize,
    armed_count: usize,
    block_bytes: usize,
    uncompressed_len: usize,
    zstd_uncompressed_len: Option<u64>,
    segment: SegmentId,
}

impl AutoBloomData {
    /// Column field ID (`0` if unnumbered).
    #[must_use]
    pub const fn field_id(&self) -> i32 {
        self.field_id
    }

    /// Physical type family indexed by this automatic Bloom.
    #[must_use]
    pub const fn kind(&self) -> BloomType {
        self.kind
    }

    /// Parent rows per granule (`8,192`).
    #[must_use]
    pub const fn granule_rows(&self) -> usize {
        self.granule_rows
    }

    /// Total granules covering the column.
    #[must_use]
    pub const fn granule_count(&self) -> usize {
        self.granule_count
    }

    /// Number of armed granules carrying a retained `Sbbf` filter.
    #[must_use]
    pub const fn armed_count(&self) -> usize {
        self.armed_count
    }

    /// Uniform `Sbbf` byte length per armed granule.
    #[must_use]
    pub const fn block_bytes(&self) -> usize {
        self.block_bytes
    }

    /// Segment ID holding the packed `WAB1` payload.
    #[must_use]
    pub const fn segment(&self) -> SegmentId {
        self.segment
    }
}

/// Layout vtable for `wyrd.auto_bloom.v1` (automatic per-granule Equality Blooms).
#[derive(Clone, Debug)]
pub struct WyrdAutoBloom;

/// Layout carrying automatic cost-elected per-granule Equality Blooms.
pub type WyrdAutoBloomLayout = Layout<WyrdAutoBloom>;

/// Protobuf metadata wrapper for `wyrd.auto_bloom.v1` (malformed bytes fail open).
#[derive(Debug)]
pub struct AutoBloomMetadata(pub AutoBloomLayoutMetadata);

impl SerializeMetadata for AutoBloomMetadata {
    fn serialize(self) -> Vec<u8> {
        self.0.encode_to_vec()
    }
}

impl DeserializeMetadata for AutoBloomMetadata {
    type Output = VortexResult<AutoBloomLayoutMetadata>;

    fn deserialize(metadata: &[u8]) -> VortexResult<Self::Output> {
        Ok(AutoBloomLayoutMetadata::decode(metadata).map_err(Into::into))
    }
}

/// Serialized layout metadata for `wyrd.auto_bloom.v1`.
#[derive(Clone, prost::Message)]
pub struct AutoBloomLayoutMetadata {
    #[prost(int32, tag = "1")]
    field_id: i32,
    #[prost(int32, tag = "2")]
    physical_type: i32,
    #[prost(uint32, tag = "3")]
    fixed_width: u32,
    #[prost(uint32, tag = "4")]
    algorithm: u32,
    #[prost(uint32, tag = "5")]
    granule_rows: u32,
    #[prost(uint32, tag = "6")]
    granule_count: u32,
    #[prost(uint32, tag = "7")]
    armed_count: u32,
    #[prost(uint32, tag = "8")]
    block_bytes: u32,
    #[prost(uint64, tag = "9")]
    uncompressed_len: u64,
    #[prost(optional, uint64, tag = "10")]
    zstd_uncompressed_len: Option<u64>,
}

impl AutoBloomLayoutMetadata {
    fn validate(
        &self,
        dtype: &DType,
        row_count: u64,
        segments: &[SegmentId],
    ) -> VortexResult<AutoBloomData> {
        let kind = BloomType::from_code(self.physical_type, self.fixed_width)?;
        vortex_ensure!(
            BloomType::for_dtype(dtype) == Some(kind),
            "AutoBloom physical type {kind:?} does not index column type {dtype}"
        );
        vortex_ensure_eq!(self.algorithm, ALGORITHM_V1, "Unsupported AutoBloom algo");
        vortex_ensure_eq!(segments.len(), 1, "AutoBloom requires 1 segment");
        let granule_rows = usize::try_from(self.granule_rows)?;
        let granule_count = usize::try_from(self.granule_count)?;
        let armed_count = usize::try_from(self.armed_count)?;
        let block_bytes = usize::try_from(self.block_bytes)?;
        let uncompressed_len = usize::try_from(self.uncompressed_len)?;
        vortex_ensure!(granule_rows > 0, "AutoBloom granule_rows must be > 0");
        let expected_granules = usize::try_from(row_count.div_ceil(granule_rows as u64))?;
        vortex_ensure_eq!(
            granule_count,
            expected_granules,
            "AutoBloom granule_count mismatch"
        );
        vortex_ensure!(
            armed_count > 0 && armed_count <= granule_count,
            "AutoBloom armed_count invalid"
        );
        vortex_ensure!(
            is_valid_bitset_length(block_bytes),
            "AutoBloom invalid block_bytes"
        );
        let expected_len = AUTO_BLOOM_HEADER_BYTES
            .checked_add(granule_count.div_ceil(8))
            .and_then(|n| n.checked_add(armed_count.checked_mul(block_bytes)?))
            .ok_or_else(|| vortex_err!("AutoBloom length overflow"))?;
        vortex_ensure_eq!(
            uncompressed_len,
            expected_len,
            "AutoBloom uncompressed_len mismatch"
        );
        if let Some(zlen) = self.zstd_uncompressed_len {
            vortex_ensure_eq!(
                usize::try_from(zlen)?,
                uncompressed_len,
                "AutoBloom zstd_uncompressed_len mismatch"
            );
        }
        Ok(AutoBloomData {
            field_id: self.field_id,
            kind,
            granule_rows,
            granule_count,
            armed_count,
            block_bytes,
            uncompressed_len,
            zstd_uncompressed_len: self.zstd_uncompressed_len,
            segment: segments[0],
        })
    }
}

impl VTable for WyrdAutoBloom {
    type LayoutData = Option<AutoBloomData>;
    type Metadata = AutoBloomMetadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.auto_bloom.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        let Some(data) = Option::as_ref(layout) else {
            return AutoBloomMetadata(AutoBloomLayoutMetadata::default());
        };
        let (physical_type, fixed_width) = data.kind.to_code();
        AutoBloomMetadata(AutoBloomLayoutMetadata {
            field_id: data.field_id,
            physical_type,
            fixed_width,
            algorithm: ALGORITHM_V1,
            granule_rows: u32::try_from(data.granule_rows).unwrap_or(0),
            granule_count: u32::try_from(data.granule_count).unwrap_or(0),
            armed_count: u32::try_from(data.armed_count).unwrap_or(0),
            block_bytes: u32::try_from(data.block_bytes).unwrap_or(0),
            uncompressed_len: data.uncompressed_len as u64,
            zstd_uncompressed_len: data.zstd_uncompressed_len,
        })
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &VortexResult<AutoBloomLayoutMetadata>,
    ) -> VortexResult<Self::LayoutData> {
        let data = match metadata
            .as_ref()
            .map_err(|e| vortex_err!("AutoBloom metadata decode error: {e}"))
            .and_then(|m| m.validate(args.dtype, args.row_count, &args.segment_ids))
        {
            Ok(dir) => Some(dir),
            Err(error) => {
                tracing::debug!(%error, "ignoring malformed optional wyrd.auto_bloom.v1 directory");
                None
            }
        };
        vortex_ensure_eq!(args.children.nchildren(), 1, "AutoBloom requires 1 child");
        let child = args.children.child(0, args.dtype)?;
        vortex_ensure_eq!(
            child.row_count(),
            args.row_count,
            "AutoBloom child row count mismatch"
        );
        Ok(data)
    }

    fn child_dtype(layout: &Layout<Self>, _slot: usize) -> VortexResult<DType> {
        Ok(layout.dtype().clone())
    }

    fn child_type(_layout: &Layout<Self>, _slot: usize) -> LayoutChildType {
        LayoutChildType::Transparent("data".into())
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(AutoBloomReader::try_new(
            layout.clone(),
            name,
            segment_source,
            session,
            ctx,
        )?))
    }

    fn new_plan(layout: &Layout<Self>) -> VortexResult<PlanRef> {
        super::plan::auto_bloom_plan(layout)
    }
}

/// Validates an unwrapped `WAB1` segment body against `dir`.
pub(super) fn validate_auto_bloom_segment(bytes: &[u8], dir: &AutoBloomData) -> VortexResult<()> {
    vortex_ensure_eq!(bytes.len(), dir.uncompressed_len, "WAB1 length mismatch");
    vortex_ensure!(
        bytes.len() >= AUTO_BLOOM_HEADER_BYTES && bytes[..4] == AUTO_BLOOM_MAGIC,
        "WAB1 invalid magic"
    );
    let algo = u32::from_le_bytes(
        bytes[4..8]
            .try_into()
            .map_err(|_| vortex_err!("WAB1 hdr"))?,
    );
    let g_rows = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| vortex_err!("WAB1 hdr"))?,
    ) as usize;
    let g_count = u32::from_le_bytes(
        bytes[12..16]
            .try_into()
            .map_err(|_| vortex_err!("WAB1 hdr"))?,
    ) as usize;
    let b_bytes = u32::from_le_bytes(
        bytes[16..20]
            .try_into()
            .map_err(|_| vortex_err!("WAB1 hdr"))?,
    ) as usize;
    vortex_ensure_eq!(algo, ALGORITHM_V1, "WAB1 algo mismatch");
    vortex_ensure_eq!(g_rows, dir.granule_rows, "WAB1 granule_rows mismatch");
    vortex_ensure_eq!(g_count, dir.granule_count, "WAB1 granule_count mismatch");
    vortex_ensure_eq!(b_bytes, dir.block_bytes, "WAB1 block_bytes mismatch");
    let expected_tag = blake3::hash(&bytes[AUTO_BLOOM_HEADER_BYTES..]);
    vortex_ensure!(
        bytes[20..28] == expected_tag.as_bytes()[..8],
        "WAB1 payload integrity checksum mismatch"
    );
    let bm_len = g_count.div_ceil(8);
    let bm = &bytes[AUTO_BLOOM_HEADER_BYTES..AUTO_BLOOM_HEADER_BYTES + bm_len];
    let mut armed = 0usize;
    for g in 0..g_count {
        if (bm[g / 8] >> (g % 8)) & 1 != 0 {
            armed += 1;
        }
    }
    vortex_ensure_eq!(
        armed,
        dir.armed_count,
        "WAB1 armed bitmap popcount mismatch"
    );
    Ok(())
}

/// Evaluates `probe` against validated unwrapped `WAB1` `bytes` over `rows` and
/// `mask`, returning an exclusion boolean array (`true` = excluded) aligned to
/// `mask.true_count()`. Unarmed granules conservatively retain rows (`false`).
pub(super) fn evaluate_auto_bloom_mask(
    bytes: &[u8],
    dir: &AutoBloomData,
    probe: &Probe,
    rows: &Range<u64>,
    mask: &Mask,
) -> ArrayRef {
    let out_len = mask.true_count();
    let bm_len = dir.granule_count.div_ceil(8);
    let bm = &bytes[AUTO_BLOOM_HEADER_BYTES..AUTO_BLOOM_HEADER_BYTES + bm_len];
    let filters_start = AUTO_BLOOM_HEADER_BYTES + bm_len;
    let g_rows = dir.granule_rows as u64;

    let first_g = usize::try_from(rows.start / g_rows).unwrap_or(0);
    let last_g = usize::try_from(rows.end.saturating_sub(1) / g_rows)
        .unwrap_or(0)
        .min(dir.granule_count.saturating_sub(1));

    // Precompute armed rank up to `first_g`.
    let mut rank = 0usize;
    for g in 0..first_g {
        if (bm[g / 8] >> (g % 8)) & 1 != 0 {
            rank += 1;
        }
    }

    let mut excluded = BitBufferMut::with_capacity(out_len);
    let mut any_excluded = false;
    let mut all_excluded = true;
    let mut cursor = 0usize;
    let mask_len = mask.len();

    for g in first_g..=last_g {
        let g_start = (g as u64).saturating_mul(g_rows);
        let g_end = g_start.saturating_add(g_rows);
        let ov_start = usize::try_from(g_start.max(rows.start) - rows.start).unwrap_or(mask_len);
        let ov_end = usize::try_from(g_end.min(rows.end) - rows.start)
            .unwrap_or(mask_len)
            .min(mask_len);
        if ov_start > cursor {
            let gap = mask.slice(cursor..ov_start).true_count();
            if gap > 0 {
                excluded.append_n(false, gap);
                all_excluded = false;
            }
        }
        let selected = if ov_end > ov_start {
            mask.slice(ov_start..ov_end).true_count()
        } else {
            0
        };
        cursor = cursor.max(ov_end);

        let is_armed = (bm[g / 8] >> (g % 8)) & 1 != 0;
        let current_rank = rank;
        if is_armed {
            rank += 1;
        }
        if selected == 0 {
            continue;
        }
        let granule_excluded = if is_armed {
            let f_off = filters_start + current_rank * dir.block_bytes;
            let filter = Sbbf::new(&bytes[f_off..f_off + dir.block_bytes]);
            !probe.may_match(Some(&filter))
        } else {
            false
        };
        excluded.append_n(granule_excluded, selected);
        any_excluded |= granule_excluded;
        all_excluded &= granule_excluded;
    }

    if cursor < mask_len {
        let tail = mask.slice(cursor..mask_len).true_count();
        if tail > 0 {
            excluded.append_n(false, tail);
            all_excluded = false;
        }
    }
    if all_excluded {
        ConstantArray::new(true, out_len).into_array()
    } else if !any_excluded {
        ConstantArray::new(false, out_len).into_array()
    } else {
        vortex::array::arrays::BoolArray::new(
            excluded.freeze(),
            vortex::array::validity::Validity::NonNullable,
        )
        .into_array()
    }
}

/// Unwraps (if Zstd-3 wrapped) and validates a raw `wyrd.auto_bloom.v1` segment.
pub(super) fn unwrap_and_validate_auto_bloom(
    raw: ByteBuffer,
    dir: &AutoBloomData,
) -> VortexResult<ByteBuffer> {
    let host = if let Some(unc) = dir.zstd_uncompressed_len {
        zstd_unwrap_segment(BufferHandle::new_host(raw), unc)?.to_host_sync()
    } else {
        raw
    };
    validate_auto_bloom_segment(host.as_slice(), dir)?;
    Ok(host)
}

/// V1 [`LayoutReader`] for [`WyrdAutoBloomLayout`] (`wyrd.auto_bloom.v1`).
struct AutoBloomReader {
    layout: WyrdAutoBloomLayout,
    name: Arc<str>,
    segment_source: Arc<dyn SegmentSource>,
    data: LayoutReaderRef,
    unwrapped_cache: Arc<OnceCell<Option<ByteBuffer>>>,
}

impl AutoBloomReader {
    fn try_new(
        layout: WyrdAutoBloomLayout,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<Self> {
        let data = layout.children().child(0, layout.dtype())?.new_reader(
            Arc::clone(&name),
            Arc::clone(&segment_source),
            session,
            ctx,
        )?;
        Ok(Self {
            layout,
            name,
            segment_source,
            data,
            unwrapped_cache: Arc::new(OnceCell::new()),
        })
    }
}

impl LayoutReader for AutoBloomReader {
    fn name(&self) -> &Arc<str> {
        &self.name
    }

    fn dtype(&self) -> &DType {
        self.layout.dtype()
    }

    fn row_count(&self) -> u64 {
        self.layout.row_count()
    }

    fn register_splits(
        &self,
        field_mask: &[FieldMask],
        split_range: &SplitRange,
        splits: &mut RowSplits,
    ) -> VortexResult<()> {
        self.data.register_splits(field_mask, split_range, splits)
    }

    fn pruning_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: Mask,
    ) -> VortexResult<MaskFuture> {
        let child_fut = self.data.pruning_evaluation(row_range, expr, mask)?;
        let Some(dir) = Option::as_ref(&self.layout).cloned() else {
            return Ok(child_fut);
        };
        let probe = Probe::parse(expr, self.layout.dtype(), dir.kind);
        if probe.is_unknown() {
            return Ok(child_fut);
        }
        let source = Arc::clone(&self.segment_source);
        let cache = Arc::clone(&self.unwrapped_cache);
        let rows = row_range.clone();
        Ok(MaskFuture::new(child_fut.len(), async move {
            let mask = child_fut.await?;
            if mask.all_false() {
                return Ok(mask);
            }
            let maybe_bytes = cache
                .get_or_try_init(|| async {
                    let raw = source.request(dir.segment).await?.try_into_host()?.await?;
                    match unwrap_and_validate_auto_bloom(raw, &dir) {
                        Ok(valid) => Ok::<_, vortex::error::VortexError>(Some(valid)),
                        Err(error) => {
                            tracing::debug!(%error, "skipping malformed optional auto-bloom segment");
                            Ok(None)
                        }
                    }
                })
                .await?;
            let Some(bytes) = maybe_bytes.as_ref() else {
                return Ok(mask);
            };
            let excl_arr = evaluate_auto_bloom_mask(bytes.as_slice(), &dir, &probe, &rows, &mask);
            let keep_bits = if let Some(c) = excl_arr.as_opt::<vortex::array::arrays::Constant>() {
                let is_excl = c.scalar().as_bool().value().unwrap_or(false);
                if is_excl {
                    return Ok(Mask::new_false(mask.len()));
                }
                return Ok(mask);
            } else {
                let b = excl_arr
                    .as_opt::<vortex::array::arrays::Bool>()
                    .ok_or_else(|| vortex_err!("expected Bool exclusion array"))?;
                b.to_bit_buffer()
            };
            let mut kept_rows = BitBufferMut::new_unset(mask.len());
            let mut pos = 0usize;
            for (idx, selected) in mask.to_bit_buffer().iter().enumerate() {
                if selected {
                    if !keep_bits.value(pos) {
                        kept_rows.set(idx);
                    }
                    pos += 1;
                }
            }
            Ok(mask.bitand(&Mask::from_buffer(kept_rows.freeze())))
        }))
    }

    fn filter_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<MaskFuture> {
        self.data.filter_evaluation(row_range, expr, mask)
    }

    fn projection_evaluation(
        &self,
        row_range: &Range<u64>,
        expr: &BoundExpression,
        mask: MaskFuture,
    ) -> VortexResult<ArrayFuture> {
        self.data.projection_evaluation(row_range, expr, mask)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Streaming writer strategy that evaluates automatic per-granule Equality
/// Blooms during the existing single encode pass, emitting `wyrd.auto_bloom.v1`
/// only when at least one unsorted granule strictly wins cost election.
///
/// When `hll_out` is provided, also publishes the full-column dense [`Hll10`]
/// registers and exact non-null row count collected in the same hash pass so
/// a parent [`crate::vortex::ndv::WyrdNdvStrategy`] emits `wyrd.ndv.v1` with
/// zero duplicate hashing.
pub struct WyrdAutoBloomStrategy {
    field_id: i32,
    column_name: Option<String>,
    max_packed_bytes: usize,
    hll_out: Option<SharedColumnHll>,
    child: Arc<dyn LayoutStrategy>,
}

impl WyrdAutoBloomStrategy {
    /// Creates an automatic Bloom writer wrapping `child` for `field_id`,
    /// optionally sharing its computed full-column [`Hll10`] and fused column
    /// sketch via `hll_out`.
    #[must_use]
    pub fn new(
        field_id: i32,
        column_name: Option<String>,
        hll_out: Option<SharedColumnHll>,
        child: Arc<dyn LayoutStrategy>,
    ) -> Self {
        Self {
            field_id,
            column_name,
            max_packed_bytes: BLOOM_V2_MAX_PACKED_BYTES,
            hll_out,
            child,
        }
    }
}

#[async_trait]
impl LayoutStrategy for WyrdAutoBloomStrategy {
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
            return self
                .child
                .write_stream(ctx, segment_sink, stream, eof, session)
                .await;
        };
        if !ctx.allows_layout(&WyrdAutoBloom.id()) {
            return self
                .child
                .write_stream(ctx, segment_sink, stream, eof, session)
                .await;
        }

        let accumulator = Arc::new(Mutex::new(AutoBloomAccumulator::new_with_column(
            kind,
            self.max_packed_bytes,
            self.column_name.clone(),
        )));
        let acc_stream = Arc::clone(&accumulator);
        let compute_session = session.clone();
        let stream = SequentialStreamAdapter::new(
            dtype.clone(),
            stream.map(move |item| {
                let (sequence_id, chunk) = item?;
                let mut exec = compute_session.create_execution_ctx();
                let mut guard = acc_stream
                    .lock()
                    .map_err(|_| vortex_err!("AutoBloom accumulator lock poisoned"))?;
                guard.push_chunk(&chunk, &mut exec)?;
                drop(guard);
                Ok((sequence_id, chunk))
            }),
        )
        .sendable();

        let seg_extents: Arc<Mutex<HashMap<SegmentId, WrittenSegmentExtent>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let counting_sink: SegmentSinkRef = Arc::new(CountingSegmentSink {
            inner: Arc::clone(&segment_sink),
            extents: Arc::clone(&seg_extents),
        });
        let data = self
            .child
            .write_stream(ctx, counting_sink, stream, eof.split_off(), session)
            .await?;

        let mut accumulator = Arc::try_unwrap(accumulator)
            .map_err(|_| vortex_err!("AutoBloom accumulator still shared after stream ended"))?
            .into_inner()
            .map_err(|_| vortex_err!("AutoBloom accumulator lock poisoned"))?;
        accumulator.finish_granule();
        let sketch_summary = accumulator
            .sketch_feeder
            .take()
            .map(crate::vortex::col_stats::ColumnSketchFeeder::finish);
        if let Some(ref hll_out) = self.hll_out
            && let Ok(mut guard) = hll_out.lock()
        {
            *guard = Some((
                accumulator.file_hll.clone(),
                accumulator.total_non_null,
                sketch_summary,
            ));
        }
        let granule_rows = accumulator.granule_row_counts();
        let granule_lane_bytes = {
            let map = seg_extents
                .lock()
                .map_err(|_| vortex_err!("CountingSegmentSink lock poisoned"))?;
            stored_lane_granule_bytes_for_layout(&data, &map, &granule_rows)?
        };
        let Some(finished) = accumulator.finish(&granule_lane_bytes)? else {
            return Ok(data);
        };

        let seg_id = segment_sink
            .write(eof.advance(), vec![finished.segment_bytes])
            .await?;
        Ok(LayoutParts::new(
            WyrdAutoBloom,
            dtype,
            data.row_count(),
            vec![seg_id],
            layout_children(vec![data]),
            Some(AutoBloomData {
                field_id: self.field_id,
                kind,
                granule_rows: AUTO_BLOOM_GRANULE_ROWS,
                granule_count: finished.granule_count,
                armed_count: finished.armed_count,
                block_bytes: finished.block_bytes,
                uncompressed_len: finished.uncompressed_len,
                zstd_uncompressed_len: finished.zstd_uncompressed_len,
                segment: seg_id,
            }),
        )
        .into_layout())
    }
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod p12_tests;
