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

/// Maximum total bytes retained in a query-scoped slab depot (`64 MiB`).
const SLAB_DEPOT_MAX_BYTES: usize = 64 << 20;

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

    /// Checks out a `Vec<u64>` of length `words` together with a
    /// [`TrackedReservation`] charged to its exact `capacity() * 8` bytes,
    /// avoiding redundant tail zero-fill when a recycled slab already has
    /// `len >= words`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails.
    pub(crate) fn checkout_scratch(
        &self,
        words: usize,
        res_label: &str,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> DataFusionResult<(Vec<u64>, TrackedReservation)> {
        let max_words = words.saturating_mul(2).max(INITIAL_CHUNK_WORDS);
        if let Some((mut buf, mut res)) = self.checkout(words, max_words) {
            if buf.len() < words {
                buf.resize(words, 0);
            } else {
                buf.truncate(words);
            }
            let cap_bytes = buf.capacity().saturating_mul(size_of::<u64>());
            res.sync_exact(cap_bytes)?;
            return Ok((buf, res));
        }
        let mut res = TrackedReservation::new(res_label, pool);
        let bytes = words.saturating_mul(size_of::<u64>());
        res.sync_exact(bytes)?;
        let buf = vec![0_u64; words];
        let actual_bytes = buf.capacity().saturating_mul(size_of::<u64>());
        if actual_bytes > res.reserved() {
            res.sync_exact(actual_bytes)?;
        }
        Ok((buf, res))
    }

    /// Returns `buf` along with its [`TrackedReservation`] to this depot for
    /// reuse; drops both immediately if the depot cap is reached.
    pub(crate) fn checkin(&self, buf: Vec<u64>, mut res: TrackedReservation) {
        let cap = buf.capacity();
        if cap < INITIAL_CHUNK_WORDS || cap > MAX_CHUNK_WORDS.saturating_mul(4) {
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

/// Per-partition span directory and record count.
#[derive(Default)]
struct PartSlabs {
    spans: Vec<SlabSpan>,
    records: usize,
}

/// Bounded production block store backed by shared, pre-admitted bump chunks.
///
/// Every directory, per-partition span list, and backing chunk allocation is
/// admitted through [`TrackedReservation`] before allocation and released
/// automatically on drop.
pub(crate) struct BlockStore {
    rec_words: usize,
    num_parts: usize,
    parts: Vec<PartSlabs>,
    chunks: Vec<BlockChunk>,
    reservation: TrackedReservation,
    total_records: usize,
    depot: Option<Arc<SlabDepot>>,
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
        Self::with_depot(num_parts, rec_words, reservation, None)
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

    /// Allocates and admits a new backing chunk sized to fit at least
    /// `min_words`, scaling up toward `MAX_CHUNK_WORDS` with halving backoff
    /// under tight memory pools.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails even at `min_words`.
    fn push_new_chunk(&mut self, min_words: usize) -> DataFusionResult<()> {
        let shift = self.chunks.len().min(4);
        let scaled = (INITIAL_CHUNK_WORDS << shift).min(MAX_CHUNK_WORDS);
        let desired_words = ((scaled / self.rec_words).max(1) * self.rec_words).max(min_words);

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
            return Ok(());
        }

        let mut chunk_res = self.reservation.new_empty();
        let mut candidate_words = desired_words;
        loop {
            let chunk_bytes = candidate_words.checked_mul(8).ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store chunk byte overflow".to_owned())
            })?;
            match chunk_res.try_grow(chunk_bytes) {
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
        let mut fresh = Vec::new();
        fresh.try_reserve_exact(candidate_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("block store chunk alloc failed: {e}"))
        })?;
        let extra_cap = fresh
            .capacity()
            .saturating_sub(candidate_words)
            .saturating_mul(8);
        if extra_cap > 0 {
            chunk_res.try_grow(extra_cap)?;
        }
        self.chunks.push(BlockChunk {
            buf: fresh,
            res: chunk_res,
        });
        Ok(())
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
        Ok(())
    }
}

impl BlockSink for BlockStore {
    /// Appends `count` contiguous `rec_words`-word records to `part`'s backing
    /// chunk spans after admitting directory, span-list, and chunk capacity
    /// against [`Self::reservation`].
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
        let slack_recs = self.chunks.last().map_or(0, |last| {
            (last.buf.capacity() - last.buf.len()) / self.rec_words
        });
        let fit_recs = slack_recs.min(count);
        let fit_words = fit_recs * self.rec_words;
        let rem_records = &records[fit_words..];

        if fit_words > 0 {
            let last_idx = self.chunks.len() - 1;
            self.append_to_chunk(part_idx, last_idx, &records[..fit_words])?;
        }
        if !rem_records.is_empty() {
            self.push_new_chunk(rem_records.len())?;
            let new_idx = self.chunks.len() - 1;
            self.append_to_chunk(part_idx, new_idx, rem_records)?;
        }
        self.parts[part_idx].records += count;
        self.total_records += count;
        Ok(())
    }
}

impl Drop for BlockStore {
    fn drop(&mut self) {
        if let Some(depot) = self.depot.as_ref() {
            for chunk in self.chunks.drain(..) {
                depot.checkin(chunk.buf, chunk.res);
            }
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
}
