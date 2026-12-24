//! Bounded, admission-governed partition block store implementing [`BlockSink`]
//! and [`PartitionInput`] for T1-to-owner and Round-2 replay.

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use crate::resources::memory::{RegionDepot, TrackedReservation};

use super::owner::PartitionInput;
use super::spill::{SealedSpillRun, SpillStore};
use super::t1::BlockSink;

/// Minimum chunk target (`64 KiB` in `u64` words) for initial bump storage.
const INITIAL_CHUNK_WORDS: usize = 8_192;

/// Maximum chunk target (`1 MiB` in `u64` words) for scaled bump storage.
const MAX_CHUNK_WORDS: usize = 131_072;

/// Maximum slab cap retained in a query-scoped [`SlabDepot`] (`32 MiB`).
const SLAB_DEPOT_MAX_SLAB_WORDS: usize = 4_194_304;

/// Maximum total bytes retained in a query-scoped slab depot (`64 MiB`).
const SLAB_DEPOT_MAX_BYTES: usize = 64 << 20;

/// Minimum capacity (`4 KiB` in `u64` words) pooled in the governed region depot.
const DEPOT_MIN_WORDS: usize = crate::resources::memory::REGION_MIN / size_of::<u64>();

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
    /// Governed depot serving scratch misses and parking slabs this depot
    /// cannot retain (or still holds when it drops) for the next query.
    region: Arc<RegionDepot>,
}

struct SlabDepotInner {
    slabs: Vec<SlabEntry>,
    total_bytes: usize,
    dir_res: Option<TrackedReservation>,
}

impl SlabDepot {
    /// Creates an empty query-scoped [`SlabDepot`] parking in the
    /// [`RegionDepot::governing`] depot of the query's `pool`.
    #[must_use]
    pub(crate) fn new(pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Arc<Self> {
        Self::parking_in(RegionDepot::governing(pool))
    }

    /// Creates an empty query-scoped [`SlabDepot`] whose scratch misses and
    /// unretained slabs go through `region`.
    #[must_use]
    fn parking_in(region: Arc<RegionDepot>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SlabDepotInner {
                slabs: Vec::new(),
                total_bytes: 0,
                dir_res: None,
            }),
            region,
        })
    }

    /// Removes the retained slab best matching `[min_words, max_words]`: the
    /// smallest capacity `>= want_words`, else the largest below it, so a
    /// charged slab is preferred over fresh backing storage.
    fn checkout(
        &self,
        min_words: usize,
        want_words: usize,
        max_words: usize,
    ) -> Option<(Vec<u64>, TrackedReservation)> {
        let mut inner = self.inner.lock().ok()?;
        let mut best: Option<(usize, usize)> = None;
        for (idx, entry) in inner.slabs.iter().enumerate() {
            let cap = entry.buf.capacity();
            if cap < min_words || cap > max_words {
                continue;
            }
            let better = match best {
                None => true,
                Some((_, best_cap)) if best_cap >= want_words => {
                    cap >= want_words && cap < best_cap
                }
                Some((_, best_cap)) => cap > best_cap,
            };
            if better {
                best = Some((idx, cap));
                if cap == want_words {
                    break;
                }
            }
        }
        let (idx, _) = best?;
        let entry = inner.slabs.swap_remove(idx);
        let bytes = entry.buf.capacity().saturating_mul(size_of::<u64>());
        inner.total_bytes = inner.total_bytes.saturating_sub(bytes);
        Some((entry.buf, entry.res))
    }

    /// Checks out a cleared retained chunk slab of at least `min_words`,
    /// preferring the smallest one `>= desired_words` (up to twice the larger
    /// of `desired_words` and [`MAX_CHUNK_WORDS`]) and otherwise the largest
    /// one below `desired_words`, with its [`TrackedReservation`] synced to
    /// the slab's exact capacity. Its bytes are already charged, so a hit
    /// adds no pool charge and no allocation.
    fn checkout_chunk(
        &self,
        min_words: usize,
        desired_words: usize,
    ) -> Option<(Vec<u64>, TrackedReservation)> {
        let max_words = desired_words.max(MAX_CHUNK_WORDS).saturating_mul(2);
        let (mut buf, mut res) = self.checkout(min_words, desired_words, max_words)?;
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
    /// Both this depot and the process [`RegionDepot`] reuse only slabs no
    /// larger than the class-rounded request
    /// ([`RegionDepot::pooled_vec_capacity_bytes`]), and a miss charges that
    /// class before [`RegionDepot::try_take_initialized_u64_bounded`] takes or
    /// allocates, so a worker admits the same bytes from a cold or an
    /// oversized warm depot. Block chunks keep the wider
    /// [`Self::checkout_chunk`] policy.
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
        let max_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(words);
        let max_words = max_bytes / size_of::<u64>();
        let (mut buf, mut res) = if let Some(hit) = self.checkout(words, words, max_words) {
            hit
        } else {
            let mut res = TrackedReservation::new(res_label, pool);
            res.sync_exact(max_bytes)?;
            let buf = self
                .region
                .try_take_initialized_u64_bounded(words, max_bytes)?;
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
    /// reuse, keeping its initialized length.
    ///
    /// A slab this depot cannot retain (outside the slab size range, over the
    /// depot byte cap, or refused directory growth) parks in the governed
    /// [`RegionDepot`] under its own bound and only then releases `res`, so
    /// its bytes are never uncharged and the next query's scratch checkout
    /// reuses its faulted pages instead of allocating fresh ones.
    pub(crate) fn checkin(&self, buf: Vec<u64>, res: TrackedReservation) {
        if let Err((buf, res)) = self.try_retain(buf, res) {
            self.region.put_initialized_u64_vec(buf);
            drop(res);
        }
    }

    /// Retains `buf` with `res` in this depot, or hands both back when the
    /// depot cannot hold it.
    fn try_retain(
        &self,
        buf: Vec<u64>,
        mut res: TrackedReservation,
    ) -> Result<(), (Vec<u64>, TrackedReservation)> {
        let cap = buf.capacity();
        if !(INITIAL_CHUNK_WORDS..=SLAB_DEPOT_MAX_SLAB_WORDS).contains(&cap) {
            return Err((buf, res));
        }
        let cap_bytes = cap.saturating_mul(size_of::<u64>());
        if res.reserved() != cap_bytes && res.sync_exact(cap_bytes).is_err() {
            return Err((buf, res));
        }
        let Ok(mut inner) = self.inner.lock() else {
            return Err((buf, res));
        };
        if inner.total_bytes.saturating_add(cap_bytes) > SLAB_DEPOT_MAX_BYTES {
            return Err((buf, res));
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
                drop(inner);
                return Err((buf, res));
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
                drop(inner);
                return Err((buf, res));
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_add(cap_bytes);
        inner.slabs.push(SlabEntry { buf, res });
        Ok(())
    }
}

/// Parks the depot's slabs in the governed region depot with their
/// initialized length intact, then releases their reservations, so the next
/// query's scratch checkout reuses faulted pages without zero-filling them.
impl Drop for SlabDepot {
    /// Parks the slabs in the governed region depot, then releases the
    /// per-slab and directory reservations; a poisoned depot lock skips all
    /// of it.
    fn drop(&mut self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let (bufs, reservations): (Vec<_>, Vec<_>) = inner
            .slabs
            .drain(..)
            .map(|entry| (entry.buf, entry.res))
            .unzip();
        let dir_res = inner.dir_res.take();
        drop(inner);
        if !bufs.is_empty() {
            self.region.put_initialized_u64s(bufs);
        }
        drop((reservations, dir_res));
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

/// Optional governed disk-spill context attached to [`BlockStore`].
struct BlockStoreSpillCtx {
    disk_manager: Arc<DiskManager>,
    pool: Arc<dyn MemoryPool>,
    cancel: Option<CancellationToken>,
    active: Option<Mutex<SpillStore>>,
    sealed: Option<Arc<SealedSpillRun>>,
}

/// Bounded production block store whose partitions append spans into shared
/// admitted chunks, so partition metadata changes once per flushed block.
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
    /// Governed depot chunks are taken from and parked into, when region-backed.
    region: Option<Arc<RegionDepot>>,
    reservation: TrackedReservation,
    total_records: usize,
    depot: Option<Arc<SlabDepot>>,
    /// Words the current [`BlockSink::expect_words`] announcement still has
    /// to deliver; while nonzero, a fresh shared chunk is capped to it so a
    /// small final drain never opens a default-sized chunk.
    expected_words: usize,
    /// Optional governed disk-spill context for out-of-core partition blocks.
    spill: Option<BlockStoreSpillCtx>,
    /// Words [`PartitionInput::visit_partition`] has handed to visitors.
    #[cfg(test)]
    replayed_words: std::sync::atomic::AtomicU64,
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
        Self::with_options(num_parts, rec_words, reservation, None, None)
    }

    /// Creates an empty [`BlockStore`] whose chunks are checked out from and
    /// returned to the governed `region` (see [`RegionDepot::governing`]).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `num_parts == 0` or `rec_words == 0`.
    pub(crate) fn with_region_depot(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
        region: Arc<RegionDepot>,
    ) -> DataFusionResult<Self> {
        Self::with_options(num_parts, rec_words, reservation, None, Some(region))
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
        Self::with_options(num_parts, rec_words, reservation, depot, None)
    }

    /// Constructs a [`BlockStore`] with explicit optional slab and region
    /// depots for chunk reuse under `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] when `num_parts == 0` or
    /// `rec_words == 0`.
    fn with_options(
        num_parts: usize,
        rec_words: usize,
        reservation: TrackedReservation,
        depot: Option<Arc<SlabDepot>>,
        region: Option<Arc<RegionDepot>>,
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
            region,
            reservation,
            total_records: 0,
            depot,
            expected_words: 0,
            spill: None,
            #[cfg(test)]
            replayed_words: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Attaches a governed [`DiskManager`] so memory exhaustion during
    /// [`BlockSink::flush_block`] transitions excess blocks to disk spill.
    #[must_use]
    pub(crate) fn with_spill_manager(
        mut self,
        disk_manager: Arc<DiskManager>,
        pool: Arc<dyn MemoryPool>,
        cancel: Option<CancellationToken>,
    ) -> Self {
        self.spill = Some(BlockStoreSpillCtx {
            disk_manager,
            pool,
            cancel,
            active: None,
            sealed: None,
        });
        self
    }

    /// Flushes and seals any active disk-backed [`SpillStore`] before
    /// partition refill begins.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cancelled or flushing the spill file fails.
    pub(crate) fn seal_spill(&mut self) -> DataFusionResult<()> {
        if let Some(ctx) = self.spill.as_mut()
            && let Some(active) = ctx.active.take()
        {
            let store = active
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ctx.sealed = Some(store.seal(ctx.cancel.as_ref())?);
        }
        Ok(())
    }

    /// Returns the sealed disk run excess blocks moved to, if any (for tests).
    #[cfg(test)]
    pub(crate) fn sealed_spill(&self) -> Option<&Arc<SealedSpillRun>> {
        self.spill.as_ref().and_then(|ctx| ctx.sealed.as_ref())
    }

    /// Returns the words visitors have read back from this store (for tests).
    #[cfg(test)]
    pub(crate) fn replayed_words(&self) -> u64 {
        self.replayed_words
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns total records stored across all partitions.
    #[inline]
    #[must_use]
    pub(crate) const fn total_records(&self) -> usize {
        self.total_records
    }

    /// Returns currently reserved bytes governing this store.
    #[cfg(test)]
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
        admit_vec_growth(
            &mut self.reservation,
            &mut self.parts,
            self.num_parts,
            "directory",
        )?;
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
        admit_vec_growth(&mut self.reservation, spans, add_slots, "span list")
    }

    /// Allocates and admits a new backing chunk sized between `min_words` and
    /// `desired_words` (backing off by halves under tight memory pools).
    ///
    /// A charged slab retained by `self.depot` is reused first. Otherwise
    /// the chunk comes through the depot's governed [`RegionDepot`] (or this
    /// store's own region when region-backed), so a warm query
    /// reuses the faulted slabs an earlier query parked, up to twice
    /// `desired_words`, instead of allocating fresh pages; only a region
    /// miss allocates. When the pool
    /// refuses the page-rounded region size even at `min_words`, the chunk
    /// is allocated at exactly `min_words` instead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails even at `min_words`.
    fn alloc_chunk(&mut self, min_words: usize, desired_words: usize) -> DataFusionResult<usize> {
        let desired_words = desired_words.max(min_words);
        if self.chunks.len() == self.chunks.capacity() {
            let add = self.chunks.len().max(4);
            admit_vec_growth(&mut self.reservation, &mut self.chunks, add, "chunk list")?;
        }

        if let Some((buf, res)) = self
            .depot
            .as_ref()
            .and_then(|d| d.checkout_chunk(min_words, desired_words))
        {
            self.chunks.push(BlockChunk { buf, res });
            return Ok(self.chunks.len() - 1);
        }
        let region = match self.depot.as_ref() {
            Some(depot) => Some(&*depot.region),
            None => self.region.as_deref(),
        };

        let mut chunk_res = self.reservation.new_empty();
        let mut candidate_words = desired_words;
        let mut exact_fit = false;
        loop {
            let raw_bytes = candidate_words.checked_mul(8).ok_or_else(|| {
                DataFusionError::ResourcesExhausted("block store chunk byte overflow".to_owned())
            })?;
            let admit_bytes =
                if region.is_some() && raw_bytes >= crate::resources::memory::REGION_MIN {
                    crate::resources::memory::RegionDepot::region_bytes(raw_bytes)
                } else {
                    raw_bytes
                };
            match chunk_res.try_grow(admit_bytes) {
                Ok(()) => break,
                Err(err) => {
                    if candidate_words <= min_words {
                        // A region slab is page-rounded; a pool that only fits
                        // the exact minimum still admits an exact allocation.
                        if admit_bytes > raw_bytes && chunk_res.try_grow(raw_bytes).is_ok() {
                            exact_fit = true;
                            break;
                        }
                        return Err(err);
                    }
                    let halved = ((candidate_words / 2) / self.rec_words) * self.rec_words;
                    candidate_words = halved.max(min_words);
                }
            }
        }
        let fresh = if let Some(region) = region
            && !exact_fit
            && candidate_words >= DEPOT_MIN_WORDS
        {
            // An unreduced chunk adopts a parked chunk up to twice its size:
            // appends fill the whole capacity, so the faulted pages replace a
            // fresh allocation rather than idle. A backed-off one stays exact.
            let cover = if candidate_words == desired_words {
                2
            } else {
                1
            };
            let buf =
                region.try_take_vec_covering::<u64>(candidate_words, cover, &mut chunk_res)?;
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

    /// Allocates and admits a new shared chunk for `flush_block`, sized by
    /// the chunk count's scaled default, capped to any words still announced
    /// through [`BlockSink::expect_words`], and never below `min_words`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails even at `min_words`.
    fn push_new_shared_chunk(&mut self, min_words: usize) -> DataFusionResult<usize> {
        let shift = self.chunks.len().min(4);
        let mut scaled = (INITIAL_CHUNK_WORDS << shift).min(MAX_CHUNK_WORDS);
        if self.expected_words > 0 {
            scaled = scaled.min(self.expected_words);
        }
        let desired_words = ((scaled / self.rec_words).max(1) * self.rec_words).max(min_words);
        let idx = self.alloc_chunk(min_words, desired_words)?;
        self.shared_chunk = Some(u32::try_from(idx).map_err(|_| {
            DataFusionError::ResourcesExhausted("block store chunk index overflow".to_owned())
        })?);
        Ok(idx)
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

/// Grows `vec` by `add` slots with the bytes admitted through `res` first,
/// keeping `res` charged to exactly the capacity the growth produced.
///
/// On refusal or allocation failure `vec` shrinks back toward its prior
/// capacity and `res` is reconciled to the capacity that actually remains, so
/// a retried growth never accumulates charges for capacity that does not
/// exist.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on byte overflow, pool
/// refusal, or allocator failure.
fn admit_vec_growth<T>(
    res: &mut TrackedReservation,
    vec: &mut Vec<T>,
    add: usize,
    what: &str,
) -> DataFusionResult<()> {
    let (before_cap, before_res) = (vec.capacity(), res.reserved());
    let bytes = add.checked_mul(size_of::<T>()).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!("block store {what} overflow"))
    })?;
    res.try_grow(bytes)?;
    let grown = vec
        .try_reserve_exact(add)
        .map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("block store {what} alloc failed: {e}"))
        })
        .and_then(|()| {
            let actual = (vec.capacity() - before_cap) * size_of::<T>();
            if actual == bytes {
                Ok(())
            } else {
                res.sync_exact(before_res + actual)
            }
        });
    if grown.is_err() {
        vec.shrink_to(before_cap);
        // `shrink_to` may keep capacity above `before_cap`; charge exactly what
        // remains. Shrinking never refuses; a refused growth here can only be
        // allocator slack that the growth attempt itself could not charge.
        let kept = (vec.capacity() - before_cap) * size_of::<T>();
        let _ = res.sync_exact(before_res + kept);
    }
    grown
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
        let (spans_len, last_len) = (
            part_state.spans.len(),
            part_state.spans.last().map(|span| span.len_words),
        );
        let shared_len = shared.map(|idx| self.chunks[idx as usize].buf.len());
        let chunks_len = self.chunks.len();
        if let Err(err) = self.append_shared_split(part_idx, shared, fit_words, records) {
            // All-or-nothing: the caller keeps the whole block and retries it,
            // so a refused remainder leaves neither the fitting prefix visible
            // nor a newly admitted chunk charged; the retry re-admits it.
            let part_state = &mut self.parts[part_idx];
            part_state.spans.truncate(spans_len);
            if let (Some(last), Some(len)) = (part_state.spans.last_mut(), last_len) {
                last.len_words = len;
            }
            if let (Some(idx), Some(len)) = (shared, shared_len) {
                self.chunks[idx as usize].buf.truncate(len);
            }
            self.chunks.truncate(chunks_len);
            self.shared_chunk = shared;
            if matches!(err, DataFusionError::ResourcesExhausted(_))
                && let Some(ctx) = self.spill.as_mut()
            {
                let store_mutex = if let Some(active) = ctx.active.as_mut() {
                    active
                } else {
                    let opened = SpillStore::new(
                        &ctx.disk_manager,
                        self.num_parts,
                        self.rec_words,
                        &ctx.pool,
                    )?;
                    ctx.active.insert(Mutex::new(opened))
                };
                store_mutex
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .write_block(part, records, ctx.cancel.as_ref())?;
                self.parts[part_idx].records += count;
                self.total_records += count;
                self.expected_words = self.expected_words.saturating_sub(records.len());
                return Ok(());
            }
            return Err(err);
        }
        self.parts[part_idx].records += count;
        self.total_records += count;
        self.expected_words = self.expected_words.saturating_sub(records.len());
        Ok(())
    }

    /// Records `words` as the volume the following flushes deliver; each
    /// accepted block counts it down, and fresh shared chunks are capped to
    /// the remainder until it reaches zero.
    fn expect_words(&mut self, words: usize) {
        self.expected_words = words;
    }
}

impl Drop for BlockStore {
    fn drop(&mut self) {
        if let Some(depot) = self.depot.as_ref() {
            for chunk in self.chunks.drain(..) {
                depot.checkin(chunk.buf, chunk.res);
            }
        } else if let Some(region) = self.region.as_ref()
            && !self.chunks.is_empty()
        {
            let (bufs, reservations): (Vec<_>, Vec<_>) = self
                .chunks
                .drain(..)
                .map(|chunk| (chunk.buf, chunk.res))
                .unzip();
            region.put_vecs(bufs);
            drop(reservations);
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
        if let Some(ctx) = self.spill.as_ref()
            && let Some(sealed) = ctx.sealed.as_ref()
        {
            let mut stopped = false;
            sealed.visit_partition_with_cancel(partition, ctx.cancel.as_ref(), &mut |slice| {
                #[cfg(test)]
                self.replayed_words
                    .fetch_add(slice.len() as u64, std::sync::atomic::Ordering::Relaxed);
                let flow = visitor(slice)?;
                if matches!(flow, ControlFlow::Break(())) {
                    stopped = true;
                }
                Ok(flow)
            })?;
            if stopped {
                return Ok(());
            }
        }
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
            #[cfg(test)]
            self.replayed_words.fetch_add(
                u64::from(span.len_words),
                std::sync::atomic::Ordering::Relaxed,
            );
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
        let depot = SlabDepot::new(&pool);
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

    /// The partition directory is charged before it is allocated: one byte
    /// short refuses and keeps nothing, and an exact fit holds exactly it.
    ///
    /// # Panics
    ///
    /// Panics if the charge differs from the directory's size.
    #[test]
    fn directory_is_charged_before_it_is_allocated() {
        const PARTS: usize = 2_048;
        let bytes = PARTS * size_of::<PartSlabs>();
        for limit in [bytes - 1, bytes] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let res = TrackedReservation::new("bs_directory", &pool);
            let mut store = BlockStore::new(PARTS, 2, res).expect("store");
            assert_eq!(pool.reserved(), 0, "nothing is held before the first flush");
            let opened = store.ensure_directory();
            if limit == bytes {
                opened.expect("exact fit");
                assert_eq!((store.parts.len(), pool.reserved()), (PARTS, bytes));
            } else {
                assert!(matches!(
                    opened,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
                assert_eq!((store.parts.capacity(), pool.reserved()), (0, 0));
            }
        }
    }

    /// Dirty scratch keeps its initialized length and contents across layouts
    /// and queries (no zero fill), charges exact capacity, and a refused
    /// checkout leaves nothing charged.
    #[test]
    fn scratch_checkout_reuses_dirty_initialized_length_across_layouts() {
        let region = Arc::new(RegionDepot::with_max_bytes(64 << 20));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let exact = |buf: &Vec<u64>, res: &TrackedReservation| {
            assert_eq!(res.reserved(), buf.capacity() * size_of::<u64>());
        };
        let depot = SlabDepot::parking_in(Arc::clone(&region));
        let (mut wide, res) = depot.checkout_scratch(16_384, "wide", &pool).expect("wide");
        exact(&wide, &res);
        assert!(wide.len() >= 16_384);
        wide.fill(7);
        let wide_len = wide.len();
        depot.checkin(wide, res);
        let (narrow, res) = depot
            .checkout_scratch(16_000, "narrow", &pool)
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

        let next_query = SlabDepot::parking_in(Arc::clone(&region));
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
        let refused =
            SlabDepot::parking_in(Arc::clone(&region)).checkout_scratch(16_384, "refused", &tiny);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(tiny.reserved(), 0);
    }

    /// Worker scratch never adopts a slab above its class-rounded request:
    /// with a 3x-oversized slab parked in the query depot and another in the
    /// process depot, two workers under a grant fitting exactly two classes
    /// admit the same bytes as from cold depots, and both oversized slabs
    /// stay parked and retrievable afterwards.
    #[test]
    fn scratch_checkout_admits_cold_and_oversized_warm_workers_identically() {
        let region = Arc::new(RegionDepot::with_max_bytes(64 << 20));
        let words = 3 * INITIAL_CHUNK_WORDS / 2;
        let class = RegionDepot::pooled_vec_capacity_bytes::<u64>(words);
        let wide = 3 * class / size_of::<u64>();
        let admit = |depot: &SlabDepot, grant: usize| {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(grant));
            let a = depot.checkout_scratch(words, "a", &pool).expect("first");
            let b = depot.checkout_scratch(words, "b", &pool).expect("second");
            let third = depot.checkout_scratch(words, "c", &pool);
            assert!(matches!(third, Err(DataFusionError::ResourcesExhausted(_))));
            let caps = (a.0.capacity(), b.0.capacity(), pool.reserved());
            drop((a, b));
            assert_eq!(pool.reserved(), 0);
            caps
        };
        let cold = admit(&SlabDepot::parking_in(Arc::clone(&region)), 2 * class);
        assert_eq!(cold, (class / 8, class / 8, 2 * class));

        let parker: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let warm = SlabDepot::parking_in(Arc::clone(&region));
        let (local, local_res) = warm
            .checkout_scratch(wide, "local", &parker)
            .expect("local");
        let (parked, parked_res) = warm
            .checkout_scratch(wide, "parked", &parker)
            .expect("park");
        warm.checkin(local, local_res);
        drop(parked_res);
        region.put_initialized_u64_vec(parked);
        assert_eq!(
            admit(&warm, 2 * class),
            cold,
            "oversized warm slabs are refused"
        );
        let (back, res) = warm
            .checkout_scratch(wide, "back", &parker)
            .expect("local back");
        assert_eq!(
            back.capacity(),
            wide,
            "local oversized slab stays retrievable"
        );
        let region_back = region
            .try_take_initialized_u64_bounded(wide, wide * 8)
            .expect("region");
        assert_eq!(
            region_back.capacity(),
            wide,
            "parked oversized slab stays retrievable"
        );
        drop((back, res, warm, region_back));
        assert_eq!(parker.reserved(), 0);
    }

    /// Slabs the query depot cannot retain release their charge and park
    /// dirty in a bounded process depot: parking past the bound evicts the
    /// oldest slab, and the next query's checkout reuses the newest one dirty.
    #[test]
    fn unretained_checkin_parks_bounded_and_serves_next_query_dirty() {
        let words = INITIAL_CHUNK_WORDS / 4;
        let bound = words * size_of::<u64>() * 3 / 2;
        let region = Arc::new(RegionDepot::with_max_bytes(bound));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let depot = SlabDepot::parking_in(Arc::clone(&region));
        let (mut older, older_res) = depot
            .checkout_scratch(words, "older", &pool)
            .expect("older");
        let (mut newer, newer_res) = depot
            .checkout_scratch(words, "newer", &pool)
            .expect("newer");
        assert!(
            newer.capacity() < INITIAL_CHUNK_WORDS,
            "below the depot slab range"
        );
        older.fill(8);
        newer.fill(9);
        let newer_ptr = newer.as_ptr();
        depot.checkin(older, older_res);
        depot.checkin(newer, newer_res);
        assert_eq!(pool.reserved(), 0, "unretained slabs release their charge");
        assert!(
            region.parked_bytes() <= bound && region.entries() == 1,
            "bounded parking"
        );
        drop(depot);

        let next_query = SlabDepot::parking_in(Arc::clone(&region));
        let (warm, res) = next_query
            .checkout_scratch(words, "warm", &pool)
            .expect("warm");
        assert_eq!(warm.as_ptr(), newer_ptr, "newest parked slab is reused");
        assert!(warm.iter().all(|&w| w == 9), "parked slab is reused dirty");
        assert_eq!(res.reserved(), warm.capacity() * size_of::<u64>());
        drop((warm, res, next_query));
        assert_eq!((pool.reserved(), region.parked_bytes()), (0, 0));
    }

    /// A refused remainder chunk admission (span growth refused after the
    /// new chunk was charged) releases the new chunk's charge, and the retry
    /// stores the block exactly once after the prior records.
    #[test]
    fn refused_remainder_restores_shared_chunk_and_reservation() {
        let cap = 1 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
        let mut store = BlockStore::new(2, 2, TrackedReservation::new("bs_rem", &pool)).expect("s");
        let mut stored: Vec<u64> = Vec::new();
        for (i, part) in [0_u32, 1, 0, 1, 0, 1, 0].into_iter().enumerate() {
            let block: Vec<u64> = (0..1_000).map(|w| (i as u64) << 32 | w).collect();
            store.flush_block(part, &block, 500).expect("fill");
            if part == 0 {
                stored.extend_from_slice(&block);
            }
        }
        assert_eq!(store.parts[0].spans.len(), store.parts[0].spans.capacity());
        let remainder_bytes = (2_000 - (INITIAL_CHUNK_WORDS - 7_000)) * size_of::<u64>();
        let (before_store, before_pool) = (store.reserved_bytes(), pool.reserved());
        let mut hog = TrackedReservation::new("hog", &pool);
        hog.sync_exact(cap - before_pool - remainder_bytes)
            .expect("hog");
        let block: Vec<u64> = (0..2_000).map(|w| 99 << 32 | w).collect();
        let refused = store.flush_block(0, &block, 1_000);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(
            store.reserved_bytes(),
            before_store,
            "new chunk charge released"
        );
        assert_eq!(pool.reserved(), before_pool + hog.reserved());
        drop(hog);
        store.flush_block(0, &block, 1_000).expect("retry");
        let mut visible = Vec::new();
        store
            .visit_partition(0, &mut |s| {
                visible.extend_from_slice(s);
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
        assert_eq!(
            visible,
            [stored, block].concat(),
            "retried block stored once"
        );
        assert_eq!(store.total_records(), 4 * 500 + 1_000 + 3 * 500);
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }

    /// A growth whose allocation fails restores both capacity and charge, so
    /// repeated retries never accumulate charges for capacity that does not
    /// exist.
    #[test]
    fn failed_growth_allocation_restores_charge_for_retry() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(usize::MAX));
        let mut res = TrackedReservation::new("bs_growth", &pool);
        let mut vec: Vec<u8> = Vec::new();
        admit_vec_growth(&mut res, &mut vec, 16, "probe").expect("small growth");
        let (cap, charged) = (vec.capacity(), res.reserved());
        assert_eq!(charged, cap);
        for _ in 0..3 {
            let refused = admit_vec_growth(&mut res, &mut vec, usize::MAX / 2 + 1, "probe");
            assert!(matches!(
                refused,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!((vec.capacity(), res.reserved()), (cap, charged));
            assert_eq!(pool.reserved(), charged);
        }
    }

    /// Chunk checkout prefers the smallest retained slab covering the desired
    /// size, else the largest charged slab still covering the minimum, and
    /// moves each slab's exact charge with it instead of allocating.
    #[test]
    fn chunk_checkout_prefers_covering_slab_then_largest_charged() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let depot = SlabDepot::new(&pool);
        for words in [9_000, 20_000, 40_000] {
            let mut res = TrackedReservation::new("slab", &pool);
            res.sync_exact(words * size_of::<u64>()).expect("charge");
            depot.checkin(vec![1_u64; words], res);
        }
        let charged = pool.reserved();
        let cap_of = |hit: Option<(Vec<u64>, TrackedReservation)>| {
            let (buf, res) = hit.expect("hit");
            assert!(buf.is_empty());
            assert_eq!(res.reserved(), buf.capacity() * size_of::<u64>());
            buf.capacity()
        };
        assert_eq!(
            cap_of(depot.checkout_chunk(100, 15_000)),
            20_000,
            "smallest covering slab"
        );
        assert_eq!(
            cap_of(depot.checkout_chunk(100, 60_000)),
            40_000,
            "largest charged slab below desired"
        );
        assert!(
            depot.checkout_chunk(10_000, 60_000).is_none(),
            "below the minimum stays retained"
        );
        assert_eq!(cap_of(depot.checkout_chunk(100, 60_000)), 9_000);
        assert_eq!(
            pool.reserved(),
            charged - 69_000 * size_of::<u64>(),
            "dropped checkouts release charge"
        );
        drop(depot);
        assert_eq!(pool.reserved(), 0);
    }

    /// A minimum flush that fits the pool exactly is admitted even though its
    /// page-rounded region size (600 words: 4,800 B rounded to 8,192 B) does
    /// not, at exactly the minimum size, and releases every byte.
    #[test]
    fn tight_pool_admits_exact_fit_flush_when_region_rounding_refuses() {
        let cap = 1 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
        let depot = SlabDepot::new(&pool);
        let res = TrackedReservation::new("bs_exact", &pool);
        let mut store = BlockStore::with_depot(1, 4, res, Some(Arc::clone(&depot))).expect("store");
        let mut hog = TrackedReservation::new("hog", &pool);
        let exact = 600 * size_of::<u64>();
        hog.sync_exact(cap - pool.reserved() - exact - 2_048)
            .expect("hog");
        let block: Vec<u64> = (0..600).collect();
        store.flush_block(0, &block, 150).expect("exact-fit flush");
        let chunk = &store.chunks[0];
        assert_eq!((chunk.buf.capacity(), chunk.res.reserved()), (600, exact));
        let mut read_back = Vec::new();
        store
            .visit_partition(0, &mut |words| {
                read_back.extend_from_slice(words);
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
        assert_eq!(read_back, block);
        drop((store, depot, hog));
        assert_eq!(pool.reserved(), 0);
    }

    /// A warm query's store reuses the chunk an earlier query's depot parked
    /// in the process region instead of allocating fresh backing storage,
    /// charges its exact capacity, and leaks no reservation.
    #[test]
    fn warm_store_reuses_region_parked_chunk_on_depot_miss() {
        let region = Arc::new(RegionDepot::with_max_bytes(64 << 20));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let block: Vec<u64> = (0..16_000).collect();
        let flush = |label: &str| {
            let depot = SlabDepot::parking_in(Arc::clone(&region));
            let res = TrackedReservation::new(label, &pool);
            let mut store = BlockStore::with_depot(4, 4, res, Some(depot)).expect("store");
            store.flush_block(1, &block, 4_000).expect("flush");
            let chunk = &store.chunks[0];
            assert_eq!(
                chunk.res.reserved(),
                chunk.buf.capacity() * size_of::<u64>()
            );
            chunk.buf.as_ptr()
        };
        let cold = flush("cold");
        assert_eq!(pool.reserved(), 0);
        assert!(
            region.parked_bytes() > 0,
            "the cold query's chunk is parked"
        );
        let takes = region.takes();
        let warm = flush("warm");
        assert_eq!(warm, cold, "warm store reuses the parked chunk");
        assert!(region.takes() > takes);
        assert_eq!(pool.reserved(), 0);
    }

    /// A warm repeat of a region-backed store, whether its final drain is
    /// smaller than the cold run's or it follows a full ingest, provisions
    /// every chunk from chunks the cold run parked (no fresh allocation),
    /// charges each chunk's exact capacity, and the governed pool settles to
    /// 0 B once the stores drop and the depot retires.
    ///
    /// # Panics
    ///
    /// Panics if a store fails to build or flush, a chunk's charge differs
    /// from its capacity, a warm repeat allocates, or the pool does not
    /// settle to 0 B on retirement.
    #[test]
    fn region_store_warm_repeat_allocates_no_fresh_chunk_and_settles_to_zero() {
        let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
        let (region, pool) = RegionDepot::for_pool(raw);
        let block: Vec<u64> = (0..7 * 1_000).collect();
        let run = |(blocks, tail): (usize, usize)| {
            let res = TrackedReservation::new("bs_warm", &pool);
            let mut store =
                BlockStore::with_region_depot(8, 7, res, Arc::clone(&region)).expect("store");
            for i in 0..blocks {
                let part = u32::try_from(i % 8).expect("part");
                store
                    .flush_block(part, &block[..7 * 512], 512)
                    .expect("flush");
            }
            store.expect_words(7 * tail);
            store
                .flush_block(3, &block[..7 * tail], tail)
                .expect("drain");
            let exact = |c: &BlockChunk| c.res.reserved() == c.buf.capacity() * 8;
            assert!(store.chunks.iter().all(exact), "exact chunk charge");
        };
        for (cold, warm) in [((0, 1_000), (0, 800)), ((400, 300), (380, 200))] {
            run(cold);
            let allocs = region.allocs();
            run(warm);
            assert_eq!(region.allocs(), allocs, "warm repeat allocates no chunk");
        }
        assert!(pool.reserved() > 0, "parked chunks stay charged");
        region.retire();
        assert_eq!(pool.reserved(), 0, "retirement settles to 0 B");
    }
}
