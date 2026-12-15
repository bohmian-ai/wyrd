//! Ingestion kernels for fixed-width keys and fixed keys paired with a string.

use datafusion::execution::memory_pool::MemoryLimit;

use crate::oracle::hash_partition::PartitionPlan;

use super::super::key_layout::{COUNT_FRONT_MAX_BYTES, CountFront, CountFrontOutcome, FixedKeyCol};
use super::swwc::{INGEST_SWWC_BURST, SwwcHeapScratch};
use super::{
    AccSlot, AggKind, Arc, BorrowedDict, CompactFixed64StrKey, DataFusionResult, DecodedSegment,
    DenseU32Mode, DenseU32Table, DictCodes, FixedIntKey, FixedKeySchema, GermanStr, GroupKey,
    HashedGermanStr, LocalByteHasher, MemoryPool, RowSelection, STR_NULL_HASH, ScatterSpec,
    SegmentScratchBufs, StrArena, StrStore, VortexColumn, WorkerKeyState, WorkerScratch,
    extract_retained_flat_dict_any, hash_opt_bytes, mix_u64, mix_u128, update_direct_aggs_slice,
    visit_dict_codes,
};

/// Partition-count threshold up to which count-only scatter appends directly
/// into active destination blocks; higher fanout (`512..=2,048`) stages bursts
/// through [`SwwcHeapScratch`] to preserve TLB locality.
const DIRECT_SCATTER_MAX_PARTS: usize = 256;

impl<K: GroupKey> WorkerKeyState<K> {
    /// Appends one pre-collapsed `(key, run_len)` RLE entry directly into
    /// partition `p`'s active scatter block, invoking the cold rollover path
    /// only when the active block is absent, full, or in non-RLE mode.
    #[inline]
    pub(super) fn push_scatter_rle_direct(&mut self, p: usize, key: K, run_len: u16) {
        if self.oom_err.is_none() {
            let cur_limit = self.active_block_limit(p, true);
            let part = &mut self.scatter_parts[p];
            if part.keys.len() < cur_limit && !part.keys.is_empty() && !part.run_lens.is_empty() {
                part.keys.push(key);
                part.run_lens.push(run_len);
                return;
            }
        }
        self.push_scatter_rle_direct_slow(p, key, run_len);
    }

    /// Cold rollover path for [`Self::push_scatter_rle_direct`].
    #[cold]
    #[inline(never)]
    fn push_scatter_rle_direct_slow(&mut self, p: usize, key: K, run_len: u16) {
        if !self.roll_scatter_block(p, 1, true) {
            return;
        }
        let part = &mut self.scatter_parts[p];
        part.keys.push(key);
        part.run_lens.push(run_len);
    }

    /// Appends a pre-collapsed `run_len` RLE run directly into partition `p`,
    /// splitting into `u16::MAX` chunks only when `run_len > u16::MAX`.
    ///
    /// # Panics
    ///
    /// Panics only if an internal clamped `u16` conversion invariant fails
    /// (unreachable).
    #[inline]
    pub(super) fn push_scatter_rle_run_direct(&mut self, p: usize, key: K, mut run_len: u64) {
        if let Ok(chunk) = u16::try_from(run_len) {
            self.push_scatter_rle_direct(p, key, chunk);
            return;
        }
        while run_len > 0 {
            let chunk = u16::try_from(run_len.min(u64::from(u16::MAX))).expect("clamped to u16");
            self.push_scatter_rle_direct(p, key, chunk);
            if self.oom_err.is_some() {
                return;
            }
            run_len -= u64::from(chunk);
        }
    }

    /// Borrows or lazily initializes this worker's [`CountFront`],
    /// pre-admitting its slot array against [`Self::scatter_res`] and falling
    /// back cleanly to bypass mode on tight memory or disabled L2.
    fn take_or_init_count_front(&mut self) -> CountFront<K> {
        if let Some(front) = self.count_front.take() {
            return front;
        }
        if self.l2_max_entries == 0 || !self.scatter_parts[0].cols.is_empty() {
            return CountFront::bypassed();
        }
        let mut budget = (self.l2_budget_bytes / 2).min(COUNT_FRONT_MAX_BYTES);
        if let Some(pool) = self.memory_pool()
            && let MemoryLimit::Finite(limit) = pool.memory_limit()
        {
            let avail = limit.saturating_sub(pool.reserved());
            budget = budget.min(avail / 4);
        }
        let cap = CountFront::<K>::capacity_for_budget(budget);
        if cap == 0 {
            return CountFront::bypassed();
        }
        let need = CountFront::<K>::required_bytes(cap);
        if let Some(res) = self.scatter_res.as_mut()
            && res.try_grow(need).is_err()
        {
            return CountFront::bypassed();
        }
        CountFront::with_capacity(cap)
    }

    /// Returns a checked-out [`CountFront`] to this worker state.
    #[inline]
    fn return_count_front(&mut self, front: CountFront<K>) {
        self.count_front = Some(front);
    }

    /// Drains any resident [`CountFront`] entries into active scatter blocks,
    /// releases the front's slot array, and shrinks [`Self::scatter_res`] by
    /// only the front's exact allocation while preserving independently
    /// admitted scatter and spill reservations.
    pub(super) fn drain_count_front(&mut self) {
        let Some(front) = self.count_front.take() else {
            return;
        };
        let front_bytes = front.allocated_bytes();
        if front_bytes == 0 {
            self.count_front = Some(front);
            return;
        }
        let plan = self.partition_plan();
        front.drain_into(|key, hash, count| {
            let p = plan.partition_for_hash(hash);
            self.push_scatter_rle_run_direct(p, key, count);
        });
        self.release_scatter_credit();
        self.count_front = Some(CountFront::bypassed());
        if let Some(res) = self.scatter_res.as_mut() {
            res.shrink(front_bytes.min(res.size()));
        }
    }
}

/// Unified count-only scatter lane pairing a worker-owned [`CountFront`] with
/// direct destination writes (`<= 256` partitions) or heap-only SWWC staging
/// (`> 256` partitions, avoiding any stack staging buffer initialization).
struct CountScatterLane<K: GroupKey> {
    /// Runtime partition routing plan.
    plan: PartitionPlan,
    /// Bounded two-home pre-aggregation front checked out from the worker.
    front: CountFront<K>,
    /// Reusable heap SWWC staging used only when `num_partitions > DIRECT_SCATTER_MAX_PARTS`.
    heap: Option<SwwcHeapScratch<K>>,
}

impl<K: GroupKey> CountScatterLane<K> {
    /// Borrows staging and front state from `state`. Returns `None` if wide
    /// heap staging admission fails (recording the refusal on `state`).
    #[inline]
    fn from_state(state: &mut WorkerKeyState<K>) -> Option<Self> {
        let plan = state.partition_plan();
        let heap = if plan.num_partitions() > DIRECT_SCATTER_MAX_PARTS {
            Some(state.take_or_alloc_swwc_heap(true)?)
        } else {
            None
        };
        let front = state.take_or_init_count_front();
        Some(Self { plan, front, heap })
    }

    /// Emits a pre-collapsed `(key, hash, run_len)` directly to destination
    /// partition blocks (`<= 256` partitions) or stages it into heap SWWC
    /// bursts (`> 256` partitions).
    #[inline]
    fn emit_raw(&mut self, key: K, hash: u64, mut run_len: u64, state: &mut WorkerKeyState<K>) {
        let p = self.plan.partition_for_hash(hash);
        let Some(h) = self.heap.as_mut() else {
            state.push_scatter_rle_run_direct(p, key, run_len);
            return;
        };
        while run_len > 0 {
            let chunk = u16::try_from(run_len.min(u64::from(u16::MAX))).expect("clamped to u16");
            let buf_slot = &mut h.buf[p];
            let rle_slot = &mut h.rle_lens[p];
            let len_slot = &mut h.lens[p];
            let cur = usize::from(*len_slot);
            buf_slot[cur] = key;
            rle_slot[cur] = chunk;
            if cur + 1 == INGEST_SWWC_BURST {
                state.push_scatter_rle_burst(p, buf_slot, rle_slot);
                *len_slot = 0;
            } else {
                *len_slot = u8::try_from(cur + 1).expect("burst fits in u8");
            }
            run_len -= u64::from(chunk);
        }
    }

    /// Folds `(key, hash, run_len)` through [`Self::front`], emitting evicted
    /// or bypassed records and switching cleanly to bypass mode on low locality.
    #[inline]
    fn push_run(
        &mut self,
        key: K,
        hash: u64,
        run_len: u64,
        store: &StrStore<'_>,
        state: &mut WorkerKeyState<K>,
    ) {
        match self
            .front
            .probe_or_evict(key, hash, run_len, store, &mut state.cmp_scratch)
        {
            Ok(CountFrontOutcome::Absorbed) => {}
            Ok(CountFrontOutcome::Bypass) => self.emit_raw(key, hash, run_len, state),
            Ok(CountFrontOutcome::Evicted(ek, eh, ec)) => {
                self.emit_raw(ek, eh, ec, state);
                if self.front.observe_bypass() {
                    self.switch_to_bypass(state);
                }
            }
            Err(err) => state.record_err(err),
        }
    }

    /// Drains [`Self::front`] into scatter storage, releases its slot backing
    /// and reservation, and switches to permanent bypass mode.
    #[cold]
    #[inline(never)]
    fn switch_to_bypass(&mut self, state: &mut WorkerKeyState<K>) {
        let front = std::mem::replace(&mut self.front, CountFront::bypassed());
        state.return_count_front(front);
        state.drain_count_front();
        self.front = state.take_or_init_count_front();
    }

    /// Flushes any partial wide heap SWWC bursts and returns reusable staging
    /// and [`CountFront`] state back to `state`.
    #[inline]
    fn finish(self, state: &mut WorkerKeyState<K>) {
        if let Some(mut h) = self.heap {
            let num_parts = self.plan.num_partitions();
            state.preadmit_swwc_flush(
                h.lens
                    .iter()
                    .copied()
                    .enumerate()
                    .take(num_parts)
                    .map(|(p, cnt)| (p, usize::from(cnt))),
                true,
            );
            for (p, cnt) in h.lens.iter_mut().enumerate().take(num_parts) {
                let n = usize::from(*cnt);
                if n > 0 {
                    state.push_scatter_rle_burst(p, &h.buf[p][..n], &h.rle_lens[p][..n]);
                    *cnt = 0;
                }
            }
            state.release_scatter_credit();
            state.return_swwc_heap(h);
        }
        state.return_count_front(self.front);
    }
}

/// Scatters fixed-width count-only runs through [`CountScatterLane`],
/// returning the number of key hashes computed.
fn scatter_fixed_count_runs_via_front<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
) -> usize {
    if keys.is_empty() {
        return 0;
    }
    if state.l2_max_entries == 0 {
        return state.scatter_fixed_count_only_runs(keys);
    }
    let Some(mut lane) = CountScatterLane::<K>::from_state(state) else {
        return 0;
    };
    let store = StrStore::single(&[], &[]);
    let mut hashes = 0usize;
    let mut pos = 0usize;
    while pos < keys.len() {
        let k = keys[pos];
        let start = pos;
        pos += 1;
        while pos < keys.len() && keys[pos] == k {
            pos += 1;
        }
        let h = k.hash_fixed();
        hashes += 1;
        lane.push_run(k, h, (pos - start) as u64, &store, state);
    }
    lane.finish(state);
    hashes
}

/// Attempts zero-copy extraction of single-column non-null primitive `u32`
/// keys directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn try_extract_u32_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            Ok(extract_u32_primitive_slice(array, *offset, seg.len, out))
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            extract_u32_packed_slice(array, *offset, seg.len, ctx, out)
        }
        _ => Ok(false),
    }
}

/// Copies a non-null [`vortex::array::arrays::PrimitiveArray`] slice `[off..off + len]`
/// of `<= 32`-bit integers directly into `out` as raw `u32` bit patterns.
fn extract_u32_primitive_slice(
    array: &vortex::array::arrays::PrimitiveArray,
    off: usize,
    len: usize,
    out: &mut Vec<u32>,
) -> bool {
    let end = off + len;
    out.clear();
    out.reserve(len);
    match array.ptype() {
        vortex::dtype::PType::I32 => {
            out.extend(
                array.as_slice::<i32>()[off..end]
                    .iter()
                    .map(|&v| v.cast_unsigned()),
            );
            true
        }
        vortex::dtype::PType::U32 => {
            out.extend_from_slice(&array.as_slice::<u32>()[off..end]);
            true
        }
        vortex::dtype::PType::I16 => {
            out.extend(
                array.as_slice::<i16>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U16 => {
            out.extend(
                array.as_slice::<u16>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v)),
            );
            true
        }
        vortex::dtype::PType::I8 => {
            out.extend(
                array.as_slice::<i8>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U8 => {
            out.extend(
                array.as_slice::<u8>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v)),
            );
            true
        }
        _ => false,
    }
}

/// Streams a non-null FastLanes [`VortexColumn::PackedPrimitive`] slice
/// `[off..off + len]` of `<= 32`-bit integers directly into `out`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn extract_u32_packed_slice(
    array: &vortex::array::ArrayRef,
    off: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    let sliced = if off == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(off..off + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    out.clear();
    out.reserve(len);
    macro_rules! stream_u32 {
        ($ty:ty, $conv:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    for &v in chunk {
                        out.push(($conv)(v));
                    }
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            stream_u32!(i32, i32::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            stream_u32!(u32, |v: u32| v)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            stream_u32!(i16, |v: i16| u32::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            stream_u32!(u16, u32::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            stream_u32!(i8, |v: i8| u32::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            stream_u32!(u8, u32::from)
        }
        _ => false,
    };
    Ok(handled)
}

/// Canonicalizes an `f32` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// low 32 bits of a `u64` for packed fixed-key hashing and equality.
#[inline]
fn canon_f32_bits(v: f32) -> u64 {
    let bits = if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    };
    u64::from(bits)
}

/// Canonicalizes an `f64` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// 64 raw bits for packed fixed-key hashing and equality.
#[inline]
fn canon_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

/// Returns `true` when every column in `schema` has a directly packable
/// [`VortexColumn::Primitive`] or FastLanes [`VortexColumn::PackedPrimitive`]
/// representation in `seg`.
fn can_pack_u64_keys_direct(schema: &FixedKeySchema, seg: &DecodedSegment) -> bool {
    schema.cols.iter().all(|col| {
        if matches!(col.data_type, arrow::datatypes::DataType::Boolean) {
            return false;
        }
        match &seg.columns[col.proj_col] {
            VortexColumn::Primitive { array, .. } => matches!(
                array.ptype(),
                vortex::dtype::PType::I8
                    | vortex::dtype::PType::U8
                    | vortex::dtype::PType::I16
                    | vortex::dtype::PType::U16
                    | vortex::dtype::PType::I32
                    | vortex::dtype::PType::U32
                    | vortex::dtype::PType::I64
                    | vortex::dtype::PType::U64
                    | vortex::dtype::PType::F32
                    | vortex::dtype::PType::F64
            ),
            VortexColumn::PackedPrimitive { array, .. } => matches!(
                array.dtype(),
                vortex::dtype::DType::Primitive(
                    vortex::dtype::PType::I8
                        | vortex::dtype::PType::U8
                        | vortex::dtype::PType::I16
                        | vortex::dtype::PType::U16
                        | vortex::dtype::PType::I32
                        | vortex::dtype::PType::U32
                        | vortex::dtype::PType::I64
                        | vortex::dtype::PType::U64,
                    _
                )
            ),
            _ => false,
        }
    })
}

/// Packs one typed value slice into `out` at `col`'s bit offset and optional
/// null-bit position, writing fresh words when `is_first` is `true` and
/// OR-ing into existing words otherwise.
#[inline]
fn pack_typed_slice_u64<T: Copy>(
    vals: &[T],
    validity: &vortex::mask::Mask,
    validity_offset: usize,
    col: &FixedKeyCol,
    is_first: bool,
    out: &mut [u64],
    to_bits: impl Fn(T) -> u64,
) {
    let mask = if col.bit_width == 64 {
        u64::MAX
    } else {
        (1u64 << col.bit_width) - 1
    };
    let null_mask = col.null_bit.map_or(0u64, |nb| 1u64 << nb);
    let shift = col.bit_offset;
    if validity.all_true() {
        if is_first {
            for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                *dst = null_mask | ((to_bits(v) & mask) << shift);
            }
        } else {
            for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                *dst |= null_mask | ((to_bits(v) & mask) << shift);
            }
        }
    } else if is_first {
        for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
            *dst = if validity.value(validity_offset + r) {
                null_mask | ((to_bits(v) & mask) << shift)
            } else {
                0
            };
        }
    } else {
        for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
            if validity.value(validity_offset + r) {
                *dst |= null_mask | ((to_bits(v) & mask) << shift);
            }
        }
    }
}

/// Packs one [`VortexColumn::Primitive`] key column into `out`, returning
/// `false` if the primitive type is unsupported (e.g. `F16`).
fn pack_primitive_col_u64(
    col: &FixedKeyCol,
    is_first: bool,
    array: &vortex::array::arrays::PrimitiveArray,
    validity: &vortex::mask::Mask,
    offset: usize,
    out: &mut [u64],
) -> bool {
    use vortex::dtype::PType;
    let end = offset + out.len();
    match array.ptype() {
        PType::I8 => {
            let s = &array.as_slice::<i8>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U8 => {
            let s = &array.as_slice::<u8>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I16 => {
            let s = &array.as_slice::<i16>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U16 => {
            let s = &array.as_slice::<u16>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I32 => {
            let s = &array.as_slice::<i32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U32 => {
            let s = &array.as_slice::<u32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I64 => {
            let s = &array.as_slice::<i64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, i64::cast_unsigned);
        }
        PType::U64 => {
            let s = &array.as_slice::<u64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| v);
        }
        PType::F32 => {
            let s = &array.as_slice::<f32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, canon_f32_bits);
        }
        PType::F64 => {
            let s = &array.as_slice::<f64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, canon_f64_bits);
        }
        PType::F16 => return false,
    }
    true
}

/// Streams one FastLanes [`VortexColumn::PackedPrimitive`] key column into
/// `out` via 1,024-element L1 stack chunks, returning `Ok(false)` when the
/// underlying encoding is not handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn pack_packed_col_u64(
    col: &FixedKeyCol,
    is_first: bool,
    array: &vortex::array::ArrayRef,
    validity: &vortex::mask::Mask,
    offset: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut [u64],
) -> DataFusionResult<bool> {
    let len = out.len();
    let sliced = if offset == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    macro_rules! pack_fl_u64 {
        ($ty:ty, $to_bits:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            let mut row = 0usize;
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    let dst = &mut out[row..row + chunk.len()];
                    pack_typed_slice_u64(
                        chunk,
                        validity,
                        offset + row,
                        col,
                        is_first,
                        dst,
                        $to_bits,
                    );
                    row += chunk.len();
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            pack_fl_u64!(i8, |v: i8| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            pack_fl_u64!(u8, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            pack_fl_u64!(i16, |v: i16| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            pack_fl_u64!(u16, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            pack_fl_u64!(i32, |v: i32| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            pack_fl_u64!(u32, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
            pack_fl_u64!(i64, i64::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
            pack_fl_u64!(u64, |v: u64| v)
        }
        _ => false,
    };
    Ok(handled)
}

/// Directly packs any `<= 64`-bit [`FixedKeySchema`] (single-column non-null,
/// single-column nullable, or multi-column nullable/non-null) into `out` without
/// staging through `pack_segment_u128` + copying whenever every key column is a
/// [`VortexColumn::Primitive`] or FastLanes [`VortexColumn::PackedPrimitive`].
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`),
/// or `Ok(false)` to fall back to `pack_segment_u128` for unsupported column
/// encodings (e.g. `Dict`, `RunEnd`, `Constant`, `ArrowFallback`, or `Boolean`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
///
/// # Panics
///
/// Panics if `schema.total_bits > 64` or if a column's `proj_col` or slice
/// `[offset..offset + seg.len]` is out of bounds.
pub(super) fn try_pack_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.is_empty() {
        out.clear();
        out.resize(seg.len, 0u64);
        return Ok(true);
    }
    if try_extract_u64_keys_direct(schema, seg, ctx, out)? {
        return Ok(true);
    }
    if !can_pack_u64_keys_direct(schema, seg) {
        return Ok(false);
    }

    out.clear();
    out.resize(seg.len, 0u64);
    for (col_idx, col) in schema.cols.iter().enumerate() {
        let is_first = col_idx == 0;
        let ok = match &seg.columns[col.proj_col] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } => pack_primitive_col_u64(col, is_first, array, validity, *offset, out),
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                ..
            } => pack_packed_col_u64(col, is_first, array, validity, *offset, ctx, out)?,
            _ => false,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Attempts zero-copy extraction of single-column non-null integer `u64` keys
/// directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn try_extract_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            Ok(extract_u64_primitive_slice(array, *offset, seg.len, out))
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            extract_u64_packed_slice(array, *offset, seg.len, ctx, out)
        }
        _ => Ok(false),
    }
}

/// Copies a non-null [`vortex::array::arrays::PrimitiveArray`] slice `[off..off + len]`
/// of `<= 64`-bit integers directly into `out` as raw `u64` bit patterns.
fn extract_u64_primitive_slice(
    array: &vortex::array::arrays::PrimitiveArray,
    off: usize,
    len: usize,
    out: &mut Vec<u64>,
) -> bool {
    let end = off + len;
    out.clear();
    out.reserve(len);
    match array.ptype() {
        vortex::dtype::PType::I64 => {
            out.extend(
                array.as_slice::<i64>()[off..end]
                    .iter()
                    .map(|&v| v.cast_unsigned()),
            );
            true
        }
        vortex::dtype::PType::U64 => {
            out.extend_from_slice(&array.as_slice::<u64>()[off..end]);
            true
        }
        vortex::dtype::PType::I32 => {
            out.extend(
                array.as_slice::<i32>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U32 => {
            out.extend(
                array.as_slice::<u32>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        vortex::dtype::PType::I16 => {
            out.extend(
                array.as_slice::<i16>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U16 => {
            out.extend(
                array.as_slice::<u16>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        vortex::dtype::PType::I8 => {
            out.extend(
                array.as_slice::<i8>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U8 => {
            out.extend(
                array.as_slice::<u8>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        _ => false,
    }
}

/// Streams a non-null FastLanes [`VortexColumn::PackedPrimitive`] slice
/// `[off..off + len]` of `<= 64`-bit integers directly into `out`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn extract_u64_packed_slice(
    array: &vortex::array::ArrayRef,
    off: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    let sliced = if off == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(off..off + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    out.clear();
    out.reserve(len);
    macro_rules! stream_u64 {
        ($ty:ty, $conv:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    for &v in chunk {
                        out.push(($conv)(v));
                    }
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
            stream_u64!(i64, i64::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
            stream_u64!(u64, |v: u64| v)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            stream_u64!(i32, |v: i32| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            stream_u64!(u32, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            stream_u64!(i16, |v: i16| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            stream_u64!(u16, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            stream_u64!(i8, |v: i8| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            stream_u64!(u8, u64::from)
        }
        _ => false,
    };
    Ok(handled)
}

/// Runs bounded-hash L2 pre-aggregation directly over fixed-width `keys` with
/// consecutive-key run detection and direct columnar/dictionary aggregate
/// accumulation (avoiding `(K, u64)` key-hash materialization and skipping
/// [`SegmentScratchBufs::resolve_scatter_view`] whenever all aggregates are
/// handled directly).
///
/// Returns the number of leading rows consumed in L2 (`keys.len()` when all
/// rows fit in L2, or `consumed < keys.len()` once `state` transitions to
/// scattered mode).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or fallback scatter column resolution fails.
pub(super) fn ingest_fixed_l2_only<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<usize> {
    if keys.is_empty() || state.is_scattered() {
        return Ok(0);
    }
    let (seg, aggs, scatter_spec) = plan;
    if aggs.is_empty() || (aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar)) {
        let (consumed, hashes) = state.ingest_fixed_count_star_l2(keys, aggs);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
        return Ok(consumed);
    }
    let (consumed, hashes, overflowed) =
        state.prepare_fixed_l2_slots(keys, aggs, &mut bufs.work.l2_slot_indices);
    bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    if consumed > 0 {
        let num_aggs = state.num_aggs();
        let fallback_aggs = update_direct_aggs_slice(
            state.l2_accs_mut(),
            num_aggs,
            aggs,
            seg,
            &bufs.work.l2_slot_indices,
            selection,
            scratch,
        )?;
        if !fallback_aggs.is_empty() {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let row_indices = selection.prefix_slice(work.l2_slot_indices.len());
            let l2_accs = state.l2_accs_mut();
            for &agg_idx in &fallback_aggs {
                let kind = &aggs[agg_idx];
                let col = resolved.col_for_agg(agg_idx);
                AccSlot::update_l2_single_agg_from_resolved(
                    l2_accs,
                    (num_aggs, agg_idx, kind),
                    col,
                    &work.l2_slot_indices,
                    row_indices,
                    &store,
                );
            }
        }
    }
    if overflowed {
        state.enter_scatter_mode();
    }
    Ok(consumed)
}

/// Ingests fixed-width `keys` into `state`, running direct bounded-hash L2
/// pre-aggregation first and seamlessly scattering any overflow tail with
/// consecutive-key run detection.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or scatter column resolution fails.
pub(super) fn ingest_fixed_slice_into_worker<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let consumed = ingest_fixed_l2_only(state, keys, selection, plan, scratch, bufs)?;
    if state.has_oom_err() || consumed >= keys.len() {
        return Ok(());
    }
    let (seg, aggs, scatter_spec) = plan;
    let tail_keys = &keys[consumed..];
    if scatter_spec.l2_scatter_cols().is_empty() || aggs.is_empty() {
        let hashes = scatter_fixed_count_runs_via_front(state, tail_keys);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    } else {
        let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
        let hashes =
            state.scatter_fixed_slice_with_cols(tail_keys, selection, consumed, resolved, work);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    }
    Ok(())
}

/// Extracts or packs `FixedU32` keys for `seg`, splitting nullable rows into
/// `non_null_rows` and `null_rows` when `has_nulls` is `true`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction or
/// packing fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
fn extract_u32_segment_keys(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
    u32_keys: &mut Vec<u32>,
    non_null_rows: &mut Vec<u32>,
    null_rows: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    if try_extract_u32_keys_direct(schema, seg, scratch.ctx, u32_keys)? {
        return Ok(false);
    }
    let has_nulls = schema.pack_segment_u128_with_nulls(
        seg,
        scratch.dict_cache,
        scratch.ctx,
        &mut bufs.fixed_keys,
        &mut bufs.key_valid_buf,
    )?;
    u32_keys.reserve(bufs.fixed_keys.len());
    if has_nulls {
        non_null_rows.reserve(bufs.fixed_keys.len());
        for (r, &w) in bufs.fixed_keys.iter().enumerate() {
            let r32 = u32::try_from(r).expect("segment row fits in u32");
            if bufs.key_valid_buf[r] != 0 {
                u32_keys.push(u32::from_u128_word(w));
                non_null_rows.push(r32);
            } else {
                null_rows.push(r32);
            }
        }
    } else {
        for &w in &bufs.fixed_keys {
            u32_keys.push(u32::from_u128_word(w));
        }
    }
    Ok(has_nulls)
}

/// Ingests the leading in-range prefix of `u32_keys` into an active
/// [`DenseU32Table`], returning the first row index outside the dense range.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct or fallback
/// aggregate decoding fails.
fn ingest_u32_dense_prefix(
    tbl: &mut DenseU32Table,
    u32_keys: &[u32],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<usize> {
    if u32_keys.is_empty() {
        return Ok(0);
    }
    let (seg, aggs, scatter_spec) = plan;
    if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
        return Ok(tbl.ingest_count_star(u32_keys));
    }
    let tail_start = tbl.prepare_slots(u32_keys, aggs, &mut bufs.work.l2_slot_indices);
    if tail_start > 0 {
        let fallback_aggs =
            tbl.update_direct_aggs(aggs, seg, &bufs.work.l2_slot_indices, selection, scratch)?;
        if !fallback_aggs.is_empty() {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            tbl.update_fallback_aggs(
                &fallback_aggs,
                aggs,
                resolved,
                &work.l2_slot_indices,
                selection,
                &store,
            );
        }
    }
    Ok(tail_start)
}

/// Ingests one segment for `FixedU32`, using direct-indexed [`DenseU32Table`]
/// L2 mode when keys fit in the bounded dense range and falling back cleanly
/// (once, mid-segment if needed) to bounded-hash [`WorkerKeyState<u32>`] L2 and
/// radix scatter mode without widening keys to `u128` or materializing
/// intermediate `(u32, u64)` hash buffers.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
pub(super) fn ingest_fixed_u32_segment(
    state: &mut WorkerKeyState<u32>,
    dense: &mut DenseU32Mode,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u32_keys = std::mem::take(&mut bufs.u32_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u32_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = extract_u32_segment_keys(
            schema,
            seg,
            scratch,
            bufs,
            &mut u32_keys,
            &mut non_null_rows,
            &mut null_rows,
        )?;
        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };

        if matches!(dense, DenseU32Mode::Pending) && !u32_keys.is_empty() {
            let grant_bytes = state.dense_grant_bytes();
            if let Some(tbl) = DenseU32Table::try_init_with_grant_and_pool(
                &u32_keys,
                aggs,
                grant_bytes,
                state.memory_pool(),
            ) {
                *dense = DenseU32Mode::Active(tbl);
            } else {
                *dense = DenseU32Mode::Hash;
            }
        }

        let tail_start = if let DenseU32Mode::Active(tbl) = dense {
            let consumed = ingest_u32_dense_prefix(tbl, &u32_keys, selection, plan, scratch, bufs)?;
            if consumed < u32_keys.len() {
                // Out-of-range key arrived: flush dense table once and transition to Hash.
                tbl.flush_into_parts(state);
                state.take_oom_err()?;
                *dense = DenseU32Mode::Hash;
            }
            consumed
        } else {
            0
        };

        // Handle full segment (Hash / Pending->Hash) or out-of-range tail directly in bounded L2/scatter.
        if tail_start < u32_keys.len() {
            let tail_keys = &u32_keys[tail_start..];
            let tail_sel = if has_nulls {
                RowSelection::Selected(&non_null_rows[tail_start..])
            } else if tail_start == 0 {
                RowSelection::Dense
            } else {
                // Reuse non_null_rows to pass `tail_start..u32_keys.len()`.
                non_null_rows.clear();
                non_null_rows.reserve(tail_keys.len());
                for r in tail_start..u32_keys.len() {
                    non_null_rows.push(u32::try_from(r).expect("segment row fits in u32"));
                }
                RowSelection::Selected(&non_null_rows)
            };
            ingest_fixed_slice_into_worker(state, tail_keys, tail_sel, plan, scratch, bufs)?;
        }

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u32_keys = u32_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Ingests one segment for `FixedU64`, extracting single-column non-null
/// integer keys directly without widening to `u128` and routing through
/// run-aware bounded L2 / radix scatter ingestion.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
pub(super) fn ingest_fixed_u64_segment(
    state: &mut WorkerKeyState<u64>,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u64_keys = std::mem::take(&mut bufs.u64_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u64_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = if try_extract_u64_keys_direct(schema, seg, scratch.ctx, &mut u64_keys)? {
            false
        } else {
            let hn = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if hn {
                u64_keys.reserve(bufs.fixed_keys.len());
                non_null_rows.reserve(bufs.fixed_keys.len());
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if bufs.key_valid_buf[r] != 0 {
                        u64_keys.push(u64::from_u128_word(w));
                        non_null_rows.push(r32);
                    } else {
                        null_rows.push(r32);
                    }
                }
            } else {
                u64_keys.reserve(bufs.fixed_keys.len());
                for &w in &bufs.fixed_keys {
                    u64_keys.push(u64::from_u128_word(w));
                }
            }
            hn
        };

        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };
        ingest_fixed_slice_into_worker(state, &u64_keys, selection, plan, scratch, bufs)?;

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u64_keys = u64_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Borrowed `(key, hash)` slice paired with its selected source row indices.
type KeyHashSplit<'a, K> = (&'a [(K, u64)], &'a [u32]);

/// Borrowed lazy empty-string worker state slot paired with its governing
/// query memory pool and scatter column specification.
pub(super) struct LazyEmptyLane<'a, E: GroupKey> {
    /// Lazily initialized empty-string worker state.
    pub(super) state: &'a mut Option<Box<WorkerKeyState<E>>>,
    /// Optional governing memory pool.
    pub(super) pool: Option<&'a Arc<dyn MemoryPool>>,
    /// Scatter column specification matching the main lane.
    pub(super) scatter_spec: &'a ScatterSpec,
}

/// Fixed-width key word and paired `FixedPlusStr` main-lane [`GroupKey`]
/// unifying narrow 64-bit ([`CompactFixed64StrKey`], 32 B) and wide 128-bit
/// (`(u128, HashedGermanStr)`, 48 B) execution without duplicating ingest loops.
pub(super) trait FixedPlusStrWord: FixedIntKey {
    /// Main-lane [`GroupKey`] for non-empty and `NULL` strings.
    type MainKey: GroupKey;

    /// Combines a packed fixed key word with `(gs, str_hash)` into
    /// `(main_key, combined_hash)`.
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64);

    /// Computes the combined 64-bit hash for `(self, str_hash)`.
    fn hash_main(self, str_hash: u64) -> u64;
}

impl FixedPlusStrWord for u64 {
    type MainKey = CompactFixed64StrKey;

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            CompactFixed64StrKey::new(self, gs, str_hash),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u64(self) ^ str_hash.rotate_left(17)
    }
}

impl FixedPlusStrWord for u128 {
    type MainKey = (u128, HashedGermanStr);

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            (self, HashedGermanStr::new(gs, str_hash)),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u128(self) ^ str_hash.rotate_left(17)
    }
}

/// Shared split ingestion for `FixedPlusStr` driving both the `main` state and
/// the lazily-initialized narrow (`u64`) or wide (`u128`) empty-string state
/// from a single [`super::ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if scatter column
/// resolution or dictionary decoding fails.
///
/// # Panics
///
/// Panics if `main_split.0.len() != main_split.1.len()`, if
/// `empty_split.0.len() != empty_split.1.len()`, or if any selected row index
/// is out of bounds for `plan.0` (`seg.len`).
pub(super) fn ingest_fixed_plus_str_split<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    empty_side: LazyEmptyLane<'_, W>,
    main_split: KeyHashSplit<'_, W::MainKey>,
    empty_split: KeyHashSplit<'_, W>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (main_khs, main_rows) = main_split;
    let (empty_khs, empty_rows) = empty_split;
    let (seg, aggs, scatter_spec) = plan;
    let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
    let main_sel = if main_rows.len() == seg.len {
        RowSelection::Dense
    } else {
        RowSelection::Selected(main_rows)
    };
    main.ingest_segment_selection(main_khs, main_sel, resolved, aggs, scratch, work);
    if !empty_rows.is_empty() {
        let es = WorkerKeyState::empty_lane_like(
            empty_side.state,
            main,
            aggs,
            empty_side.scatter_spec,
            empty_side.pool,
        )?;
        let empty_sel = if empty_rows.len() == seg.len {
            RowSelection::Dense
        } else {
            RowSelection::Selected(empty_rows)
        };
        es.ingest_segment_selection(empty_khs, empty_sel, resolved, aggs, scratch, work);
    }
    Ok(())
}

/// Borrowed view over a `VortexColumn::Dict` segment slice for fused
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
pub(super) struct DictSlice<'a> {
    /// Dictionary code buffer.
    pub(super) codes: &'a DictCodes,
    /// Code validity mask.
    pub(super) codes_validity: &'a vortex::mask::Mask,
    /// Dictionary values array.
    pub(super) values: &'a vortex::array::ArrayRef,
    /// Starting row offset inside `codes`.
    pub(super) offset: usize,
    /// Number of rows in the segment.
    pub(super) len: usize,
}

/// Resolved string-key classification for one dictionary code during
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
enum DictCodeKey {
    /// Non-null empty string (`""`), routed to the empty-string lane.
    Empty,
    /// Non-empty string or SQL `NULL`, routed to the main lane as
    /// `(GermanStr, hash)`.
    Main(GermanStr, u64),
}

/// Representation-specific dictionary code reader feeding the unified
/// `FixedPlusStr` count-only ingest stage.
trait FixedPlusStrDictReader {
    /// Resolves dictionary `code` (a valid code index) into either
    /// [`DictCodeKey::Empty`] or [`DictCodeKey::Main`].
    ///
    /// # Panics
    ///
    /// Panics if `code` exceeds `u32::MAX` or the underlying dictionary bounds.
    fn resolve_code(&mut self, code: usize) -> DictCodeKey;

    /// Returns the `(GermanStr, hash)` pair used when a row's dictionary code
    /// is SQL `NULL`.
    fn null_key(&self) -> (GermanStr, u64);

    /// Returns the unique dictionary code representing `""` when one exists so
    /// [`DictCountSource`] can route empty strings without clobbering its
    /// cached non-empty code.
    #[inline]
    fn unique_empty_code(&self) -> Option<usize> {
        None
    }
}

/// Dictionary code reader over a governed `16 B/code` front-coded fingerprint
/// table ([`crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry`]).
struct FrontCodedFp128Reader<'a> {
    /// Cached front-coded fingerprint entry.
    fp_entry: &'a crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
    /// Registered slot in `SharedBorrowedDictRegistry` for lazy survivor decode.
    dict_slot: u32,
    /// `true` when the dictionary values array contains no SQL `NULL` entries.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    unique_empty: Option<u32>,
}

impl FixedPlusStrDictReader for FrontCodedFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        if !self.dict_all_valid && !self.fp_entry.table.is_valid(c32) {
            return DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH);
        }
        if self
            .unique_empty
            .map_or_else(|| self.fp_entry.is_empty_code(c32), |ec| ec == c32)
        {
            return DictCodeKey::Empty;
        }
        let [fp_lo, fp_hi] = self.fp_entry.table.fingerprints[code];
        DictCodeKey::Main(
            GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
            fp_lo,
        )
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }

    #[inline]
    fn unique_empty_code(&self) -> Option<usize> {
        self.unique_empty.map(|c| c as usize)
    }
}

/// Dictionary code reader over a cache-resident flat dictionary
/// ([`crate::storage::file_cache::RetainedFlatDict`]) paired with cached
/// `16 B/code` `Fp128` fingerprints.
struct FlatDictFp128Reader<'a> {
    /// Cache-resident flat dictionary for emptiness and null checks.
    retained: &'a crate::storage::file_cache::RetainedFlatDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
}

impl FixedPlusStrDictReader for FlatDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        match self.retained.get_bytes(c32) {
            Some(b"") => DictCodeKey::Empty,
            Some(_) => {
                let [fp_lo, fp_hi] = self.entry_fps[code];
                DictCodeKey::Main(
                    GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                    fp_lo,
                )
            }
            None => DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH),
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Dictionary code reader over a decoded `VarBinView` dictionary paired with
/// cached `16 B/code` `Fp128` fingerprints.
struct DecodedDictFp128Reader<'a> {
    /// Cached string dictionary metadata (validity and emptiness checks).
    cached: &'a super::super::vector::CachedStrDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
    /// `true` when all dictionary entries are non-null.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for DecodedDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        if self.dict_all_valid || self.cached.validity.value(code) {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            let [fp_lo, fp_hi] = self.entry_fps[code];
            DictCodeKey::Main(
                GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                fp_lo,
            )
        } else {
            DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH)
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }

    #[inline]
    fn unique_empty_code(&self) -> Option<usize> {
        self.fast_empty
    }
}

/// Fallback dictionary code reader over a non-decoded
/// [`super::super::vector::CachedStrDict`] using inline/borrowed [`GermanStr`] hashing.
struct CachedStrDictReader<'a> {
    /// Cached string dictionary.
    cached: &'a mut super::super::vector::CachedStrDict,
    /// Per-worker byte hasher.
    hasher: &'a LocalByteHasher,
    /// Precomputed hash for SQL `NULL`.
    null_hash: u64,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for CachedStrDictReader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        let (gs, sh) = self.cached.resolve(code, self.hasher);
        DictCodeKey::Main(gs, sh)
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::NULL, self.null_hash)
    }

    #[inline]
    fn unique_empty_code(&self) -> Option<usize> {
        self.fast_empty
    }
}

/// Flushes a single RLE run into `state`, routing unit runs through
/// [`WorkerKeyState::ingest_count_only_row`] and multi-row runs through
/// [`WorkerKeyState::ingest_count_only_run`].
#[inline]
fn flush_direct_count_run<K: GroupKey>(
    state: &mut WorkerKeyState<K>,
    key: K,
    hash: u64,
    run_len: u64,
    aggs: &[AggKind],
    local_dicts: &[BorrowedDict],
    arena: &StrArena,
) {
    if run_len == 1 {
        state.ingest_count_only_row(key, hash, aggs, local_dicts, arena);
    } else {
        state.ingest_count_only_run(key, hash, run_len, aggs, local_dicts, arena);
    }
}

/// Lazily initializes `es` like `main` and records one empty-string run into L2/scatter.
#[inline]
fn emit_lazy_empty_run<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut LazyEmptyLane<'_, W>,
    fixed: W,
    run_len: u64,
    aggs: &[AggKind],
    local_dicts: &[BorrowedDict],
    arena: &StrArena,
) {
    let es_state =
        match WorkerKeyState::empty_lane_like(es.state, main, aggs, es.scatter_spec, es.pool) {
            Ok(s) => s,
            Err(err) => {
                main.record_err(err);
                return;
            }
        };
    flush_direct_count_run(
        es_state,
        fixed,
        fixed.hash_fixed(),
        run_len,
        aggs,
        local_dicts,
        arena,
    );
}

/// Sink interface for the single shared `FixedPlusStr` count-only ingest stage.
///
/// Receives pre-collapsed `(fixed, run_len)` and `(fixed, gs, sh, run_len)`
/// runs, keeping `empty_str` lazy until an empty string arrives and routing
/// scattered lanes through [`CountScatterLane`].
trait FixedPlusStrCountSink<W: FixedPlusStrWord> {
    /// Records `run_len` consecutive rows whose string key is `""`.
    fn push_empty_run(&mut self, fixed: W, run_len: u64);

    /// Records `run_len` consecutive rows whose string key is non-empty or `NULL`.
    fn push_main_run(&mut self, fixed: W, gs: GermanStr, sh: u64, run_len: u64);
}

/// Fast scattered-mode count-only sink used when `main` is scattered and
/// `empty_str` is either absent or already scattered.
struct ScatteredCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state (already in scattered mode).
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Lazily initialized empty-string worker state and admission context.
    es: LazyEmptyLane<'a, W>,
    /// Aggregate kinds used only if an empty string lazily opens `es` in L2.
    aggs: &'a [AggKind],
    /// Worker-local dictionary snapshot.
    local_dicts: &'a [BorrowedDict],
    /// Worker-local string arena.
    arena: &'a StrArena,
    /// Two-home front + direct/wide scatter lane for `main`.
    main_lane: CountScatterLane<W::MainKey>,
    /// Two-home front + direct/wide scatter lane for `es` when already scattered.
    es_lane: Option<CountScatterLane<W>>,
}

impl<'a, W: FixedPlusStrWord> ScatteredCountSink<'a, W> {
    /// Creates a new scattered count-only sink over scattered `main` and lazy `es`.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: LazyEmptyLane<'a, W>,
        aggs: &'a [AggKind],
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Option<Self> {
        let main_lane = CountScatterLane::from_state(main)?;
        let es_lane = if let Some(es_state) = es.state.as_deref_mut()
            && es_state.is_scattered()
        {
            let Some(lane) = CountScatterLane::from_state(es_state) else {
                main_lane.finish(main);
                return None;
            };
            Some(lane)
        } else {
            None
        };
        Some(Self {
            main,
            es,
            aggs,
            local_dicts,
            arena,
            main_lane,
            es_lane,
        })
    }

    /// Flushes partial wide SWWC bursts and returns front state to `main` and `es`.
    fn finish(self) {
        self.main_lane.finish(self.main);
        if let Some(lane) = self.es_lane
            && let Some(es_state) = self.es.state.as_deref_mut()
        {
            lane.finish(es_state);
        }
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for ScatteredCountSink<'_, W> {
    #[inline]
    fn push_empty_run(&mut self, fixed: W, run_len: u64) {
        if let Some(lane) = self.es_lane.as_mut()
            && let Some(es_state) = self.es.state.as_deref_mut()
        {
            let store = StrStore::single(self.local_dicts, self.arena.as_slice());
            lane.push_run(fixed, fixed.hash_fixed(), run_len, &store, es_state);
            return;
        }
        emit_lazy_empty_run(
            self.main,
            &mut self.es,
            fixed,
            run_len,
            self.aggs,
            self.local_dicts,
            self.arena,
        );
    }

    #[inline]
    fn push_main_run(&mut self, fixed: W, gs: GermanStr, sh: u64, run_len: u64) {
        let (key, hash) = fixed.make_main_key_and_hash(gs, sh);
        let store = StrStore::single(self.local_dicts, self.arena.as_slice());
        self.main_lane
            .push_run(key, hash, run_len, &store, self.main);
    }
}

/// Hybrid count-only sink used while at least one lane is still in L2 mode,
/// independently attaching [`CountScatterLane`] to whichever lane is already
/// scattered and keeping `empty_str` lazy until needed.
struct HybridCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state.
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Lazily initialized empty-string worker state and admission context.
    es: LazyEmptyLane<'a, W>,
    /// Aggregate kinds for count updates.
    aggs: &'a [AggKind],
    /// Worker-local dictionary snapshot.
    local_dicts: &'a [BorrowedDict],
    /// Worker-local string arena.
    arena: &'a StrArena,
    /// Optional scatter lane when `main` is already scattered.
    main_lane: Option<CountScatterLane<W::MainKey>>,
    /// Optional scatter lane when `es` is present and already scattered.
    es_lane: Option<CountScatterLane<W>>,
}

impl<'a, W: FixedPlusStrWord> HybridCountSink<'a, W> {
    /// Creates a new hybrid count-only sink, attaching scatter lanes to any
    /// lane already in scattered mode.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: LazyEmptyLane<'a, W>,
        aggs: &'a [AggKind],
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Option<Self> {
        let main_lane = if main.is_scattered() {
            Some(CountScatterLane::from_state(main)?)
        } else {
            None
        };
        let es_lane = if let Some(es_state) = es.state.as_deref_mut()
            && es_state.is_scattered()
        {
            let Some(lane) = CountScatterLane::from_state(es_state) else {
                if let Some(ml) = main_lane {
                    ml.finish(main);
                }
                return None;
            };
            Some(lane)
        } else {
            None
        };
        Some(Self {
            main,
            es,
            aggs,
            local_dicts,
            arena,
            main_lane,
            es_lane,
        })
    }

    /// Flushes any attached scatter lanes back into `main` and `es`.
    fn finish(self) {
        if let Some(lane) = self.main_lane {
            lane.finish(self.main);
        }
        if let Some(lane) = self.es_lane
            && let Some(es_state) = self.es.state.as_deref_mut()
        {
            lane.finish(es_state);
        }
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for HybridCountSink<'_, W> {
    #[inline]
    fn push_empty_run(&mut self, fixed: W, run_len: u64) {
        if let Some(lane) = self.es_lane.as_mut()
            && let Some(es_state) = self.es.state.as_deref_mut()
        {
            let store = StrStore::single(self.local_dicts, self.arena.as_slice());
            lane.push_run(fixed, fixed.hash_fixed(), run_len, &store, es_state);
            return;
        }
        emit_lazy_empty_run(
            self.main,
            &mut self.es,
            fixed,
            run_len,
            self.aggs,
            self.local_dicts,
            self.arena,
        );
    }

    #[inline]
    fn push_main_run(&mut self, fixed: W, gs: GermanStr, sh: u64, run_len: u64) {
        let (key, hash) = fixed.make_main_key_and_hash(gs, sh);
        if let Some(lane) = self.main_lane.as_mut() {
            let store = StrStore::single(self.local_dicts, self.arena.as_slice());
            lane.push_run(key, hash, run_len, &store, self.main);
        } else {
            flush_direct_count_run(
                self.main,
                key,
                hash,
                run_len,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
    }
}

/// Source feeding rows into the single shared `FixedPlusStr` count-only ingest
/// stage.
trait FixedPlusStrCountSource<W: FixedPlusStrWord> {
    /// Feeds every row in this segment into `sink`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if unpacking dictionary
    /// codes fails.
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()>;
}

/// Dictionary-backed count-only source collapsing consecutive identical
/// `(fixed, code)` pairs in registers before resolving codes or building keys.
struct DictCountSource<'a, W: FixedPlusStrWord, R: FixedPlusStrDictReader> {
    /// Segment dictionary slice.
    dict: DictSlice<'a>,
    /// Vortex execution context for FastLanes code unpacking.
    ctx: &'a mut vortex::array::ExecutionCtx,
    /// Packed fixed-width keys aligned with `dict.len`.
    fixed_keys: &'a [W],
    /// Representation-specific dictionary code reader.
    reader: R,
}

impl<W: FixedPlusStrWord, R: FixedPlusStrDictReader> DictCountSource<'_, W, R> {
    /// Fast non-null dictionary feed when a single `empty_code` holds `""`,
    /// routing empty rows directly without clobbering the cached non-empty key.
    ///
    /// # Errors
    ///
    /// Propagates dictionary code unpacking errors.
    fn feed_all_valid_fast_empty<S: FixedPlusStrCountSink<W>>(
        self,
        empty_code: usize,
        sink: &mut S,
    ) -> DataFusionResult<()> {
        const UNSET: u64 = u64::MAX;
        let fixed_keys = self.fixed_keys;
        let mut reader = self.reader;
        let (null_gs, null_sh) = reader.null_key();
        let mut cached_code = UNSET;
        let mut cached_main = (null_gs, null_sh);
        let mut prev_is_empty = false;
        let mut prev_fixed = W::ZERO;
        let mut prev_code = UNSET;
        let mut run_len = 0u64;

        let flush_prev =
            |sink: &mut S, is_empty: bool, fixed: W, main: (GermanStr, u64), len: u64| {
                if is_empty {
                    sink.push_empty_run(fixed, len);
                } else {
                    sink.push_main_run(fixed, main.0, main.1, len);
                }
            };

        visit_dict_codes(
            self.dict.codes,
            self.dict.offset,
            self.dict.len,
            self.ctx,
            |r, code| {
                let fixed = fixed_keys[r];
                if code == empty_code {
                    if run_len > 0 && prev_is_empty && fixed == prev_fixed {
                        run_len += 1;
                        return;
                    }
                    if run_len > 0 {
                        flush_prev(sink, prev_is_empty, prev_fixed, cached_main, run_len);
                    }
                    prev_is_empty = true;
                    prev_fixed = fixed;
                    run_len = 1;
                    return;
                }
                let code_tag = u64::from(u32::try_from(code).expect("dict code fits in u32"));
                if run_len > 0 && !prev_is_empty && code_tag == prev_code && fixed == prev_fixed {
                    run_len += 1;
                    return;
                }
                if run_len > 0 {
                    flush_prev(sink, prev_is_empty, prev_fixed, cached_main, run_len);
                }
                if code_tag != cached_code {
                    match reader.resolve_code(code) {
                        DictCodeKey::Main(gs, sh) => {
                            cached_main = (gs, sh);
                            cached_code = code_tag;
                        }
                        DictCodeKey::Empty => {
                            prev_is_empty = true;
                            prev_fixed = fixed;
                            run_len = 1;
                            return;
                        }
                    }
                }
                prev_is_empty = false;
                prev_code = code_tag;
                prev_fixed = fixed;
                run_len = 1;
            },
        )?;
        if run_len > 0 {
            flush_prev(sink, prev_is_empty, prev_fixed, cached_main, run_len);
        }
        Ok(())
    }
}

impl<W: FixedPlusStrWord, R: FixedPlusStrDictReader> FixedPlusStrCountSource<W>
    for DictCountSource<'_, W, R>
{
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        /// Sentinel `cached_code` value representing no cached dictionary entry.
        const UNSET_CODE_SENTINEL: u64 = u64::MAX;
        /// Sentinel `cached_code` value representing a SQL `NULL` code entry.
        const NULL_CODE_SENTINEL: u64 = u64::MAX - 1;

        if self.dict.codes_validity.all_true()
            && let Some(empty_code) = self.reader.unique_empty_code()
        {
            return self.feed_all_valid_fast_empty(empty_code, sink);
        }

        let off = self.dict.offset;
        let fixed_keys = self.fixed_keys;
        let mut reader = self.reader;
        let (null_gs, null_sh) = reader.null_key();
        let mut cached_code: u64 = UNSET_CODE_SENTINEL;
        let mut cached_key = DictCodeKey::Main(null_gs, null_sh);
        let mut prev_fixed = W::ZERO;
        let mut run_len = 0u64;

        let emit = |sink: &mut S, fixed: W, key: DictCodeKey, len: u64| match key {
            DictCodeKey::Empty => sink.push_empty_run(fixed, len),
            DictCodeKey::Main(gs, sh) => sink.push_main_run(fixed, gs, sh, len),
        };

        if self.dict.codes_validity.all_true() {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                let code_tag = u64::from(u32::try_from(code).expect("dict code fits in u32"));
                if run_len > 0 && code_tag == cached_code && fixed == prev_fixed {
                    run_len += 1;
                    return;
                }
                if run_len > 0 {
                    emit(sink, prev_fixed, cached_key, run_len);
                }
                if code_tag != cached_code {
                    cached_key = reader.resolve_code(code);
                    cached_code = code_tag;
                }
                prev_fixed = fixed;
                run_len = 1;
            })?;
        } else {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                let is_valid = self.dict.codes_validity.value(off + r);
                let code_tag = if is_valid {
                    u64::from(u32::try_from(code).expect("dict code fits in u32"))
                } else {
                    NULL_CODE_SENTINEL
                };
                if run_len > 0 && code_tag == cached_code && fixed == prev_fixed {
                    run_len += 1;
                    return;
                }
                if run_len > 0 {
                    emit(sink, prev_fixed, cached_key, run_len);
                }
                if code_tag != cached_code {
                    cached_key = if is_valid {
                        reader.resolve_code(code)
                    } else {
                        DictCodeKey::Main(null_gs, null_sh)
                    };
                    cached_code = code_tag;
                }
                prev_fixed = fixed;
                run_len = 1;
            })?;
        }
        if run_len > 0 {
            emit(sink, prev_fixed, cached_key, run_len);
        }
        Ok(())
    }
}

/// Pre-resolved `(fixed_keys, str_keys)` count-only source feeding the shared
/// count-only stage with consecutive-row run collapsing.
struct ResolvedCountSource<'a, W: FixedPlusStrWord> {
    /// Packed fixed-width keys.
    fixed_keys: &'a [W],
    /// Pre-resolved `(GermanStr, hash)` pairs.
    str_keys: &'a [(GermanStr, u64)],
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSource<W> for ResolvedCountSource<'_, W> {
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        let mut iter = self.fixed_keys.iter().zip(self.str_keys.iter());
        let Some((&first_fixed, &(first_gs, first_sh))) = iter.next() else {
            return Ok(());
        };
        let mut prev_fixed = first_fixed;
        let mut prev_gs = first_gs;
        let mut prev_raw = first_gs.to_u64_pair();
        let mut prev_sh = first_sh;
        let mut run_len = 1u64;
        for (&fixed, &(gs, sh)) in iter {
            let raw = gs.to_u64_pair();
            if fixed == prev_fixed && raw == prev_raw {
                run_len += 1;
                continue;
            }
            if prev_gs.is_empty_non_null() {
                sink.push_empty_run(prev_fixed, run_len);
            } else {
                sink.push_main_run(prev_fixed, prev_gs, prev_sh, run_len);
            }
            prev_fixed = fixed;
            prev_gs = gs;
            prev_raw = raw;
            prev_sh = sh;
            run_len = 1;
        }
        if prev_gs.is_empty_non_null() {
            sink.push_empty_run(prev_fixed, run_len);
        } else {
            sink.push_main_run(prev_fixed, prev_gs, prev_sh, run_len);
        }
        Ok(())
    }
}

/// Single shared `FixedPlusStr` `COUNT(*)` ingest stage for all dictionary and
/// pre-resolved string representations.
///
/// Dispatches once per segment between pure scattered SWWC run staging (when
/// `main` is scattered and `es` is either unallocated or scattered) and hybrid
/// L2/SWWC staging (independently enabling SWWC for whichever lane is already
/// scattered), keeping `es` lazy until an empty string arrives.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if `source` fails to unpack
/// dictionary codes.
///
/// # Panics
///
/// Panics if internal partition-index, dictionary-code, or L2 slot-index
/// invariants are violated.
fn ingest_fixed_plus_str_count_only<W: FixedPlusStrWord, Src: FixedPlusStrCountSource<W>>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: LazyEmptyLane<'_, W>,
    aggs: &[AggKind],
    local_dicts: &[BorrowedDict],
    arena: &StrArena,
    source: Src,
) -> DataFusionResult<()> {
    let es_ready_scattered = es.state.as_deref().is_none_or(WorkerKeyState::is_scattered);
    if main.is_scattered() && es_ready_scattered {
        let Some(mut sink) = ScatteredCountSink::new(main, es, aggs, local_dicts, arena) else {
            return Ok(());
        };
        source.feed(&mut sink)?;
        sink.finish();
    } else {
        let Some(mut sink) = HybridCountSink::new(main, es, aggs, local_dicts, arena) else {
            return Ok(());
        };
        source.feed(&mut sink)?;
        sink.finish();
    }
    Ok(())
}

/// Attempts `FixedPlusStr` `COUNT(*)` ingestion using governed `16 B/code`
/// front-coded `Fp128` dictionary fingerprints, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if fingerprint resolution,
/// registration, or code unpacking fails.
fn try_ingest_front_coded_dict_count<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: LazyEmptyLane<'_, W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<bool> {
    let Some(fp_entry) =
        crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(dict.values, scratch.ctx)?
    else {
        return Ok(false);
    };
    let dict_slot = scratch.shared_dicts.register_front_coded_fingerprints(
        dict.values,
        Arc::clone(&fp_entry),
        scratch.ctx.session(),
    )?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let reader = FrontCodedFp128Reader {
        dict_all_valid: fp_entry.table.validity.is_none(),
        unique_empty: fp_entry.unique_empty_code(),
        fp_entry: fp_entry.as_ref(),
        dict_slot,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )?;
    Ok(true)
}

/// Attempts `FixedPlusStr` `COUNT(*)` ingestion using a cache-resident flat
/// dictionary with `Fp128` fingerprints, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding,
/// fingerprint generation, or code unpacking fails.
fn try_ingest_flat_dict_count<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: LazyEmptyLane<'_, W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<bool> {
    let Some(retained) = extract_retained_flat_dict_any(dict.values) else {
        return Ok(false);
    };
    let (dict_slot, decoded) = scratch
        .shared_dicts
        .get_or_decode_varbinview(dict.values, scratch.ctx)?;
    let entry_fps = scratch
        .shared_dicts
        .entry_fp128_for_decoded(dict_slot, &decoded)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let reader = FlatDictFp128Reader {
        retained: &retained,
        entry_fps: entry_fps.as_slice(),
        dict_slot,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )?;
    Ok(true)
}

/// Fused single-pass `FixedPlusStr` `COUNT(*)` Dict ingestion generic over
/// narrow 64-bit ([`CompactFixed64StrKey`] / `u64`) or wide 128-bit
/// (`(u128, HashedGermanStr)` / `u128`) key lanes.
///
/// Selects the narrowest representation reader (governed `16 B/code`
/// front-coded `Fp128`, cache-resident flat-dict `Fp128`, decoded `VarBinView`
/// `Fp128`, or fallback [`super::super::vector::CachedStrDict`]) and feeds it into the
/// single shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary resolution,
/// `Fp128` registration, or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if `fixed_keys.len() < dict.len`, if any decoded dictionary code is
/// out of bounds for the resolved dictionary or exceeds `u32::MAX`, or if
/// `dict.offset + dict.len` exceeds `dict.codes_validity.len()`.
pub(super) fn ingest_fixed_plus_str_dict_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: LazyEmptyLane<'_, W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<()> {
    let es_state = es.state;
    let es_pool = es.pool;
    let es_spec = es.scatter_spec;
    if try_ingest_front_coded_dict_count(
        main,
        LazyEmptyLane {
            state: es_state,
            pool: es_pool,
            scatter_spec: es_spec,
        },
        dict,
        aggs,
        scratch,
        fixed_keys,
    )? {
        return Ok(());
    }
    if try_ingest_flat_dict_count(
        main,
        LazyEmptyLane {
            state: es_state,
            pool: es_pool,
            scatter_spec: es_spec,
        },
        dict,
        aggs,
        scratch,
        fixed_keys,
    )? {
        return Ok(());
    }

    let (cached, was_hit) =
        scratch
            .dict_cache
            .get_or_decode_str(dict.values, scratch.shared_dicts, scratch.ctx)?;
    if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    if let BorrowedDict::Decoded(ref decoded) = cached.dict {
        let dict_slot = cached.dict_slot;
        let entry_fps = scratch
            .shared_dicts
            .entry_fp128_for_decoded(dict_slot, decoded)?;
        let reader = DecodedDictFp128Reader {
            cached,
            entry_fps: entry_fps.as_slice(),
            dict_slot,
            dict_all_valid: cached.validity.all_true(),
            fast_empty: cached.fast_empty_str_code(),
        };
        let source = DictCountSource {
            dict,
            ctx: scratch.ctx,
            fixed_keys,
            reader,
        };
        return ingest_fixed_plus_str_count_only(
            main,
            LazyEmptyLane {
                state: es_state,
                pool: es_pool,
                scatter_spec: es_spec,
            },
            aggs,
            scratch.local_dicts.as_slice(),
            scratch.arena,
            source,
        );
    }

    let fast_empty = cached.fast_empty_str_code();
    let reader = CachedStrDictReader {
        cached,
        hasher: scratch.hasher,
        null_hash: hash_opt_bytes(scratch.hasher, None),
        fast_empty,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        LazyEmptyLane {
            state: es_state,
            pool: es_pool,
            scatter_spec: es_spec,
        },
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )
}

/// Direct single-pass `FixedPlusStr` `COUNT(*)` ingestion over pre-resolved
/// `(fixed_keys, str_keys)` generic over narrow 64-bit / wide 128-bit lanes,
/// routed through the shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Panics
///
/// Panics if internal partition-index or L2 slot-index invariants are violated.
pub(super) fn ingest_fixed_plus_str_resolved_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: LazyEmptyLane<'_, W>,
    aggs: &[AggKind],
    scratch: &WorkerScratch<'_>,
    fixed_keys: &[W],
    str_keys: &[(GermanStr, u64)],
) {
    let source = ResolvedCountSource {
        fixed_keys,
        str_keys,
    };
    ingest_fixed_plus_str_count_only(main, es, aggs, scratch.local_dicts, scratch.arena, source)
        .expect("ResolvedCountSource::feed is infallible");
}
