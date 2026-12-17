//! Bounded, admission-governed partition block store implementing [`BlockSink`]
//! and [`PartitionInput`] for T1-to-owner and Round-2 replay.

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use crate::oracle::memory::TrackedReservation;

use super::owner::PartitionInput;
use super::t1::BlockSink;

/// Minimum chunk target (`64 KiB` in `u64` words) for initial bump storage.
const INITIAL_CHUNK_WORDS: usize = 8_192;

/// Maximum chunk target (`1 MiB` in `u64` words) for scaled bump storage.
const MAX_CHUNK_WORDS: usize = 131_072;

/// Maximum slab cap retained in a query-scoped [`SlabDepot`] (`32 MiB`).
const SLAB_DEPOT_MAX_SLAB_WORDS: usize = 4_194_304;

/// Maximum total bytes retained in a query-scoped slab depot (`64 MiB`).
const SLAB_DEPOT_MAX_BYTES: usize = 64 << 20;

/// Minimum capacity (`4 KiB` in `u64` words) pooled in the process-wide region depot.
const DEPOT_MIN_WORDS: usize = crate::oracle::memory::REGION_MIN / size_of::<u64>();

/// Initial per-partition direct-append chunk size (`4 KiB` in `u64` words).
const DIRECT_PART_INITIAL_WORDS: usize = DEPOT_MIN_WORDS;

/// Maximum partition count eligible for per-partition direct-append chunks.
const DIRECT_MAX_PARTS: usize = 256;

/// Entry held in [`SlabDepot`] pairing a recycled `Vec<u64>` with the live
/// [`TrackedReservation`] covering its exact `capacity() * size_of::<u64>()` bytes.
struct SlabEntry {
    buf: Vec<u64>,
    res: TrackedReservation,
}

/// Query-scoped bounded depot recycling `Vec<u64>` backing slabs across
/// [`BlockStore`] and worker scratch lifetimes while keeping every retained
/// slab's exact capacity charged to its [`TrackedReservation`].
pub(crate) struct SlabDepot {
    inner: Mutex<SlabDepotInner>,
}

struct SlabDepotInner {
    slabs: Vec<SlabEntry>,
    total_bytes: usize,
    dir_res: Option<TrackedReservation>,
}

impl SlabDepot {
    /// Creates an empty query-scoped [`SlabDepot`].
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SlabDepotInner {
                slabs: Vec::new(),
                total_bytes: 0,
                dir_res: None,
            }),
        })
    }

    fn checkout(
        &self,
        min_words: usize,
        max_words: usize,
    ) -> Option<(Vec<u64>, TrackedReservation)> {
        let mut inner = self.inner.lock().ok()?;
        let mut best_idx: Option<usize> = None;
        let mut best_cap = usize::MAX;
        for (idx, entry) in inner.slabs.iter().enumerate() {
            let cap = entry.buf.capacity();
            if cap >= min_words && cap <= max_words && cap < best_cap {
                best_idx = Some(idx);
                best_cap = cap;
                if cap == min_words {
                    break;
                }
            }
        }
        let idx = best_idx?;
        let entry = inner.slabs.swap_remove(idx);
        let bytes = entry.buf.capacity().saturating_mul(size_of::<u64>());
        inner.total_bytes = inner.total_bytes.saturating_sub(bytes);
        Some((entry.buf, entry.res))
    }

    /// Checks out a cleared recycled `Vec<u64>` and its [`TrackedReservation`]
    /// if one fits `[min_words, max_words]`.
    pub(crate) fn checkout_empty(
        &self,
        min_words: usize,
        max_words: usize,
    ) -> Option<(Vec<u64>, TrackedReservation)> {
        let (mut buf, mut res) = self.checkout(min_words, max_words)?;
        buf.clear();
        let cap_bytes = buf.capacity().saturating_mul(size_of::<u64>());
        if res.reserved() != cap_bytes && res.sync_exact(cap_bytes).is_err() {
            return None;
        }
        Some((buf, res))
    }

    /// Checks out dirty worker scratch: a `Vec<u64>` with `len() >= words`
    /// whose contents are unspecified, plus a [`TrackedReservation`] charged
    /// to its exact `capacity() * 8` bytes. Callers slice `[..words]`.
    ///
    /// Warm reuse keeps the buffer's initialized length, so a recycled slab
    /// or parked initialized region is never re-zeroed; only the shortfall
    /// below `words` is zero-filled (safe Rust never reads past `len()`).
    /// Misses are admitted before allocation through
    /// [`RegionDepot::try_take_initialized_u64_vec`](crate::oracle::memory::RegionDepot::try_take_initialized_u64_vec).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails; nothing stays charged on refusal.
    pub(crate) fn checkout_scratch(
        &self,
        words: usize,
        res_label: &str,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<(Vec<u64>, TrackedReservation)> {
        let max_words = words.saturating_mul(2).max(INITIAL_CHUNK_WORDS);
        let (mut buf, mut res) = if let Some(hit) = self.checkout(words, max_words) {
            hit
        } else {
            let mut res = TrackedReservation::new(res_label, pool);
            let buf = crate::oracle::memory::oracle_region_depot()
                .try_take_initialized_u64_vec(words, &mut res)?;
            (buf, res)
        };
        if buf.len() < words {
            buf.resize(words, 0);
        }
        let cap_bytes = buf.capacity().saturating_mul(size_of::<u64>());
        if res.reserved() != cap_bytes {
            res.sync_exact(cap_bytes)?;
        }
        Ok((buf, res))
    }

    /// Returns `buf` along with its [`TrackedReservation`] to this depot for
    /// reuse, keeping its initialized length; drops both immediately if the
    /// depot cap is reached.
    pub(crate) fn checkin(&self, buf: Vec<u64>, mut res: TrackedReservation) {
        let cap = buf.capacity();
        if !(INITIAL_CHUNK_WORDS..=SLAB_DEPOT_MAX_SLAB_WORDS).contains(&cap) {
            return;
        }
        let cap_bytes = cap.saturating_mul(size_of::<u64>());
        if res.reserved() != cap_bytes && res.sync_exact(cap_bytes).is_err() {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.total_bytes.saturating_add(cap_bytes) > SLAB_DEPOT_MAX_BYTES {
            return;
        }
        if inner.slabs.len() == inner.slabs.capacity() {
            let add = inner.slabs.len().max(4);
            let target_dir_bytes = inner
                .slabs
                .len()
                .saturating_add(add)
                .saturating_mul(size_of::<SlabEntry>());
            let dir_ok = {
                let dir_res = inner.dir_res.get_or_insert_with(|| res.new_empty());
                dir_res.sync_exact(target_dir_bytes).is_ok()
            };
            if !dir_ok || inner.slabs.try_reserve_exact(add).is_err() {
                let actual_dir_bytes = inner
                    .slabs
                    .capacity()
                    .saturating_mul(size_of::<SlabEntry>());
                if let Some(dir_res) = inner.dir_res.as_mut() {
                    let _ = dir_res.sync_exact(actual_dir_bytes);
                }
                return;
            }
            let actual_dir_bytes = inner
                .slabs
                .capacity()
                .saturating_mul(size_of::<SlabEntry>());
            let inner_ref = &mut *inner;
            if let Some(dir_res) = inner_ref.dir_res.as_mut()
                && dir_res.sync_exact(actual_dir_bytes).is_err()
            {
                let prev_len = inner_ref.slabs.len();
                inner_ref.slabs.shrink_to(prev_len);
                let shrunk_bytes = inner_ref
                    .slabs
                    .capacity()
                    .saturating_mul(size_of::<SlabEntry>());
                let _ = dir_res.sync_exact(shrunk_bytes);
                return;
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_add(cap_bytes);
        inner.slabs.push(SlabEntry { buf, res });
    }
}

/// Releases the depot's reservations and parks its slabs in the process
/// region depot with their initialized length intact, so the next query's
/// scratch checkout reuses faulted pages without zero-filling them.
impl Drop for SlabDepot {
    fn drop(&mut self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.dir_res.take();
        if !inner.slabs.is_empty() {
            let parked: Vec<Vec<u64>> = inner
                .slabs
                .drain(..)
                .map(|entry| {
                    drop(entry.res);
                    entry.buf
                })
                .collect();
            drop(inner);
            crate::oracle::memory::oracle_region_depot().put_initialized_u64s(parked);
        }
    }
}

/// Owned backing slab paired with its live [`TrackedReservation`].
struct BlockChunk {
    buf: Vec<u64>,
    res: TrackedReservation,
}

/// Contiguous slice reference inside a shared [`BlockStore`] backing chunk.
#[derive(Clone, Copy, Debug)]
struct SlabSpan {
    chunk_idx: u32,
    start_word: u32,
    len_words: u32,
}

/// Per-partition span directory, record count, and exclusive active chunk index.
#[derive(Default)]
struct PartSlabs {
    spans: Vec<SlabSpan>,
    records: usize,
    active_chunk: Option<u32>,
}

/// Bounded production block store backed by shared or per-partition admitted
/// chunks.
///
/// Every directory, per-partition span list, and backing chunk allocation is
/// admitted through [`TrackedReservation`] before allocation and released
/// automatically on drop.
pub(crate) struct BlockStore {
    rec_words: usize,
    num_parts: usize,
    parts: Vec<PartSlabs>,
    chunks: Vec<BlockChunk>,
    shared_chunk: Option<u32>,
    direct_disabled: bool,
    use_region_depot: bool,
    reservation: TrackedReservation,
    total_records: usize,
    depot: Option<Arc<SlabDepot>>,
}

/// Appends `src` into `buf` using register-sized copies for `1..=8`-word records.
#[inline]
fn extend_t1_words(buf: &mut Vec<u64>, src: &[u64]) {
    match src {
        [s0] => buf.push(*s0),
        [s0, s1] => buf.extend_from_slice(&[*s0, *s1]),
        [s0, s1, s2] => buf.extend_from_slice(&[*s0, *s1, *s2]),
        [s0, s1, s2, s3] => buf.extend_from_slice(&[*s0, *s1, *s2, *s3]),
        [s0, s1, s2, s3, s4] => buf.extend_from_slice(&[*s0, *s1, *s2, *s3, *s4]),
        [s0, s1, s2, s3, s4, s5] => buf.extend_from_slice(&[*s0, *s1, *s2, *s3, *s4, *s5]),
        [s0, s1, s2, s3, s4, s5, s6] => {
            buf.extend_from_slice(&[*s0, *s1, *s2, *s3, *s4, *s5, *s6]);
        }
        [s0, s1, s2, s3, s4, s5, s6, s7] => {
            buf.extend_from_slice(&[*s0, *s1, *s2, *s3, *s4, *s5, *s6, *s7]);
        }
        other => buf.extend_from_slice(other),
    }
}

impl BlockStore {
    /// Creates an empty [`BlockStore`] for `num_parts` partitions of
    /// `rec_words`-word records without allocating until the first flush.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `num_parts == 0` or `rec_words == 0`.
    pub(crate) fn new(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
    ) -> DataFusionResult<Self> {
        Self::with_options(num_parts, rec_words, reservation, None, false)
    }

    /// Creates an empty [`BlockStore`] whose chunks are checked out from and
    /// returned to the process-wide [`oracle_region_depot`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `num_parts == 0` or `rec_words == 0`.
    pub(crate) fn with_region_depot(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
    ) -> DataFusionResult<Self> {
        Self::with_options(num_parts, rec_words, reservation, None, true)
    }

    /// Creates an empty [`BlockStore`] optionally backed by a query-scoped
    /// [`SlabDepot`] for slab reuse.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `num_parts == 0` or `rec_words == 0`.
    pub(crate) fn with_depot(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
        depot: Option<Arc<SlabDepot>>,
    ) -> DataFusionResult<Self> {
        Self::with_options(num_parts, rec_words, reservation, depot, false)
    }

    fn with_options(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
        depot: Option<Arc<SlabDepot>>,
        use_region_depot: bool,
    ) -> DataFusionResult<Self> {
        if num_parts == 0 || rec_words == 0 {
            return Err(DataFusionError::Plan(format!(
                "invalid BlockStore dimensions: parts={num_parts}, rec_words={rec_words}"
            )));
        }
        Ok(Self {
            rec_words,
            num_parts,
            parts: Vec::new(),
            chunks: Vec::new(),
            shared_chunk: None,
            direct_disabled: !use_region_depot && depot.is_none(),
            use_region_depot,
            reservation,
            total_records: 0,
            depot,
        })
    }

    /// Returns total records stored across all partitions.
    #[inline]
    #[must_use]
    pub(crate) const fn total_records(&self) -> usize {
        self.total_records
    }

    /// Returns currently reserved bytes governing this store.
    #[inline]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation.reserved() + self.chunks.iter().map(|c| c.res.reserved()).sum::<usize>()
    }

    /// Returns `true` when direct per-partition append is active and at least
    /// one partition owns a direct append head chunk.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn direct_append_active(&self) -> bool {
        !self.direct_disabled && self.parts.iter().any(|p| p.active_chunk.is_some())
    }

    /// Lazily admits and allocates the per-partition directory on first flush.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on byte overflow, pool
    /// refusal, or allocator failure.
    fn ensure_directory(&mut self) -> DataFusionResult<()> {
        if !self.parts.is_empty() {
            return Ok(());
        }
        let dir_bytes = self
            .num_parts
            .checked_mul(size_of::<PartSlabs>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store directory overflow".to_owned())
            })?;
        self.reservation.try_grow(dir_bytes)?;
        self.parts.try_reserve_exact(self.num_parts).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("block store directory alloc failed: {e}"))
        })?;
        let extra_dir = self
            .parts
            .capacity()
            .saturating_sub(self.num_parts)
            .saturating_mul(size_of::<PartSlabs>());
        if extra_dir > 0 {
            self.reservation.try_grow(extra_dir)?;
        }
        self.parts.resize_with(self.num_parts, PartSlabs::default);
        Ok(())
    }

    /// Reserves space in `self.parts[part_idx].spans` when at capacity,
    /// admitting the list growth through `self.reservation` first.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on overflow, pool refusal,
    /// or allocator failure.
    fn ensure_part_span_slot(&mut self, part_idx: usize) -> DataFusionResult<()> {
        let spans = &mut self.parts[part_idx].spans;
        if spans.len() < spans.capacity() {
            return Ok(());
        }
        let add_slots = spans.len().max(4);
        let growth_bytes = add_slots
            .checked_mul(size_of::<SlabSpan>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store span list overflow".to_owned())
            })?;
        self.reservation.try_grow(growth_bytes)?;
        let before_cap = spans.capacity();
        spans.try_reserve_exact(add_slots).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("block store span list alloc failed: {e}"))
        })?;
        let extra = spans
            .capacity()
            .saturating_sub(before_cap.saturating_add(add_slots))
            .saturating_mul(size_of::<SlabSpan>());
        if extra > 0 {
            self.reservation.try_grow(extra)?;
        }
        Ok(())
    }

    /// Allocates and admits a new backing chunk sized between `min_words` and
    /// `desired_words` (backing off by halves under tight memory pools),
    /// reusing `self.depot` or [`oracle_region_depot`] when eligible.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails even at `min_words`.
    fn alloc_chunk(&mut self, min_words: usize, desired_words: usize) -> DataFusionResult<usize> {
        let desired_words = desired_words.max(min_words);
        let chunk_list_add = if self.chunks.len() == self.chunks.capacity() {
            self.chunks.len().max(4)
        } else {
            0
        };
        let chunk_list_bytes = chunk_list_add
            .checked_mul(size_of::<BlockChunk>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store chunk list overflow".to_owned())
            })?;
        if chunk_list_bytes > 0 {
            self.reservation.try_grow(chunk_list_bytes)?;
            let before_cap = self.chunks.capacity();
            self.chunks.try_reserve_exact(chunk_list_add).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "block store chunk list alloc failed: {e}"
                ))
            })?;
            let extra_list = self
                .chunks
                .capacity()
                .saturating_sub(before_cap.saturating_add(chunk_list_add))
                .saturating_mul(size_of::<BlockChunk>());
            if extra_list > 0 {
                self.reservation.try_grow(extra_list)?;
            }
        }

        if let Some((buf, res)) = self
            .depot
            .as_ref()
            .and_then(|d| d.checkout_empty(desired_words, desired_words.saturating_mul(2)))
        {
            self.chunks.push(BlockChunk { buf, res });
            return Ok(self.chunks.len() - 1);
        }

        let mut chunk_res = self.reservation.new_empty();
        let mut candidate_words = desired_words;
        loop {
            let raw_bytes = candidate_words.checked_mul(8).ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store chunk byte overflow".to_owned())
            })?;
            let admit_bytes =
                if self.use_region_depot && raw_bytes >= crate::oracle::memory::REGION_MIN {
                    crate::oracle::memory::RegionDepot::region_bytes(raw_bytes)
                } else {
                    raw_bytes
                };
            match chunk_res.try_grow(admit_bytes) {
                Ok(()) => break,
                Err(err) => {
                    if candidate_words <= min_words {
                        return Err(err);
                    }
                    let halved = ((candidate_words / 2) / self.rec_words) * self.rec_words;
                    candidate_words = halved.max(min_words);
                }
            }
        }
        let fresh = if self.use_region_depot && candidate_words >= DEPOT_MIN_WORDS {
            let buf = crate::oracle::memory::oracle_region_depot()
                .try_take_vec_admitting::<u64>(candidate_words, &mut chunk_res)?;
            let actual_bytes = buf.capacity().saturating_mul(8);
            if actual_bytes > chunk_res.reserved() {
                chunk_res.sync_exact(actual_bytes)?;
            }
            buf
        } else {
            let mut v = Vec::new();
            v.try_reserve_exact(candidate_words).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!("block store chunk alloc failed: {e}"))
            })?;
            let extra_cap = v
                .capacity()
                .saturating_sub(candidate_words)
                .saturating_mul(8);
            if extra_cap > 0 {
                chunk_res.try_grow(extra_cap)?;
            }
            v
        };
        self.chunks.push(BlockChunk {
            buf: fresh,
            res: chunk_res,
        });
        Ok(self.chunks.len() - 1)
    }

    /// Allocates and admits a new shared chunk for `flush_block`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails even at `min_words`.
    fn push_new_shared_chunk(&mut self, min_words: usize) -> DataFusionResult<usize> {
        let shift = self.chunks.len().min(4);
        let scaled = (INITIAL_CHUNK_WORDS << shift).min(MAX_CHUNK_WORDS);
        let desired_words = ((scaled / self.rec_words).max(1) * self.rec_words).max(min_words);
        let idx = self.alloc_chunk(min_words, desired_words)?;
        self.shared_chunk = Some(u32::try_from(idx).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store chunk index overflow".to_owned())
        })?);
        Ok(idx)
    }

    /// Allocates an exclusive active chunk for `part_idx` sized progressively
    /// from `4 KiB` up to `1 MiB`, disabling direct append gracefully if tight
    /// pool admission refuses `4 KiB`.
    fn open_part_direct_chunk(&mut self, part_idx: usize) -> DataFusionResult<Option<u32>> {
        let part_spans = self.parts[part_idx].spans.len();
        let target_words = match part_spans {
            0 => DIRECT_PART_INITIAL_WORDS,
            1 => 2_048,
            2 => INITIAL_CHUNK_WORDS,
            3 => 32_768,
            _ => MAX_CHUNK_WORDS,
        };
        let min_words = DIRECT_PART_INITIAL_WORDS.max(self.rec_words);
        let desired_words =
            ((target_words / self.rec_words).max(1) * self.rec_words).max(min_words);
        if !self.chunks.is_empty() || self.num_parts > 4 {
            let min_headroom = min_words.saturating_mul(8).saturating_add(64 << 10);
            let mut headroom_probe = self.reservation.new_empty();
            if headroom_probe.try_grow(min_headroom).is_err() {
                self.direct_disabled = true;
                return Ok(None);
            }
        }
        self.ensure_part_span_slot(part_idx)?;
        let cidx = match self.alloc_chunk(min_words, desired_words) {
            Ok(idx) => idx,
            Err(DataFusionError::ResourcesExhausted(_)) => {
                self.direct_disabled = true;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let chunk_u32 = u32::try_from(cidx).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store chunk index overflow".to_owned())
        })?;
        self.parts[part_idx].spans.push(SlabSpan {
            chunk_idx: chunk_u32,
            start_word: 0,
            len_words: 0,
        });
        self.parts[part_idx].active_chunk = Some(chunk_u32);
        Ok(Some(chunk_u32))
    }

    /// Appends one `record` into `part_idx`'s active chunk, allocating a new
    /// per-partition chunk if needed; returns `Ok(false)` on tight-pool fallback.
    fn append_part_direct_record(
        &mut self,
        part_idx: usize,
        record: &[u64],
    ) -> DataFusionResult<bool> {
        let rw = self.rec_words;
        let len_u32 = u32::try_from(rw).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store span length overflow".to_owned())
        })?;
        if let Some(cidx) = self.parts[part_idx].active_chunk {
            let chunk = &mut self.chunks[cidx as usize];
            if chunk.buf.len() + rw <= chunk.buf.capacity() {
                extend_t1_words(&mut chunk.buf, record);
                if let Some(last) = self.parts[part_idx].spans.last_mut() {
                    last.len_words = last.len_words.checked_add(len_u32).ok_or_else(|| {
                        DataFusionError::ResourcesExhausted(
                            "block store direct span overflow".to_owned(),
                        )
                    })?;
                }
                self.parts[part_idx].records += 1;
                self.total_records += 1;
                return Ok(true);
            }
        }
        let Some(cidx) = self.open_part_direct_chunk(part_idx)? else {
            return Ok(false);
        };
        extend_t1_words(&mut self.chunks[cidx as usize].buf, record);
        if let Some(last) = self.parts[part_idx].spans.last_mut() {
            last.len_words = len_u32;
        }
        self.parts[part_idx].records += 1;
        self.total_records += 1;
        Ok(true)
    }

    /// Appends `slice` to `self.chunks[chunk_idx]` and either coalesces into the
    /// last span of `part_idx` if contiguous or pushes a new [`SlabSpan`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if indices exceed `u32`
    /// or admitting span-list growth fails.
    fn append_to_chunk(
        &mut self,
        part_idx: usize,
        chunk_idx: usize,
        slice: &[u64],
    ) -> DataFusionResult<()> {
        if slice.is_empty() {
            return Ok(());
        }
        let start_word = self.chunks[chunk_idx].buf.len();
        let can_coalesce = self.parts[part_idx].spans.last().is_some_and(|last| {
            last.chunk_idx as usize == chunk_idx
                && (last.start_word as usize + last.len_words as usize) == start_word
        });
        let chunk_u32 = u32::try_from(chunk_idx).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store chunk index overflow".to_owned())
        })?;
        let start_u32 = u32::try_from(start_word).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store chunk offset overflow".to_owned())
        })?;
        let len_u32 = u32::try_from(slice.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store span length overflow".to_owned())
        })?;
        if !can_coalesce {
            self.ensure_part_span_slot(part_idx)?;
        }
        self.chunks[chunk_idx].buf.extend_from_slice(slice);
        if can_coalesce && let Some(last) = self.parts[part_idx].spans.last_mut() {
            last.len_words = last.len_words.checked_add(len_u32).ok_or_else(|| {
                DataFusionError::ResourcesExhausted(
                    "block store coalesced span overflow".to_owned(),
                )
            })?;
        } else {
            self.parts[part_idx].spans.push(SlabSpan {
                chunk_idx: chunk_u32,
                start_word: start_u32,
                len_words: len_u32,
            });
        }
        // Invalidate any exclusive direct-append chunk for this partition since
        // `spans.last()` now points into a shared chunk.
        self.parts[part_idx].active_chunk = None;
        Ok(())
    }

    /// Appends `records` to `part_idx`: the first `fit_words` into the
    /// `shared` chunk's slack, the remainder into a newly admitted shared
    /// chunk. Not atomic on its own; [`BlockSink::flush_block`] rolls back.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if chunk or span-list
    /// admission refuses, or an index exceeds `u32`.
    fn append_shared_split(
        &mut self,
        part_idx: usize,
        shared: Option<u32>,
        fit_words: usize,
        records: &[u64],
    ) -> DataFusionResult<()> {
        if fit_words > 0
            && let Some(shared_idx) = shared
        {
            self.append_to_chunk(part_idx, shared_idx as usize, &records[..fit_words])?;
        }
        if fit_words < records.len() {
            let new_idx = self.push_new_shared_chunk(records.len() - fit_words)?;
            self.append_to_chunk(part_idx, new_idx, &records[fit_words..])?;
        }
        Ok(())
    }
}

impl BlockSink for BlockStore {
    /// Appends `count` contiguous `rec_words`-word records to `part`'s backing
    /// chunk spans after admitting directory, span-list, and chunk capacity
    /// against [`Self::reservation`].
    ///
    /// All-or-nothing: on error no record of the block is visible, so the
    /// [`T1`](super::t1::T1) caller that keeps the block can retry it without
    /// duplication.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `part` is out of bounds or
    /// `records.len() != count * rec_words`, and
    /// [`DataFusionError::ResourcesExhausted`] if reservation admission or
    /// fallible vector allocation fails.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        if count == 0 {
            return Ok(());
        }
        let part_idx = usize::try_from(part)
            .map_err(|_| DataFusionError::Plan(format!("partition {part} exceeds usize range")))?;
        if part_idx >= self.num_parts {
            return Err(DataFusionError::Plan(format!(
                "partition {part_idx} out of range for {} partitions",
                self.num_parts
            )));
        }
        let expected_words = count
            .checked_mul(self.rec_words)
            .ok_or_else(|| DataFusionError::Plan("flushed block word count overflow".to_owned()))?;
        if records.len() != expected_words {
            return Err(DataFusionError::Plan(format!(
                "flushed block length {} does not match {count} * {}",
                records.len(),
                self.rec_words
            )));
        }

        self.ensure_directory()?;
        let slack_recs = self
            .shared_chunk
            .and_then(|idx| self.chunks.get(idx as usize))
            .map_or(0, |last| {
                (last.buf.capacity() - last.buf.len()) / self.rec_words
            });
        let fit_words = slack_recs.min(count) * self.rec_words;
        let shared = self.shared_chunk;
        let part_state = &self.parts[part_idx];
        let (spans_len, last_len, active) = (
            part_state.spans.len(),
            part_state.spans.last().map(|span| span.len_words),
            part_state.active_chunk,
        );
        let shared_len = shared.map(|idx| self.chunks[idx as usize].buf.len());
        if let Err(err) = self.append_shared_split(part_idx, shared, fit_words, records) {
            // All-or-nothing: the caller keeps the whole block and retries it,
            // so a refused remainder must not leave the fitting prefix visible.
            let part_state = &mut self.parts[part_idx];
            part_state.spans.truncate(spans_len);
            if let (Some(last), Some(len)) = (part_state.spans.last_mut(), last_len) {
                last.len_words = len;
            }
            part_state.active_chunk = active;
            if let (Some(idx), Some(len)) = (shared, shared_len) {
                self.chunks[idx as usize].buf.truncate(len);
            }
            if let Some(idx) = self.shared_chunk.filter(|&idx| Some(idx) != shared) {
                self.chunks[idx as usize].buf.clear();
            }
            return Err(err);
        }
        self.parts[part_idx].records += count;
        self.total_records += count;
        Ok(())
    }

    /// Appends one `record` directly into `part`'s admitted active chunk
    /// without intermediate [`T1`] pool buffering when supported.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `part` is out of bounds or
    /// `record.len() != self.rec_words`, and propagates reservation overflow.
    fn try_append_direct(&mut self, part: u32, record: &[u64]) -> DataFusionResult<bool> {
        if self.direct_disabled || self.num_parts > DIRECT_MAX_PARTS {
            return Ok(false);
        }
        let part_idx = usize::try_from(part)
            .map_err(|_| DataFusionError::Plan(format!("partition {part} exceeds usize range")))?;
        if part_idx >= self.num_parts {
            return Err(DataFusionError::Plan(format!(
                "partition {part_idx} out of range for {} partitions",
                self.num_parts
            )));
        }
        if record.len() != self.rec_words {
            return Err(DataFusionError::Plan(format!(
                "direct record length {} does not match {}",
                record.len(),
                self.rec_words
            )));
        }
        self.ensure_directory()?;
        self.append_part_direct_record(part_idx, record)
    }
}

impl Drop for BlockStore {
    fn drop(&mut self) {
        if let Some(depot) = self.depot.as_ref() {
            for chunk in self.chunks.drain(..) {
                depot.checkin(chunk.buf, chunk.res);
            }
        } else if self.use_region_depot && !self.chunks.is_empty() {
            crate::oracle::memory::oracle_region_depot().put_vecs(self.chunks.drain(..).map(
                |chunk| {
                    drop(chunk.res);
                    chunk.buf
                },
            ));
        }
    }
}

impl PartitionInput for BlockStore {
    fn estimated_records(&self, partition: u32) -> usize {
        usize::try_from(partition)
            .ok()
            .and_then(|p| self.parts.get(p))
            .map_or(0, |part| part.records)
    }

    /// Visits every contiguous backing slice of `partition` in append order
    /// until `visitor` returns `ControlFlow::Break(())` or all spans are visited.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `visitor`.
    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        let Ok(p_idx) = usize::try_from(partition) else {
            return Ok(());
        };
        let Some(part) = self.parts.get(p_idx) else {
            return Ok(());
        };
        for span in &part.spans {
            let chunk = &self.chunks[span.chunk_idx as usize].buf;
            let start = span.start_word as usize;
            let end = start + span.len_words as usize;
            if matches!(visitor(&chunk[start..end])?, ControlFlow::Break(())) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;

    #[test]
    fn flush_block_packs_partial_chunk_and_coalesces_adjacent_spans() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let res = TrackedReservation::new("bs_pack", &pool);
        let mut store = BlockStore::new(2, 3, res).expect("store");
        let first: Vec<u64> = (0..18_u64).collect();
        store.flush_block(0, &first, 6).expect("first flush");
        let after_first = store.reserved_bytes();
        assert_eq!(store.parts[0].spans.len(), 1);
        let second: Vec<u64> = (18..30_u64).collect();
        store.flush_block(0, &second, 4).expect("slack fit flush");
        assert_eq!(store.parts[0].spans.len(), 1);
        assert_eq!(store.reserved_bytes(), after_first);
        let third: Vec<u64> = (30..630_u64).collect();
        store.flush_block(0, &third, 200).expect("third flush");
        assert_eq!(store.total_records(), 210);
        let mut read_back = Vec::new();
        store
            .visit_partition(0, &mut |b| {
                read_back.extend_from_slice(b);
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
        assert_eq!(read_back.len(), 630);
        assert_eq!(read_back, (0..630_u64).collect::<Vec<_>>());
    }

    #[test]
    fn tight_pool_backs_off_chunk_size_and_overflows_cleanly() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 10));
        let res = TrackedReservation::new("bs_tight", &pool);
        let mut store = BlockStore::new(2, 3, res).expect("store");
        let rec: Vec<u64> = (0..30_u64).collect();
        store.flush_block(0, &rec, 10).expect("tight flush 1");
        store.flush_block(1, &rec, 10).expect("tight flush 2");
        assert_eq!(store.total_records(), 20);
        assert!(!store.chunks.is_empty());
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn slab_depot_transfers_reservations_and_releases_to_zero() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 << 10));
        let depot = SlabDepot::new();
        let store1 = BlockStore::with_depot(
            2,
            4,
            TrackedReservation::new("bs1", &pool),
            Some(Arc::clone(&depot)),
        )
        .expect("s1");
        let mut store1 = store1;
        let payload = vec![7_u64; 36_000];
        store1.flush_block(0, &payload, 9_000).expect("flush1");
        let peak_reserved = pool.reserved();
        assert!(peak_reserved <= (512 << 10));
        drop(store1);
        assert!(
            pool.reserved() > 0,
            "pooled slab must remain charged to reservation while in depot"
        );
        let mut store2 = BlockStore::with_depot(
            2,
            4,
            TrackedReservation::new("bs2", &pool),
            Some(Arc::clone(&depot)),
        )
        .expect("s2");
        store2.flush_block(1, &payload, 9_000).expect("flush2");
        assert!(pool.reserved() <= (512 << 10));
        drop(store2);
        drop(depot);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn direct_append_scales_chunks_through_depot_and_settles_zero() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let mut store =
            BlockStore::with_region_depot(4, 4, TrackedReservation::new("bs_dir", &pool))
                .expect("store");
        for i in 0..300_u64 {
            assert!(
                store
                    .try_append_direct(0, &[i, i + 1, i + 2, i + 3])
                    .expect("d0")
            );
        }
        for (part, rec) in [
            (1_u32, [10, 20, 30, 40]),
            (1, [50, 60, 70, 80]),
            (2, [90, 91, 92, 93]),
        ] {
            assert!(store.try_append_direct(part, &rec).expect("direct"));
        }
        assert_eq!(store.estimated_records(0), 300);
        assert_eq!(store.estimated_records(1), 2);
        assert_eq!(store.total_records(), 303);
        let mut p0 = Vec::new();
        store
            .visit_partition(0, &mut |s| {
                p0.extend_from_slice(s);
                Ok(ControlFlow::Continue(()))
            })
            .expect("v0");
        assert_eq!(p0.len(), 1_200);
        assert_eq!(&p0[1_196..1_200], &[299, 300, 301, 302]);
        drop(store);
        assert_eq!(pool.reserved(), 0);
        assert!(crate::oracle::memory::oracle_region_depot().parked_bytes() >= 4_096);
    }

    #[test]
    fn direct_append_disables_gracefully_under_tight_pool() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(5 << 10));
        let mut store =
            BlockStore::with_region_depot(4, 4, TrackedReservation::new("bs_tight_dir", &pool))
                .expect("store");
        assert!(store.try_append_direct(0, &[1, 2, 3, 4]).expect("p0 fits"));
        assert!(
            !store
                .try_append_direct(1, &[5, 6, 7, 8])
                .expect("p1 falls back")
        );
        assert!(store.direct_disabled);
        store
            .flush_block(1, &[5, 6, 7, 8], 1)
            .expect("shared flush fits");
        assert_eq!(store.total_records(), 2);
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn mixed_direct_and_shared_flush_preserves_partition_order() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let mut store =
            BlockStore::with_region_depot(4, 4, TrackedReservation::new("bs_mix", &pool))
                .expect("store");
        assert!(store.try_append_direct(0, &[1, 1, 1, 1]).expect("d0"));
        assert!(store.try_append_direct(1, &[9, 9, 9, 9]).expect("d1"));
        store.flush_block(0, &[2, 2, 2, 2], 1).expect("shared p0");
        assert!(store.try_append_direct(0, &[3, 3, 3, 3]).expect("d0_after"));
        assert!(store.try_append_direct(0, &[4, 4, 4, 4]).expect("b0"));
        let mut got0 = Vec::new();
        store
            .visit_partition(0, &mut |s| {
                got0.extend_from_slice(s);
                Ok(ControlFlow::Continue(()))
            })
            .expect("v0");
        assert_eq!(got0, [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4]);
        let mut got1 = Vec::new();
        store
            .visit_partition(1, &mut |s| {
                got1.extend_from_slice(s);
                Ok(ControlFlow::Continue(()))
            })
            .expect("v1");
        assert_eq!(got1, [9, 9, 9, 9]);
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    /// A flush whose remainder overflows the shared chunk's slack is refused
    /// atomically: the fitting prefix is not left visible, and retrying the
    /// same block after memory frees stores every record exactly once.
    #[test]
    fn refused_split_flush_leaves_no_prefix_and_retry_stores_once() {
        let cap = 1 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
        let res = TrackedReservation::new("bs_split", &pool);
        let mut store = BlockStore::new(1, 2, res).expect("store");
        let first: Vec<u64> = (0..20_u64).collect();
        store.flush_block(0, &first, 10).expect("first flush");
        let mut hog = TrackedReservation::new("hog", &pool);
        hog.sync_exact(cap - pool.reserved()).expect("hog");
        let big: Vec<u64> = (20..10_020_u64).collect();
        let visible = |store: &BlockStore| {
            let mut out = Vec::new();
            store
                .visit_partition(0, &mut |s| {
                    out.extend_from_slice(s);
                    Ok(ControlFlow::Continue(()))
                })
                .expect("visit");
            out
        };
        let refused = store.flush_block(0, &big, 5_000);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(visible(&store), first, "refused prefix stays hidden");
        assert_eq!(store.total_records(), 10);
        drop(hog);
        store.flush_block(0, &big, 5_000).expect("retry");
        assert_eq!(visible(&store), [first, big].concat());
        assert_eq!(store.total_records(), 5_010);
    }

    /// Dirty scratch keeps its initialized length and contents across layouts
    /// and queries (no zero fill), charges exact capacity, and a refused
    /// checkout leaves nothing charged.
    #[test]
    fn scratch_checkout_reuses_dirty_initialized_length_across_layouts() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let exact = |buf: &Vec<u64>, res: &TrackedReservation| {
            assert_eq!(res.reserved(), buf.capacity() * size_of::<u64>());
        };
        let depot = SlabDepot::new();
        let (mut wide, res) = depot.checkout_scratch(16_384, "wide", &pool).expect("wide");
        exact(&wide, &res);
        assert!(wide.len() >= 16_384);
        wide.fill(7);
        let wide_len = wide.len();
        depot.checkin(wide, res);
        let (narrow, res) = depot
            .checkout_scratch(12_000, "narrow", &pool)
            .expect("narrow");
        exact(&narrow, &res);
        assert_eq!(
            narrow.len(),
            wide_len,
            "narrower layout keeps initialized length"
        );
        assert!(
            narrow.iter().all(|&w| w == 7),
            "warm reuse must not zero-fill"
        );
        depot.checkin(narrow, res);
        drop(depot);
        assert_eq!(pool.reserved(), 0);

        let next_query = SlabDepot::new();
        let (warm, res) = next_query
            .checkout_scratch(16_384, "warm", &pool)
            .expect("warm");
        exact(&warm, &res);
        assert!(warm.len() >= wide_len);
        assert!(
            warm.iter().all(|&w| w == 7),
            "parked initialized region is reused dirty"
        );
        let (fresh, fresh_res) = next_query
            .checkout_scratch(20_000, "fresh", &pool)
            .expect("fresh");
        exact(&fresh, &fresh_res);
        assert!(fresh.len() >= 20_000);
        drop((warm, res, fresh, fresh_res, next_query));
        assert_eq!(pool.reserved(), 0);

        let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 10));
        let refused = SlabDepot::new().checkout_scratch(16_384, "refused", &tiny);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(tiny.reserved(), 0);
    }
}
