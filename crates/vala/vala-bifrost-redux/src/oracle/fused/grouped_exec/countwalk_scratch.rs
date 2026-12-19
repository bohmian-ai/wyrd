use crate::storage::dictionary::cache::{DerivedCodeCacheEntry, InlineStrPredFast};

/// Arena-backed folded bucket slot stored inline inside [`CountWalkChunkScratch`].
#[derive(Clone, Copy)]
struct DerivedBucketSlot {
    fp: [u64; 2],
    key_off: u32,
    key_len: u32,
    count: u64,
    sum_len: u64,
    min_len: u64,
    max_len: u64,
    min_code: u32,
    max_code: u32,
    min_off: u32,
    min_len_bytes: u32,
    min_cap: u32,
    max_off: u32,
    max_len_bytes: u32,
    max_cap: u32,
    rep_code: u32,
    /// Dictionary-scope derived-image class (see [`DerivedCodeCacheEntry::rep_code`]):
    /// equal classes merge without byte confirmation.
    class: u32,
    bytes_resolved: bool,
    next_in_chain: u32,
}

/// Newtype key for 128-bit `[u64; 2]` fingerprints whose [`Hash`] writes `fp[0]`
/// directly via `write_u64` (never Rust's slice length prefix), while [`Eq`]
/// compares the full 128-bit value.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Fp128Key([u64; 2]);

impl std::hash::Hash for Fp128Key {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.0[0]);
    }
}

/// Zero-overhead identity hasher for [`Fp128Key`], returning `fp[0]` directly.
#[derive(Default)]
struct IdentityFpHasher(u64);

impl std::hash::Hasher for IdentityFpHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            let mut buf = [0_u8; 8];
            buf.copy_from_slice(&bytes[..8]);
            self.0 = u64::from_ne_bytes(buf);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FpMap = HashMap<Fp128Key, u32, std::hash::BuildHasherDefault<IdentityFpHasher>>;

/// Reusable bucket-folding hash table and arena backing derived-key folds.
pub(super) struct CountWalkBucketTable {
    group_res: FusedReservation,
    fp_map: FpMap,
    buckets: Vec<DerivedBucketSlot>,
    bucket_bytes: Vec<u8>,
}

impl CountWalkBucketTable {
    /// Creates an empty [`CountWalkBucketTable`] bound to `pool`.
    fn new(pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Self {
        Self {
            group_res: FusedReservation::new("FusedDictGroupExec[cw_local_groups]", pool),
            fp_map: FpMap::default(),
            buckets: Vec::new(),
            bucket_bytes: Vec::new(),
        }
    }

    /// Computes total allocated backing bytes across bucket containers.
    fn backing_bytes(&self) -> usize {
        let map = hash_map_cap_bytes(&self.fp_map);
        let slots = self.buckets.capacity().saturating_mul(size_of::<DerivedBucketSlot>());
        map.saturating_add(slots).saturating_add(self.bucket_bytes.capacity())
    }

    /// Grows [`Self::group_res`] in power-of-two batches to cover `needed_bytes`.
    fn ensure_reserved_bytes(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        let cur = self.group_res.reserved();
        if needed_bytes <= cur {
            return Ok(());
        }
        let doubled = needed_bytes.max(cur.saturating_mul(2)).max(16 * 1024);
        match self.group_res.try_grow_to(doubled) {
            Ok(()) => Ok(()),
            Err(DataFusionError::ResourcesExhausted(_)) => {
                self.group_res.try_grow_to(needed_bytes)
            }
            Err(err) => Err(err),
        }
    }

    /// Appends `bytes` into `bucket_bytes`, returning `(off, len)`.
    fn push_bucket_bytes(
        &mut self,
        bytes: &[u8],
        arena_bytes: usize,
    ) -> DataFusionResult<(u32, u32)> {
        let len_u32 = u32::try_from(bytes.len()).map_err(|_| {
            DataFusionError::Execution("CountWalk bucket byte length exceeds u32".to_owned())
        })?;
        let off_u32 = u32::try_from(self.bucket_bytes.len()).map_err(|_| {
            DataFusionError::Execution("CountWalk bucket arena exceeds u32".to_owned())
        })?;
        let needed_len = self.bucket_bytes.len().saturating_add(bytes.len());
        if needed_len > self.bucket_bytes.capacity() {
            let next_cap = needed_len
                .max(self.bucket_bytes.capacity().saturating_mul(2))
                .max(4_096);
            let delta = next_cap.saturating_sub(self.bucket_bytes.capacity());
            self.ensure_reserved_bytes(self.backing_bytes().saturating_add(arena_bytes).saturating_add(delta))?;
            self.bucket_bytes
                .reserve(next_cap - self.bucket_bytes.len());
        }
        self.bucket_bytes.extend_from_slice(bytes);
        Ok((off_u32, len_u32))
    }

    /// Returns peak backing bytes while growing `buckets` to `bucket_cap` and
    /// `fp_map` to `map_cap` slots.
    ///
    /// Each replaced allocation stays live beside its successor until the
    /// move completes, so the peak is the current backing plus every new
    /// allocation; targets at or below current capacity add nothing.
    fn growth_peak_bytes(&self, bucket_cap: usize, map_cap: usize) -> usize {
        let buckets = if bucket_cap > self.buckets.capacity() {
            bucket_cap.saturating_mul(size_of::<DerivedBucketSlot>())
        } else {
            0
        };
        let map = if map_cap > self.fp_map.capacity() {
            crate::resources::hashmap_bytes::hashmap_backing_bytes::<Fp128Key, u32>(map_cap)
        } else {
            0
        };
        self.backing_bytes().saturating_add(buckets).saturating_add(map)
    }

    /// Grows `buckets` and `fp_map` to at least `bucket_cap` and `map_cap`
    /// slots after admitting their replacement peak plus `arena_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// the replacement peak; no container grows in that case.
    fn grow_to(&mut self, bucket_cap: usize, map_cap: usize, arena_bytes: usize) -> DataFusionResult<()> {
        if bucket_cap <= self.buckets.capacity() && map_cap <= self.fp_map.capacity() {
            return Ok(());
        }
        self.ensure_reserved_bytes(
            self.growth_peak_bytes(bucket_cap, map_cap).saturating_add(arena_bytes),
        )?;
        self.buckets.reserve_exact(bucket_cap.saturating_sub(self.buckets.len()));
        self.fp_map.reserve(map_cap.saturating_sub(self.fp_map.len()));
        Ok(())
    }

    /// Ensures `buckets` and `fp_map` have room for one more distinct bucket.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// the doubled containers' replacement peak.
    fn reserve_new_bucket_slot(&mut self, arena_bytes: usize) -> DataFusionResult<()> {
        let bucket_cap = if self.buckets.len() == self.buckets.capacity() {
            self.buckets.capacity().saturating_add(self.buckets.capacity().max(64))
        } else {
            0
        };
        let map_cap = if self.fp_map.len() >= self.fp_map.capacity() {
            self.fp_map.len().saturating_add(self.fp_map.capacity().max(64))
        } else {
            0
        };
        self.grow_to(bucket_cap, map_cap, arena_bytes)
    }

    /// Clears bucket and arena lengths while retaining backing allocations.
    fn clear_buckets_only(&mut self) {
        self.fp_map.clear();
        self.buckets.clear();
        self.bucket_bytes.clear();
    }

    /// Updates exact `MIN` representative inside `buckets[idx]`.
    fn update_bucket_min(
        &mut self,
        idx: usize,
        (is_sorted, has_derived): (bool, bool),
        code: u32,
        orig: &[u8],
        arena_bytes: usize,
    ) -> DataFusionResult<()> {
        if is_sorted {
            if code < self.buckets[idx].min_code {
                self.buckets[idx].min_code = code;
            }
            return Ok(());
        }
        let b = self.buckets[idx];
        let (lo, len) = if has_derived {
            (b.min_off as usize, b.min_len_bytes as usize)
        } else {
            (b.key_off as usize, b.key_len as usize)
        };
        if orig < &self.bucket_bytes[lo..lo + len] {
            self.buckets[idx].min_code = code;
            if has_derived {
                if orig.len() <= b.min_cap as usize {
                    let start = b.min_off as usize;
                    self.bucket_bytes[start..start + orig.len()].copy_from_slice(orig);
                    self.buckets[idx].min_len_bytes =
                        u32::try_from(orig.len()).unwrap_or(u32::MAX);
                } else {
                    let (off, new_len) = self.push_bucket_bytes(orig, arena_bytes)?;
                    self.buckets[idx].min_off = off;
                    self.buckets[idx].min_len_bytes = new_len;
                    self.buckets[idx].min_cap = new_len;
                }
            }
        }
        Ok(())
    }

    /// Updates exact `MAX` representative inside `buckets[idx]`.
    fn update_bucket_max(
        &mut self,
        idx: usize,
        (is_sorted, has_derived): (bool, bool),
        code: u32,
        orig: &[u8],
        arena_bytes: usize,
    ) -> DataFusionResult<()> {
        if is_sorted {
            if code > self.buckets[idx].max_code {
                self.buckets[idx].max_code = code;
            }
            return Ok(());
        }
        let b = self.buckets[idx];
        let (lo, len) = if has_derived {
            (b.max_off as usize, b.max_len_bytes as usize)
        } else {
            (b.key_off as usize, b.key_len as usize)
        };
        if orig > &self.bucket_bytes[lo..lo + len] {
            self.buckets[idx].max_code = code;
            if has_derived {
                if orig.len() <= b.max_cap as usize {
                    let start = b.max_off as usize;
                    self.bucket_bytes[start..start + orig.len()].copy_from_slice(orig);
                    self.buckets[idx].max_len_bytes =
                        u32::try_from(orig.len()).unwrap_or(u32::MAX);
                } else {
                    let (off, new_len) = self.push_bucket_bytes(orig, arena_bytes)?;
                    self.buckets[idx].max_off = off;
                    self.buckets[idx].max_len_bytes = new_len;
                    self.buckets[idx].max_cap = new_len;
                }
            }
        }
        Ok(())
    }
}

/// Weighted aggregate payload folded into [`CountWalkBucketTable`].
struct DerivedAggregateArgs<'a> {
    fp: [u64; 2],
    derived_bytes: &'a [u8],
    count: u64,
    sum_len: u64,
    min_len: u64,
    max_len: u64,
    min_code: u32,
    min_orig: &'a [u8],
    max_code: u32,
    max_orig: &'a [u8],
    rep_code: u32,
    /// Dictionary-scope derived-image class stored on the inserted bucket, so later runs of
    /// the same class merge into it without byte confirmation.
    class: u32,
}

/// Reusable carried aggregate collapsing contiguous equal derived host images
/// before inserting or folding into [`CountWalkBucketTable`].
#[derive(Default)]
struct CarriedDerivedAggregate {
    active: bool,
    bytes_resolved: bool,
    fp: [u64; 2],
    rep_code: u32,
    /// Dictionary-scope derived-image class of this run (see [`DerivedCodeCacheEntry::rep_code`]):
    /// a cached code of the same class shares the run's derived bytes without re-extraction.
    class: u32,
    derived_bytes: Vec<u8>,
    count: u64,
    sum_len: u64,
    min_len: u64,
    max_len: u64,
    min_code: u32,
    max_code: u32,
    min_orig: Vec<u8>,
    max_orig: Vec<u8>,
}

impl CarriedDerivedAggregate {
    /// Creates an empty [`CarriedDerivedAggregate`].
    fn new() -> Self {
        Self::default()
    }

    /// Computes retained heap backing bytes across carried byte buffers.
    fn backing_bytes(&self) -> usize {
        self.derived_bytes
            .capacity()
            .saturating_add(self.min_orig.capacity())
            .saturating_add(self.max_orig.capacity())
    }

    /// Accumulates weighted count and length extrema for the current carried group.
    #[inline]
    fn bump_len(&mut self, count: u64, code_len: u64) {
        self.count = self.count.saturating_add(count);
        self.sum_len = self.sum_len.saturating_add(code_len.saturating_mul(count));
        self.min_len = self.min_len.min(code_len);
        self.max_len = self.max_len.max(code_len);
    }

    /// Marks the carried aggregate inactive while retaining backing capacity.
    fn clear(&mut self) {
        self.active = false;
        self.bytes_resolved = false;
        self.rep_code = 0;
        self.derived_bytes.clear();
        self.min_orig.clear();
        self.max_orig.clear();
    }

    /// Releases all retained byte buffers.
    fn release(&mut self) {
        self.active = false;
        self.bytes_resolved = false;
        self.rep_code = 0;
        self.derived_bytes = Vec::new();
        self.min_orig = Vec::new();
        self.max_orig = Vec::new();
    }
}

/// Borrowed dictionary resolution context for lazy derived-byte collision
/// confirmation and unsorted `MIN`/`MAX` representative resolution.
struct BorrowedDerivedCtx<'a> {
    dict_slice: &'a DictValuesSlice,
    fc_scratch: &'a mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    pattern: Option<crate::storage::dictionary::derive::PrefixDelimPattern>,
    check_tail_newline: bool,
}

/// Returns `true` when folding a second code needs its original bytes for exact
/// unsorted MIN/MAX selection (code order never implies byte order there).
#[inline]
fn needs_orig_extrema((lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool)) -> bool {
    !is_sorted && has_derived && (lay.has_min_same_col || lay.max_code_slot.is_some())
}

/// Extracts derived key bytes from `orig` according to `pattern` and `check_tail_newline`.
#[inline]
fn extract_borrowed_derived(
    orig: &[u8],
    pattern: Option<crate::storage::dictionary::derive::PrefixDelimPattern>,
    check_tail_newline: bool,
) -> &[u8] {
    match pattern {
        Some(p) => {
            crate::storage::dictionary::derive::extract_prefix_delim_bytes(
                orig,
                p,
                check_tail_newline,
            )
            .0
        }
        None => orig,
    }
}

/// Copies `src` into `dst`, admitting capacity growth under `table.group_res`
/// before allocating.
fn copy_carried_bytes(
    dst: &mut Vec<u8>,
    src: &[u8],
    table: &mut CountWalkBucketTable,
    other_arena_bytes: usize,
) -> DataFusionResult<()> {
    if src.len() > dst.capacity() {
        let next_cap = src.len().max(dst.capacity().saturating_mul(2)).max(256);
        let delta = next_cap.saturating_sub(dst.capacity());
        let needed = table
            .backing_bytes()
            .saturating_add(other_arena_bytes)
            .saturating_add(delta);
        table.ensure_reserved_bytes(needed)?;
        dst.clear();
        dst.reserve_exact(next_cap);
    } else {
        dst.clear();
    }
    dst.extend_from_slice(src);
    Ok(())
}

/// Reusable worker-local scratch buffers and arena-backed derived-key fold
/// state across [`CountWalkWorkerState::flush_live_code_chunk`] calls.
///
/// Capacity is reserved in power-of-two batches via `table.group_res` so the
/// global memory pool ledger lock is touched `O(log N)` times across a worker's
/// lifetime instead of once per bucket or per extremum update.
pub(super) struct CountWalkChunkScratch {
    table: CountWalkBucketTable,
    arena: Vec<u8>,
    spans: Vec<Option<(usize, usize)>>,
    keep: Vec<bool>,
    tmp_buf: Vec<u8>,
    prefix_buf: Vec<u8>,
    carried: CarriedDerivedAggregate,
}

impl CountWalkChunkScratch {
    /// Creates an empty [`CountWalkChunkScratch`] bound to `pool`.
    pub(super) fn new(pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Self {
        Self {
            table: CountWalkBucketTable::new(pool),
            arena: Vec::new(),
            spans: Vec::new(),
            keep: Vec::new(),
            tmp_buf: Vec::new(),
            prefix_buf: Vec::new(),
            carried: CarriedDerivedAggregate::new(),
        }
    }

    /// Returns currently reserved pool bytes governing this scratch.
    #[cfg(test)]
    pub(super) const fn reserved_bytes(&self) -> usize {
        self.table.group_res.reserved()
    }

    /// Computes allocated backing bytes for arena/span/tmp/carried buffers outside [`Self::table`].
    pub(super) fn arena_backing_bytes(&self) -> usize {
        self.arena
            .capacity()
            .saturating_add(self.spans.capacity().saturating_mul(size_of::<Option<(usize, usize)>>()))
            .saturating_add(self.keep.capacity().saturating_mul(size_of::<bool>()))
            .saturating_add(self.tmp_buf.capacity())
            .saturating_add(self.prefix_buf.capacity())
            .saturating_add(self.carried.backing_bytes())
    }

    /// Computes total allocated backing bytes across all retained containers.
    fn backing_bytes(&self) -> usize {
        self.table
            .backing_bytes()
            .saturating_add(self.arena_backing_bytes())
    }

    /// Returns `true` when [`Self::table`] holds no folded buckets.
    fn table_is_empty(&self) -> bool {
        self.table.buckets.is_empty()
    }

    /// Returns `true` when [`Self::table`] has reached the bounded per-flush bucket or byte limit.
    fn table_should_flush(&self) -> bool {
        self.table.buckets.len() >= COUNTWALK_SPARSE_FLUSH_CODES
            || self.table.backing_bytes() >= (4 << 20)
    }

    /// Copies `src` into [`Self::prefix_buf`] under `table.group_res` governance.
    fn store_prev_prefix(&mut self, src: &[u8]) -> DataFusionResult<()> {
        let arena_bytes = self
            .arena_backing_bytes()
            .saturating_sub(self.prefix_buf.capacity());
        copy_carried_bytes(&mut self.prefix_buf, src, &mut self.table, arena_bytes)?;
        self.table.ensure_reserved_bytes(self.backing_bytes())
    }

    /// Grows `table.group_res` in power-of-two batches to cover `needed_bytes`.
    fn ensure_reserved_bytes(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        self.table.ensure_reserved_bytes(needed_bytes)
    }

    /// Pre-admits bucket-table capacity for `live_len` without clearing active state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// the replacement peak of the presized containers.
    fn ensure_borrowed_table_capacity(&mut self, live_len: usize) -> DataFusionResult<()> {
        let est_buckets = live_len.min(1_024);
        let arena = self.arena_backing_bytes();
        self.table.grow_to(est_buckets, est_buckets, arena)
    }

    /// Pre-admits initial bucket-table capacity for a zero-copy borrowed chunk.
    fn prepare_for_borrowed_chunk(&mut self, live_len: usize) -> DataFusionResult<()> {
        self.table.clear_buckets_only();
        self.carried.clear();
        self.prefix_buf.clear();
        self.ensure_borrowed_table_capacity(live_len)
    }

    /// Pre-admits initial per-chunk capacity before evaluating live codes.
    fn prepare_for_chunk(&mut self, live_len: usize) -> DataFusionResult<()> {
        self.prepare_for_borrowed_chunk(live_len)?;
        let need_spans = 1_024_usize.saturating_sub(self.spans.capacity());
        let need_keep = 1_024_usize.saturating_sub(self.keep.capacity());
        let extra = need_spans
            .saturating_mul(size_of::<Option<(usize, usize)>>())
            .saturating_add(need_keep.saturating_mul(size_of::<bool>()));
        if extra > 0 {
            self.table
                .ensure_reserved_bytes(self.backing_bytes().saturating_add(extra))?;
            if self.spans.capacity() < 1_024 {
                self.spans.reserve(1_024 - self.spans.len());
            }
            if self.keep.capacity() < 1_024 {
                self.keep.reserve(1_024 - self.keep.len());
            }
        }
        Ok(())
    }

    /// Ensures `arena` can append `add_bytes` under coarse reservation governance.
    fn reserve_arena_extra(&mut self, add_bytes: usize) -> DataFusionResult<()> {
        let needed_len = self.arena.len().saturating_add(add_bytes);
        if needed_len <= self.arena.capacity() {
            return Ok(());
        }
        let next_cap = needed_len
            .max(self.arena.capacity().saturating_mul(2))
            .max(4_096);
        let delta = next_cap.saturating_sub(self.arena.capacity());
        self.ensure_reserved_bytes(self.backing_bytes().saturating_add(delta))?;
        self.arena.reserve(next_cap - self.arena.len());
        Ok(())
    }

    /// Clears bucket and arena lengths while retaining backing allocations.
    fn clear_for_next_chunk(&mut self) {
        self.table.clear_buckets_only();
        self.arena.clear();
        self.spans.clear();
        self.keep.clear();
        self.tmp_buf.clear();
        self.prefix_buf.clear();
        self.carried.clear();
    }

    /// Releases all backing buffers and returns reserved pool bytes to zero.
    fn release_all(&mut self) {
        self.table.fp_map = FpMap::default();
        self.table.buckets = Vec::new();
        self.table.bucket_bytes = Vec::new();
        self.arena = Vec::new();
        self.spans = Vec::new();
        self.keep = Vec::new();
        self.tmp_buf = Vec::new();
        self.prefix_buf = Vec::new();
        self.carried.release();
        let _ = self.table.group_res.sync_exact(0);
    }

    /// Starts an unresolved lazy [`CarriedDerivedAggregate`] from a cache hit of `code`
    /// whose dictionary-scope derived-image class is `class`.
    fn start_lazy_carried(&mut self, (fp, class): ([u64; 2], u32), code: u32, count: u64, code_len: u64) {
        self.carried.active = true;
        self.carried.bytes_resolved = false;
        self.carried.fp = fp;
        self.carried.rep_code = code;
        self.carried.class = class;
        self.carried.derived_bytes.clear();
        self.carried.min_orig.clear();
        self.carried.max_orig.clear();
        self.start_carried_totals(code, count, code_len);
    }

    /// Resets [`Self::carried`] totals and extrema to the single `(code, count, code_len)`.
    fn start_carried_totals(&mut self, code: u32, count: u64, code_len: u64) {
        let c = &mut self.carried;
        (c.count, c.sum_len, c.min_len, c.max_len) = (count, code_len.saturating_mul(count), code_len, code_len);
        (c.min_code, c.max_code) = (code, code);
    }

    /// Materializes `derived_bytes` and unsorted extrema on [`Self::carried`] from `rep_code`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Internal`] when `rep_code` resolves to NULL, or
    /// [`DataFusionError::ResourcesExhausted`] when arena admission fails.
    fn materialize_carried_from_rep(
        &mut self,
        (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
        ctx: &mut BorrowedDerivedCtx<'_>,
    ) -> DataFusionResult<()> {
        if self.carried.bytes_resolved {
            return Ok(());
        }
        let rep_code = self.carried.rep_code;
        with_dict_code_opt_bytes(ctx.dict_slice, rep_code, ctx.fc_scratch, |opt| {
            let Some(orig) = opt else {
                return Err(DataFusionError::Internal("cached valid code resolved to NULL during materialization".to_owned()));
            };
            let derived = extract_borrowed_derived(orig, ctx.pattern, ctx.check_tail_newline);
            let arena_bytes = self.arena_backing_bytes();
            copy_carried_bytes(&mut self.carried.derived_bytes, derived, &mut self.table, arena_bytes)?;
            if !is_sorted && has_derived && lay.has_min_same_col {
                let arena_bytes = self.arena_backing_bytes();
                copy_carried_bytes(&mut self.carried.min_orig, orig, &mut self.table, arena_bytes)?;
            }
            if !is_sorted && has_derived && lay.max_code_slot.is_some() {
                let arena_bytes = self.arena_backing_bytes();
                copy_carried_bytes(&mut self.carried.max_orig, orig, &mut self.table, arena_bytes)?;
            }
            self.carried.bytes_resolved = true;
            Ok(())
        })
    }

    /// Fuses one same-key entry directly into the currently active carried
    /// aggregate when prefix matching already confirmed byte identity.
    #[inline]
    fn fold_into_carried_matched(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        code: u32,
        count: u64,
        code_len: u64,
        orig: &[u8],
    ) -> DataFusionResult<()> {
        self.carried.bump_len(count, code_len);
        self.update_carried_extrema(shape, code, orig)
    }

    /// Updates carried MIN/MAX extrema when another contiguous code shares the
    /// same derived key image.
    #[inline]
    fn update_carried_extrema(
        &mut self,
        (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
        code: u32,
        orig: &[u8],
    ) -> DataFusionResult<()> {
        if lay.has_min_same_col {
            if is_sorted {
                self.carried.min_code = self.carried.min_code.min(code);
            } else if has_derived && orig < self.carried.min_orig.as_slice() {
                self.carried.min_code = code;
                let arena_bytes = self.arena_backing_bytes();
                copy_carried_bytes(&mut self.carried.min_orig, orig, &mut self.table, arena_bytes)?;
            }
        }
        if lay.max_code_slot.is_some() {
            if is_sorted {
                self.carried.max_code = self.carried.max_code.max(code);
            } else if has_derived && orig > self.carried.max_orig.as_slice() {
                self.carried.max_code = code;
                let arena_bytes = self.arena_backing_bytes();
                copy_carried_bytes(&mut self.carried.max_orig, orig, &mut self.table, arena_bytes)?;
            }
        }
        Ok(())
    }

    /// Folds `(code, count, code_len)` from a cache hit of derived-image class `class`
    /// without reading original dictionary bytes: a same-class adjacent code folds from
    /// the stored values, and bytes are read only for exact fingerprint-collision
    /// confirmation (a different class) or unsorted exact MIN/MAX selection.
    fn fold_or_carry_cached(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        (code, count, code_len): (u32, u64, u64),
        (fp, class): ([u64; 2], u32),
        ctx: &mut BorrowedDerivedCtx<'_>,
    ) -> DataFusionResult<()> {
        if self.carried.active && self.carried.fp == fp {
            let same_class = self.carried.class == class;
            if self.carried.rep_code == code {
                self.carried.bump_len(count, code_len);
                return Ok(());
            }
            if same_class && !needs_orig_extrema(shape) {
                self.carried.bump_len(count, code_len);
                return self.update_carried_extrema(shape, code, &[]);
            }
            self.materialize_carried_from_rep(shape, ctx)?;
            let matched = with_dict_code_opt_bytes(ctx.dict_slice, code, ctx.fc_scratch, |opt| {
                let Some(orig) = opt else {
                    return Err(DataFusionError::Internal("cached valid code resolved to NULL".to_owned()));
                };
                if same_class
                    || self.carried.derived_bytes.as_slice()
                        == extract_borrowed_derived(orig, ctx.pattern, ctx.check_tail_newline)
                {
                    self.carried.bump_len(count, code_len);
                    self.update_carried_extrema(shape, code, orig)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            })?;
            if matched {
                return Ok(());
            }
        }
        self.flush_carried_derived_with_ctx(shape, Some(ctx))?;
        self.start_lazy_carried((fp, class), code, count, code_len);
        Ok(())
    }

    /// Folds `(code, count, code_len)` into the carried contiguous aggregate if
    /// `fp` and exact `derived_bytes` match, flushing the previous aggregate to
    /// [`Self::table`] first when they differ.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if buffer or bucket
    /// reservation admission fails.
    #[cfg(test)]
    fn fold_or_carry_derived(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        row_info: (u32, u64, u64),
        fp: [u64; 2],
        orig: &[u8],
        derived_bytes: &[u8],
    ) -> DataFusionResult<()> {
        self.fold_or_carry_derived_with_ctx(shape, row_info, fp, orig, derived_bytes, None)
    }

    /// Folds `(code, count, code_len)` with already-resolved `orig`/`derived_bytes`,
    /// lazily materializing any existing unresolved [`Self::carried`] / [`Self::table`]
    /// entries via `ctx` only on multi-code collision or unsorted MIN/MAX resolution.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Internal`] when lazy materialization lacks `ctx`, or
    /// [`DataFusionError::ResourcesExhausted`] when bucket or arena admission fails.
    fn fold_or_carry_derived_with_ctx(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        (code, count, code_len): (u32, u64, u64),
        fp: [u64; 2],
        orig: &[u8],
        derived_bytes: &[u8],
        mut ctx: Option<&mut BorrowedDerivedCtx<'_>>,
    ) -> DataFusionResult<()> {
        if self.carried.active && self.carried.fp == fp {
            if !self.carried.bytes_resolved {
                if self.carried.rep_code == code {
                    self.carried.bump_len(count, code_len);
                    return Ok(());
                }
                let c = ctx.as_deref_mut().ok_or_else(|| DataFusionError::Internal("missing context for lazy carried materialization".to_owned()))?;
                self.materialize_carried_from_rep(shape, c)?;
            }
            if self.carried.derived_bytes.as_slice() == derived_bytes {
                return self.fold_into_carried_matched(shape, code, count, code_len, orig);
            }
        }
        self.flush_carried_derived_with_ctx(shape, ctx)?;
        let (lay, is_sorted, has_derived) = shape;
        let arena_bytes = self.arena_backing_bytes();
        copy_carried_bytes(&mut self.carried.derived_bytes, derived_bytes, &mut self.table, arena_bytes)?;
        if !is_sorted && has_derived && lay.has_min_same_col {
            let arena_bytes = self.arena_backing_bytes();
            copy_carried_bytes(&mut self.carried.min_orig, orig, &mut self.table, arena_bytes)?;
        }
        if !is_sorted && has_derived && lay.max_code_slot.is_some() {
            let arena_bytes = self.arena_backing_bytes();
            copy_carried_bytes(&mut self.carried.max_orig, orig, &mut self.table, arena_bytes)?;
        }
        self.carried.fp = fp;
        self.carried.rep_code = code;
        self.carried.class = code;
        self.carried.bytes_resolved = true;
        self.start_carried_totals(code, count, code_len);
        self.carried.active = true;
        Ok(())
    }

    /// Flushes any active [`CarriedDerivedAggregate`] into [`Self::table`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if bucket or arena
    /// reservation admission fails.
    #[cfg(test)]
    fn flush_carried_derived(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
    ) -> DataFusionResult<()> {
        self.flush_carried_derived_with_ctx(shape, None)
    }

    /// Flushes any active [`CarriedDerivedAggregate`] into [`Self::table`],
    /// preserving lazy byte deferral until a fingerprint collision or second
    /// distinct code requires resolving original dictionary bytes.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Internal`] when lazy materialization lacks `ctx`, or
    /// [`DataFusionError::ResourcesExhausted`] when bucket or arena admission fails.
    fn flush_carried_derived_with_ctx(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        mut ctx: Option<&mut BorrowedDerivedCtx<'_>>,
    ) -> DataFusionResult<()> {
        if !self.carried.active {
            return Ok(());
        }
        self.carried.active = false;
        let existing_head = self.table.fp_map.get(&Fp128Key(self.carried.fp)).copied();
        if existing_head.is_none() && !self.carried.bytes_resolved {
            let arena_bytes = self.arena_backing_bytes();
            return insert_lazy_derived_bucket(
                &mut self.table,
                arena_bytes,
                self.carried.fp,
                (self.carried.rep_code, self.carried.class, self.carried.min_code, self.carried.max_code),
                (self.carried.count, self.carried.sum_len, self.carried.min_len, self.carried.max_len),
            );
        }
        if let Some(head_idx) = existing_head
            && try_merge_carried_same_image(&mut self.table, head_idx, shape, &self.carried)
        {
            return Ok(());
        }
        if !self.carried.bytes_resolved {
            let c = ctx.as_deref_mut().ok_or_else(|| DataFusionError::Internal("missing context for lazy carried materialization".to_owned()))?;
            self.materialize_carried_from_rep(shape, c)?;
        }
        let arena_bytes = self.arena_backing_bytes();
        if let Some(head_idx) = existing_head
            && merge_resolved_carried_into_chain(&mut self.table, arena_bytes, head_idx, shape, &self.carried, ctx)?
        {
            return Ok(());
        }
        let (_, _, has_derived) = shape;
        let min_orig = if has_derived {
            self.carried.min_orig.as_slice()
        } else {
            self.carried.derived_bytes.as_slice()
        };
        let max_orig = if has_derived {
            self.carried.max_orig.as_slice()
        } else {
            self.carried.derived_bytes.as_slice()
        };
        insert_new_derived_bucket(
            &mut self.table,
            arena_bytes,
            shape,
            DerivedAggregateArgs {
                fp: self.carried.fp,
                derived_bytes: self.carried.derived_bytes.as_slice(),
                count: self.carried.count,
                sum_len: self.carried.sum_len,
                min_len: self.carried.min_len,
                max_len: self.carried.max_len,
                min_code: self.carried.min_code,
                min_orig,
                max_code: self.carried.max_code,
                max_orig,
                rep_code: self.carried.rep_code,
                class: self.carried.class,
            },
            existing_head.unwrap_or(u32::MAX),
        )
    }
}

/// Returns `true` when `expr` references `Column(col_name)`.
fn is_named_col_expr(expr: &Arc<dyn PhysicalExpr>, col_name: &str) -> bool {
    (expr.as_ref() as &dyn std::any::Any)
        .downcast_ref::<datafusion::physical_expr::expressions::Column>()
        .is_some_and(|c| c.name() == col_name)
}

/// Returns `true` when `expr` is a non-null empty string/binary literal.
fn is_empty_str_lit(expr: &Arc<dyn PhysicalExpr>) -> bool {
    let Some(lit) = (expr.as_ref() as &dyn std::any::Any)
        .downcast_ref::<datafusion::physical_expr::expressions::Literal>()
    else {
        return false;
    };
    match lit.value() {
        datafusion::scalar::ScalarValue::Utf8(Some(s))
        | datafusion::scalar::ScalarValue::LargeUtf8(Some(s))
        | datafusion::scalar::ScalarValue::Utf8View(Some(s)) => s.is_empty(),
        datafusion::scalar::ScalarValue::Binary(Some(b))
        | datafusion::scalar::ScalarValue::LargeBinary(Some(b))
        | datafusion::scalar::ScalarValue::BinaryView(Some(b)) => b.is_empty(),
        _ => false,
    }
}

/// Classifies simple single-column predicates once before hot code loops to
/// avoid repeated `Any::downcast_ref` tree walks per dictionary code.
fn classify_inline_str_pred(pred: &Arc<dyn PhysicalExpr>, col_name: &str) -> Option<InlineStrPredFast> {
    use std::any::Any;

    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, IsNotNullExpr, IsNullExpr};

    if let Some(is_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>()
        && is_named_col_expr(is_null.arg(), col_name)
    {
        return Some(InlineStrPredFast::Null);
    }
    if let Some(is_not_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>()
        && is_named_col_expr(is_not_null.arg(), col_name)
    {
        return Some(InlineStrPredFast::NotNull);
    }
    if let Some(bin) = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        let matches_empty = (is_named_col_expr(bin.left(), col_name) && is_empty_str_lit(bin.right()))
            || (is_named_col_expr(bin.right(), col_name) && is_empty_str_lit(bin.left()));
        if matches_empty {
            return match bin.op() {
                Operator::Eq => Some(InlineStrPredFast::Empty),
                Operator::NotEq => Some(InlineStrPredFast::NonEmpty),
                _ => None,
            };
        }
    }
    None
}

/// Three-valued SQL boolean returned by [`eval_inline_str_pred_sql_value`].
#[derive(Clone, Copy)]
enum InlineSqlBool {
    True,
    False,
    Unknown,
}

impl InlineSqlBool {
    const fn from_bool(v: bool) -> Self {
        if v { Self::True } else { Self::False }
    }
}

/// Evaluates simple single-column emptiness/nullability predicates under SQL
/// three-valued logic, returning `None` if `pred` uses an unsupported operator.
fn eval_inline_str_pred_sql_value(
    pred: &Arc<dyn PhysicalExpr>,
    col_name: &str,
    entry: Option<&[u8]>,
) -> Option<InlineSqlBool> {
    use std::any::Any;

    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, IsNotNullExpr, IsNullExpr, NotExpr};

    if let Some(is_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>()
        && is_named_col_expr(is_null.arg(), col_name)
    {
        return Some(InlineSqlBool::from_bool(entry.is_none()));
    }
    if let Some(is_not_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>()
        && is_named_col_expr(is_not_null.arg(), col_name)
    {
        return Some(InlineSqlBool::from_bool(entry.is_some()));
    }
    if let Some(not) = (pred.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return eval_inline_str_pred_sql_value(not.arg(), col_name, entry).map(|v| match v {
            InlineSqlBool::True => InlineSqlBool::False,
            InlineSqlBool::False => InlineSqlBool::True,
            InlineSqlBool::Unknown => InlineSqlBool::Unknown,
        });
    }
    if let Some(bin) = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And => {
                let l = eval_inline_str_pred_sql_value(bin.left(), col_name, entry)?;
                let r = eval_inline_str_pred_sql_value(bin.right(), col_name, entry)?;
                return Some(match (l, r) {
                    (InlineSqlBool::False, _) | (_, InlineSqlBool::False) => InlineSqlBool::False,
                    (InlineSqlBool::True, InlineSqlBool::True) => InlineSqlBool::True,
                    _ => InlineSqlBool::Unknown,
                });
            }
            Operator::Or => {
                let l = eval_inline_str_pred_sql_value(bin.left(), col_name, entry)?;
                let r = eval_inline_str_pred_sql_value(bin.right(), col_name, entry)?;
                return Some(match (l, r) {
                    (InlineSqlBool::True, _) | (_, InlineSqlBool::True) => InlineSqlBool::True,
                    (InlineSqlBool::False, InlineSqlBool::False) => InlineSqlBool::False,
                    _ => InlineSqlBool::Unknown,
                });
            }
            Operator::Eq
                if (is_named_col_expr(bin.left(), col_name) && is_empty_str_lit(bin.right()))
                    || (is_named_col_expr(bin.right(), col_name) && is_empty_str_lit(bin.left())) =>
            {
                return Some(entry.map_or(InlineSqlBool::Unknown, |b| {
                    InlineSqlBool::from_bool(b.is_empty())
                }));
            }
            Operator::NotEq
                if (is_named_col_expr(bin.left(), col_name) && is_empty_str_lit(bin.right()))
                    || (is_named_col_expr(bin.right(), col_name) && is_empty_str_lit(bin.left())) =>
            {
                return Some(entry.map_or(InlineSqlBool::Unknown, |b| {
                    InlineSqlBool::from_bool(!b.is_empty())
                }));
            }
            _ => {}
        }
    }
    None
}

/// Evaluates simple single-column emptiness/nullability predicates directly on
/// `entry` bytes without building Arrow arrays, collapsing SQL `NULL` to
/// `false` per `WHERE` semantics and returning `None` if unsupported.
fn eval_inline_str_pred_value(
    pred: &Arc<dyn PhysicalExpr>,
    col_name: &str,
    entry: Option<&[u8]>,
) -> Option<bool> {
    eval_inline_str_pred_sql_value(pred, col_name, entry)
        .map(|sql| matches!(sql, InlineSqlBool::True))
}

/// Folds one surviving `(code, count, code_len)` with borrowed `orig` and
/// `derived_bytes` directly into `table` without upfront arena copies, preserving exact
/// byte collision checking.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if [`CountWalkBucketTable`]
/// memory admission is refused.
fn fold_derived_bucket(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    (code, count, code_len): (u32, u64, u64),
    orig: &[u8],
    derived_bytes: &[u8],
) -> DataFusionResult<()> {
    use crate::storage::dictionary::key::fp128_bytes;

    fold_derived_aggregate_with_fp(
        table,
        arena_bytes,
        (lay, is_sorted, has_derived),
        DerivedAggregateArgs {
            fp: fp128_bytes(derived_bytes),
            derived_bytes,
            count,
            sum_len: code_len.saturating_mul(count),
            min_len: code_len,
            max_len: code_len,
            min_code: code,
            min_orig: orig,
            max_code: code,
            max_orig: orig,
            rep_code: code,
            class: code,
        },
    )
}

/// Folds one pre-aggregated [`DerivedAggregateArgs`] into `table`, checking
/// exact `derived_bytes` equality on fingerprint match.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when bucket or arena admission fails.
fn fold_derived_aggregate_with_fp(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    agg: DerivedAggregateArgs<'_>,
) -> DataFusionResult<()> {
    let existing_head = table.fp_map.get(&Fp128Key(agg.fp)).copied();
    if let Some(head_idx) = existing_head {
        let mut cur = head_idx;
        loop {
            let b = table.buckets[cur as usize];
            if b.bytes_resolved {
                let lo = b.key_off as usize;
                let hi = lo + b.key_len as usize;
                if &table.bucket_bytes[lo..hi] == agg.derived_bytes {
                    let slot = &mut table.buckets[cur as usize];
                    slot.count = slot.count.saturating_add(agg.count);
                    slot.sum_len = slot.sum_len.saturating_add(agg.sum_len);
                    slot.min_len = slot.min_len.min(agg.min_len);
                    slot.max_len = slot.max_len.max(agg.max_len);
                    if lay.has_min_same_col {
                        table.update_bucket_min(cur as usize, (is_sorted, has_derived), agg.min_code, agg.min_orig, arena_bytes)?;
                    }
                    if lay.max_code_slot.is_some() {
                        table.update_bucket_max(cur as usize, (is_sorted, has_derived), agg.max_code, agg.max_orig, arena_bytes)?;
                    }
                    return Ok(());
                }
            }
            if b.next_in_chain == u32::MAX {
                break;
            }
            cur = b.next_in_chain;
        }
    }
    insert_new_derived_bucket(table, arena_bytes, (lay, is_sorted, has_derived), agg, existing_head.unwrap_or(u32::MAX))
}

/// Inserts an unresolved lazy [`DerivedBucketSlot`] of derived-image `class` into
/// `table` when `fp` has not been seen in `table` yet, avoiding `bucket_bytes` copies
/// for singletons. `min_code`/`max_code` differ from `rep_code` only when no byte
/// extrema are tracked.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when bucket admission fails, or
/// [`DataFusionError::Execution`] when the bucket index exceeds `u32`.
fn insert_lazy_derived_bucket(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    fp: [u64; 2],
    (rep_code, class, min_code, max_code): (u32, u32, u32, u32),
    (count, sum_len, min_len, max_len): (u64, u64, u64, u64),
) -> DataFusionResult<()> {
    table.reserve_new_bucket_slot(arena_bytes)?;
    let new_idx = u32::try_from(table.buckets.len()).map_err(|_| {
        DataFusionError::Execution("CountWalk bucket index exceeds u32".to_owned())
    })?;
    table.buckets.push(DerivedBucketSlot {
        fp,
        key_off: 0,
        key_len: 0,
        count,
        sum_len,
        min_len,
        max_len,
        min_code,
        max_code,
        min_off: 0,
        min_len_bytes: 0,
        min_cap: 0,
        max_off: 0,
        max_len_bytes: 0,
        max_cap: 0,
        rep_code,
        class,
        bytes_resolved: false,
        next_in_chain: u32::MAX,
    });
    table.fp_map.insert(Fp128Key(fp), new_idx);
    Ok(())
}

/// Merges `carried` into a chained bucket proven to share its derived image without
/// revisiting original bytes: an unresolved run sharing the bucket's exact `rep_code`,
/// or any run of the same dictionary-scope class when no byte extrema are needed.
/// Sorted dictionaries merge code-order extrema (a lazy run never needs byte extrema).
fn try_merge_carried_same_image(
    table: &mut CountWalkBucketTable,
    head_idx: u32,
    shape: (&EngineCountWalkLayout, bool, bool),
    carried: &CarriedDerivedAggregate,
) -> bool {
    let (is_sorted, class_merge) = (shape.1, !needs_orig_extrema(shape));
    let mut cur = head_idx;
    loop {
        let b = table.buckets[cur as usize];
        if (!carried.bytes_resolved && b.rep_code == carried.rep_code) || (class_merge && b.class == carried.class) {
            let slot = &mut table.buckets[cur as usize];
            slot.count = slot.count.saturating_add(carried.count);
            slot.sum_len = slot.sum_len.saturating_add(carried.sum_len);
            slot.min_len = slot.min_len.min(carried.min_len);
            slot.max_len = slot.max_len.max(carried.max_len);
            if is_sorted {
                (slot.min_code, slot.max_code) = (slot.min_code.min(carried.min_code), slot.max_code.max(carried.max_code));
            }
            return true;
        }
        if b.next_in_chain == u32::MAX {
            return false;
        }
        cur = b.next_in_chain;
    }
}

/// Materializes `derived_bytes` and unsorted extrema for lazy bucket `idx` from
/// its `rep_code` when a second code with matching `fp` arrives.
fn materialize_bucket_from_rep(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    idx: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    ctx: &mut BorrowedDerivedCtx<'_>,
) -> DataFusionResult<()> {
    if table.buckets[idx].bytes_resolved {
        return Ok(());
    }
    let rep_code = table.buckets[idx].rep_code;
    with_dict_code_opt_bytes(ctx.dict_slice, rep_code, ctx.fc_scratch, |opt| {
        let Some(orig) = opt else {
            return Err(DataFusionError::Internal("lazy bucket rep_code resolved to NULL".to_owned()));
        };
        let derived = extract_borrowed_derived(orig, ctx.pattern, ctx.check_tail_newline);
        let (key_off, key_len) = table.push_bucket_bytes(derived, arena_bytes)?;
        let (min_off, min_len_bytes) = if !is_sorted && has_derived && lay.has_min_same_col {
            table.push_bucket_bytes(orig, arena_bytes)?
        } else {
            (0, 0)
        };
        let (max_off, max_len_bytes) = if !is_sorted && has_derived && lay.max_code_slot.is_some() {
            table.push_bucket_bytes(orig, arena_bytes)?
        } else {
            (0, 0)
        };
        let slot = &mut table.buckets[idx];
        slot.key_off = key_off;
        slot.key_len = key_len;
        slot.min_off = min_off;
        slot.min_len_bytes = min_len_bytes;
        slot.min_cap = min_len_bytes;
        slot.max_off = max_off;
        slot.max_len_bytes = max_len_bytes;
        slot.max_cap = max_len_bytes;
        slot.bytes_resolved = true;
        Ok(())
    })
}

/// Walks a fingerprint collision chain in `table`, lazily materializing any
/// unresolved bucket along the chain and merging `carried` on exact `derived_bytes` match.
///
/// # Errors
/// Returns [`DataFusionError::Internal`] when lazy materialization lacks `ctx`, or
/// [`DataFusionError::ResourcesExhausted`] when arena admission fails.
fn merge_resolved_carried_into_chain(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    head_idx: u32,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    carried: &CarriedDerivedAggregate,
    mut ctx: Option<&mut BorrowedDerivedCtx<'_>>,
) -> DataFusionResult<bool> {
    let mut cur = head_idx;
    loop {
        if !table.buckets[cur as usize].bytes_resolved {
            let c = ctx.as_deref_mut().ok_or_else(|| DataFusionError::Internal("missing context for lazy bucket materialization".to_owned()))?;
            materialize_bucket_from_rep(table, arena_bytes, cur as usize, (lay, is_sorted, has_derived), c)?;
        }
        let b = table.buckets[cur as usize];
        let lo = b.key_off as usize;
        let hi = lo + b.key_len as usize;
        if &table.bucket_bytes[lo..hi] == carried.derived_bytes.as_slice() {
            let slot = &mut table.buckets[cur as usize];
            slot.count = slot.count.saturating_add(carried.count);
            slot.sum_len = slot.sum_len.saturating_add(carried.sum_len);
            slot.min_len = slot.min_len.min(carried.min_len);
            slot.max_len = slot.max_len.max(carried.max_len);
            if lay.has_min_same_col {
                let min_orig = if has_derived {
                    carried.min_orig.as_slice()
                } else {
                    carried.derived_bytes.as_slice()
                };
                table.update_bucket_min(cur as usize, (is_sorted, has_derived), carried.min_code, min_orig, arena_bytes)?;
            }
            if lay.max_code_slot.is_some() {
                let max_orig = if has_derived {
                    carried.max_orig.as_slice()
                } else {
                    carried.derived_bytes.as_slice()
                };
                table.update_bucket_max(cur as usize, (is_sorted, has_derived), carried.max_code, max_orig, arena_bytes)?;
            }
            return Ok(true);
        }
        if b.next_in_chain == u32::MAX {
            return Ok(false);
        }
        cur = b.next_in_chain;
    }
}

/// Inserts a new [`DerivedBucketSlot`] into `table`.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when bucket or arena admission fails.
fn insert_new_derived_bucket(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    agg: DerivedAggregateArgs<'_>,
    next_in_chain: u32,
) -> DataFusionResult<()> {
    table.reserve_new_bucket_slot(arena_bytes)?;
    let (key_off, key_len) = table.push_bucket_bytes(agg.derived_bytes, arena_bytes)?;
    let track_min = has_derived && lay.has_min_same_col && !is_sorted;
    let track_max = has_derived && lay.max_code_slot.is_some() && !is_sorted;
    let (min_off, min_len_bytes) = if track_min {
        table.push_bucket_bytes(agg.min_orig, arena_bytes)?
    } else {
        (0, 0)
    };
    let (max_off, max_len_bytes) = if track_max {
        table.push_bucket_bytes(agg.max_orig, arena_bytes)?
    } else {
        (0, 0)
    };
    let new_idx = u32::try_from(table.buckets.len()).map_err(|_| {
        DataFusionError::Execution("CountWalk bucket index exceeds u32".to_owned())
    })?;
    table.buckets.push(DerivedBucketSlot {
        fp: agg.fp,
        key_off,
        key_len,
        count: agg.count,
        sum_len: agg.sum_len,
        min_len: agg.min_len,
        max_len: agg.max_len,
        min_code: agg.min_code,
        max_code: agg.max_code,
        min_off,
        min_len_bytes,
        min_cap: min_len_bytes,
        max_off,
        max_len_bytes,
        max_cap: max_len_bytes,
        rep_code: agg.rep_code,
        class: agg.class,
        bytes_resolved: true,
        next_in_chain,
    });
    table.fp_map.insert(Fp128Key(agg.fp), new_idx);
    Ok(())
}

/// Folds one surviving `(code, count, code_len)` with original bytes in
/// `scratch.arena[orig_lo..orig_hi]` and derived bytes either in
/// `scratch.arena[d_lo..d_hi]` (`Some`) or `scratch.tmp_buf` (`None`).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if [`CountWalkChunkScratch`]
/// memory admission is refused.
fn fold_arena_derived_bucket(
    scratch: &mut CountWalkChunkScratch,
    shape: (&EngineCountWalkLayout, bool, bool),
    row_info: (u32, u64, u64),
    (orig_lo, orig_hi): (usize, usize),
    derived_span: Option<(usize, usize)>,
) -> DataFusionResult<()> {
    let arena_bytes = scratch.arena_backing_bytes();
    let orig = &scratch.arena[orig_lo..orig_hi];
    let derived_bytes = match derived_span {
        Some((d_lo, d_hi)) => &scratch.arena[d_lo..d_hi],
        None => scratch.tmp_buf.as_slice(),
    };
    fold_derived_bucket(&mut scratch.table, arena_bytes, shape, row_info, orig, derived_bytes)
}

/// Writes one folded derived-key record into `T1`.
///
/// # Errors
///
/// Propagates `T1` spill errors.
fn write_derived_bucket_record(
    lay: &EngineCountWalkLayout,
    part_id: u32,
    fp: [u64; 2],
    (count, sum_len, min_len, max_len): (u64, u64, u64, u64),
    (min_code, max_code): (u32, u32),
    slice: &mut [u64],
    (t1, store): (
        &mut crate::oracle::engine::t1::T1<'_>,
        &mut impl crate::oracle::engine::t1::BlockSink,
    ),
) -> DataFusionResult<()> {
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::{open_record_keys, set_record_valid};

    let keys = [fp[0], fp[1], u64::from(part_id)];
    open_record_keys(&lay.desc, slice, &keys[..lay.desc.key_words]);
    let mut put = |slot: usize, val: u64| {
        slice[lay.desc.slots[slot].offset] = val;
        set_record_valid(&lay.desc, slice, slot);
    };
    put(lay.count_slot, count);
    if let Some(s) = lay.sum_len_slot {
        put(s, sum_len);
    }
    if let Some(s) = lay.min_len_slot {
        put(s, min_len);
    }
    if let Some(s) = lay.max_len_slot {
        put(s, max_len);
    }
    put(lay.min_code_slot, CodeRepresentative::new(part_id, min_code).word());
    if let Some(s) = lay.max_code_slot {
        put(s, CodeRepresentative::new(part_id, max_code).word());
    }
    t1.push(slice, store)
}

/// Flushes all folded bucket slots from `scratch.table` into `T1` while
/// leaving any active carried derived run intact.
fn flush_derived_buckets_keep_carried(
    lay: &EngineCountWalkLayout,
    part_id: u32,
    scratch: &mut CountWalkChunkScratch,
    (t1, store): (
        &mut crate::oracle::engine::t1::T1<'_>,
        &mut impl crate::oracle::engine::t1::BlockSink,
    ),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let (mut rec, rw) = ([0_u64; 16], lay.desc.words);
    for (pushed, b) in scratch.table.buckets.iter().enumerate() {
        if pushed > 0 && pushed.trailing_zeros() >= 10 {
            check_cw_cancel(cancel)?;
        }
        write_derived_bucket_record(
            lay,
            part_id,
            b.fp,
            (b.count, b.sum_len, b.min_len, b.max_len),
            (b.min_code, b.max_code),
            &mut rec[..rw],
            (t1, store),
        )?;
    }
    scratch.table.clear_buckets_only();
    Ok(())
}

/// Flushes all folded bucket slots from `scratch` into `T1` and clears
/// `scratch` while retaining backing allocations.
///
/// # Errors
///
/// Propagates cancellation or `T1` spill errors.
fn flush_derived_buckets(
    lay: &EngineCountWalkLayout,
    part_id: u32,
    scratch: &mut CountWalkChunkScratch,
    (t1, store): (
        &mut crate::oracle::engine::t1::T1<'_>,
        &mut impl crate::oracle::engine::t1::BlockSink,
    ),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    flush_derived_buckets_keep_carried(lay, part_id, scratch, (t1, store), cancel)?;
    scratch.clear_for_next_chunk();
    Ok(())
}

/// Hard 16 MiB memory ceiling governing [`DerivedDictCodeCache`].
const MAX_DERIVED_DICT_CACHE_BYTES: usize = 16 << 20;

/// Code-keyed prepared entries holding only codes that were live in some drain.
type PreparedCodeMap = HashMap<u32, DerivedCodeCacheEntry, std::hash::BuildHasherDefault<CodeMixHasher>>;

/// Floor of [`PreparedDictCodes::sparse_cap_bytes`], so small dictionaries still prepare
/// their live codes before the reuse that justifies promotion is observed.
const MIN_SPARSE_CAP_BYTES: usize = 64 << 10;

/// Dictionary-scoped prepared mapping: entries for live codes only (never a dense
/// table for a sparsely touched dictionary), promoted to one dense per-code array once
/// observed reuse over meaningful distinct-code coverage justifies `dict_len` entries,
/// plus each fingerprint's canonical class so runs of one image merge without byte
/// confirmation. A refused admission freezes the mapping lookup-only for good.
#[derive(Default)]
struct PreparedDictCodes {
    /// Prepared entries of live codes while not promoted; bounded by
    /// [`Self::sparse_cap_bytes`] together with [`Self::classes`].
    sparse: PreparedCodeMap,
    /// Promoted dense entries indexed by code (`dict_len` long); empty while sparse.
    dense: Vec<DerivedCodeCacheEntry>,
    /// Canonical derived-image class of each fingerprint prepared so far.
    classes: FpMap,
    /// Code count of the dictionary, refreshed on every activation; sizes the sparse cap.
    dict_len: usize,
    /// Set once an admission is refused; the mapping then only serves lookups: no
    /// sparse, class, or dense writes and no promotion.
    frozen: bool,
    /// Prepared-entry hits observed since caching began; drives promotion.
    hits: u64,
}

impl PreparedDictCodes {
    /// Test hook looking up `code`'s prepared entry in the dense array once promoted, else the map.
    #[cfg(test)]
    fn get(&self, code: u32) -> Option<DerivedCodeCacheEntry> {
        let slot = if self.dense.is_empty() { *self.sparse.get(&code)? } else { *self.dense.get(code as usize)? };
        (slot.predicate_pass != 0).then_some(slot)
    }

    /// Returns the allocated bytes of the sparse entries and classes.
    fn map_bytes(&self) -> usize {
        hash_map_cap_bytes(&self.sparse).saturating_add(hash_map_cap_bytes(&self.classes))
    }

    /// Returns the allocated bytes of entries, classes, and the promoted array.
    fn backing_bytes(&self) -> usize {
        self.map_bytes().saturating_add(self.dense.capacity().saturating_mul(size_of::<DerivedCodeCacheEntry>()))
    }

    /// Returns the bytes the dense array of every code would take.
    fn dense_bytes(&self) -> usize {
        self.dict_len.saturating_mul(size_of::<DerivedCodeCacheEntry>())
    }

    /// Returns the retained-byte bound of the sparse entries and classes: a quarter of the
    /// dense array (at least [`MIN_SPARSE_CAP_BYTES`]), so one-touch codes of a large
    /// dictionary never cost more than a fraction of what promotion would.
    fn sparse_cap_bytes(&self) -> usize {
        (self.dense_bytes() / 4).max(MIN_SPARSE_CAP_BYTES)
    }

    /// Returns `true` when one more entry in `map` (a map of `self`) stays within
    /// [`Self::sparse_cap_bytes`]; a full map counts its grown table in place of the old one.
    fn sparse_fits<K, V, S>(&self, map: &HashMap<K, V, S>) -> bool {
        let grown = map_slot_growth(map).map_or(0, |g| g.saturating_sub(hash_map_cap_bytes(map)));
        self.map_bytes().saturating_add(grown) <= self.sparse_cap_bytes()
    }

    /// Records `code`'s prepared `entry` unless frozen. Past the sparse cap the code stays
    /// unprepared (promotion remains possible); a refused admission freezes the mapping.
    #[inline]
    fn insert(&mut self, code: u32, entry: DerivedCodeCacheEntry, budget: &mut DerivedCacheBudget, inactive: &mut HashMap<DictCacheKey, Self>) {
        if self.frozen {
            return;
        }
        if let Some(slot) = self.dense.get_mut(code as usize) {
            *slot = entry;
        } else if self.dense.is_empty() && self.sparse_fits(&self.sparse) {
            if admit_map_slot(&mut self.sparse, budget, inactive) {
                self.sparse.insert(code, entry);
            } else {
                self.frozen = true;
            }
        }
    }

    /// Records `class` as the canonical class of fingerprint `fp` unless frozen or past the
    /// sparse cap. A refused admission freezes a sparse mapping; once promoted, a refused
    /// class growth (its rehash briefly holding the old and grown tables beside the dense
    /// array can exceed the cache ceiling) only declines this optional class, exactly as
    /// the sparse cap does, so dense entry writes continue.
    fn insert_class(&mut self, fp: [u64; 2], class: u32, budget: &mut DerivedCacheBudget, inactive: &mut HashMap<DictCacheKey, Self>) {
        if self.frozen || !self.sparse_fits(&self.classes) {
            return;
        }
        if admit_map_slot(&mut self.classes, budget, inactive) {
            self.classes.insert(Fp128Key(fp), class);
        } else if self.dense.is_empty() {
            self.frozen = true;
        }
    }

    /// Promotes the sparse entries to a dense `dict_len`-entry array once distinct-code
    /// coverage (the mapping holds an eighth of the dense bytes, reachable under the sparse
    /// cap) and observed reuse (every prepared code hit again on average, and at least
    /// `dict_len / 8` hits) justify it and `budget` admits the peak (map plus array); a
    /// refusal freezes the map lookup-only. Misses never veto: past the sparse cap they are
    /// codes the cap kept unprepared, which only the dense array can prepare. A recurring
    /// small subset of a large dictionary lacks coverage and stays sparse; one-touch codes
    /// lack reuse. A dictionary with a completed prior drain whose current drain alone holds
    /// `drain_live >= dict_len / 8` live codes is admitted dense directly, skipping sparse
    /// probes and inserts that the coverage would only outgrow. Either way the array plus
    /// its canonical classes' bound ([`Self::sparse_cap_bytes`]) must fit the cache ceiling,
    /// so class growth after promotion never meets a ceiling refusal that freezes the array
    /// unfilled; a dictionary too large for that headroom keeps sparse preparation.
    #[cold]
    fn promote_if_reused(&mut self, drain_live: usize, budget: &mut DerivedCacheBudget, inactive: &mut HashMap<DictCacheKey, Self>) {
        let (hits, dict_len) = (self.hits, self.dict_len);
        let fits = self.dense_bytes().saturating_add(self.sparse_cap_bytes()) <= MAX_DERIVED_DICT_CACHE_BYTES;
        let direct = drain_live.saturating_mul(8) >= dict_len;
        let covered = self.map_bytes().saturating_mul(8) >= self.dense_bytes();
        let reused = hits >= (self.sparse.len() as u64).max(1) && hits.saturating_mul(8) >= dict_len as u64;
        if self.frozen || !self.dense.is_empty() || !fits || !(direct || (covered && reused)) {
            return;
        }
        let mut dense = Vec::new();
        if !budget.admit(self.dense_bytes(), inactive) || dense.try_reserve_exact(dict_len).is_err() {
            self.frozen = true;
            budget.sync();
            return;
        }
        dense.resize(dict_len, DerivedCodeCacheEntry::EMPTY);
        for (&code, &entry) in &self.sparse {
            if let Some(slot) = dense.get_mut(code as usize) {
                *slot = entry;
            }
        }
        let before = self.backing_bytes();
        (self.sparse, self.dense) = (PreparedCodeMap::default(), dense);
        budget.table_bytes = budget.table_bytes.saturating_sub(before).saturating_add(self.backing_bytes());
        budget.sync();
    }
}

/// Returns the grown table bytes one more entry needs in a full `map`, `None` while it
/// has spare capacity.
fn map_slot_growth<K, V, S>(map: &HashMap<K, V, S>) -> Option<usize> {
    (map.len() >= map.capacity()).then(|| crate::resources::hashmap_bytes::hashmap_backing_bytes::<K, V>(map.capacity().saturating_add(1)))
}

/// Admits one more entry into `map`, growing a full map only after `budget` admits the
/// rehash peak (old plus grown table); returns `false`, leaving `map` unchanged, on refusal.
fn admit_map_slot<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(
    map: &mut HashMap<K, V, S>,
    budget: &mut DerivedCacheBudget,
    inactive: &mut HashMap<DictCacheKey, PreparedDictCodes>,
) -> bool {
    let Some(grown) = map_slot_growth(map) else {
        return true;
    };
    let old = hash_map_cap_bytes(map);
    if !budget.admit(grown, inactive) || map.try_reserve(1).is_err() {
        budget.sync();
        return false;
    }
    budget.table_bytes = budget.table_bytes.saturating_sub(old).saturating_add(hash_map_cap_bytes(map));
    budget.sync();
    true
}

/// Shared memory-pool accounting for [`DerivedDictCodeCache`]: bounded by the 16 MiB
/// per-worker ceiling and by half of the pool's finite limit, so optional preparation
/// never takes the headroom mandatory `T1`/BlockStore growth needs.
struct DerivedCacheBudget {
    /// Backing bytes of every retained [`PreparedDictCodes`], active or inactive.
    table_bytes: usize,
    /// Table bytes of the inactive-dictionary map itself.
    map_bytes: usize,
    res: FusedReservation,
    /// Pool charged by [`Self::res`], read for its limit and current usage on admission.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
}

impl DerivedCacheBudget {
    /// Returns the bytes currently charged to [`Self::res`].
    fn current_bytes(&self) -> usize {
        self.table_bytes.saturating_add(self.map_bytes)
    }

    /// Shrinks or grows [`Self::res`] to exactly [`Self::current_bytes`].
    fn sync(&mut self) {
        let _ = self.res.sync_exact(self.current_bytes());
    }

    /// Grows [`Self::res`] to `peak` bytes within the per-worker ceiling and the
    /// half-pool bound of [`try_grow_within_half_pool`]; `false` on refusal.
    fn try_admit(&mut self, peak: usize) -> bool {
        peak <= MAX_DERIVED_DICT_CACHE_BYTES && try_grow_within_half_pool(&mut self.res, &self.pool, peak)
    }
}

/// Grows optional `res` to `peak` bytes only while at least half of `pool`'s finite limit
/// stays unreserved; `false` on refusal. The bound is rechecked after growth, which is
/// rolled back when racing workers sharing `pool` pushed it past half, so concurrent
/// optional admissions never jointly take the headroom mandatory growth needs.
fn try_grow_within_half_pool(res: &mut FusedReservation, pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>, peak: usize) -> bool {
    let before = res.reserved();
    let half = match pool.memory_limit() { MemoryLimit::Finite(limit) => limit / 2, _ => usize::MAX };
    let over = |delta: usize| pool.reserved().saturating_add(delta) > half;
    if over(peak.saturating_sub(before)) || res.try_grow_to(peak).is_err() {
        return false;
    }
    if over(0) {
        let _ = res.sync_exact(before);
        return false;
    }
    true
}

impl DerivedCacheBudget {

    /// Admits `extra` bytes beside the current charge, evicting every inactive mapping and
    /// retrying once on refusal; `false` leaves the reservation at the current charge.
    fn admit(&mut self, extra: usize, inactive: &mut HashMap<DictCacheKey, PreparedDictCodes>) -> bool {
        let fits = |b: &mut Self| b.try_admit(b.current_bytes().saturating_add(extra));
        fits(self) || (!inactive.is_empty() && { evict_inactive_dicts(inactive, self); fits(self) })
    }
}

/// Dictionary cache key: the complete [`DictIdentity`], including
/// `VarBinView` validity and backing-buffer identity.
type DictCacheKey = DictIdentity;

/// Drops every inactive prepared mapping and releases its bytes from `budget`.
fn evict_inactive_dicts(
    inactive: &mut HashMap<DictCacheKey, PreparedDictCodes>,
    budget: &mut DerivedCacheBudget,
) {
    let freed = inactive.drain().fold(0_usize, |acc, (_, t)| acc.saturating_add(t.backing_bytes()));
    inactive.shrink_to_fit();
    budget.table_bytes = budget.table_bytes.saturating_sub(freed);
    budget.map_bytes = hash_map_cap_bytes(inactive);
    budget.sync();
}

/// Returns the physical hashbrown backing bytes of `map` (entries, per-bucket control
/// bytes, and the 16 trailing control bytes) via the shared
/// [`crate::resources::hashmap_bytes::hashmap_backing_bytes`].
pub(super) fn hash_map_cap_bytes<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    crate::resources::hashmap_bytes::hashmap_backing_bytes::<K, V>(map.capacity())
}

/// Active dictionary cache handle hoisted once per chunk to eliminate
/// per-code `HashMap` lookups on the dictionary identity key.
struct ActiveDictCacheHandle<'a> {
    /// The active dictionary's prepared mapping, read by lookahead and written on misses.
    table: &'a mut PreparedDictCodes,
    /// Shared accounting charged for every admitted growth of `table`.
    budget: &'a mut DerivedCacheBudget,
    /// Inactive mappings evicted when `budget` refuses an admission.
    inactive: &'a mut HashMap<DictCacheKey, PreparedDictCodes>,
}

/// Reservation-backed per-dictionary prepared code mappings governed under a hard
/// 16 MiB ceiling and half of a finite pool, retaining bounded streaming fallback when
/// exhausted. Mandatory BlockStore growth reclaims it through [`CacheYieldingSink`].
struct DerivedDictCodeCache {
    /// Mapping of the dictionary currently being drained, kept out of `dicts` so the
    /// steady state never hashes the identity key.
    active: Option<(DictCacheKey, PreparedDictCodes)>,
    /// Mappings of earlier dictionaries, retained for reuse until evicted on refusal.
    dicts: HashMap<DictCacheKey, PreparedDictCodes>,
    /// Accounting for `active`, `dicts`, and the `dicts` table itself.
    budget: DerivedCacheBudget,
    /// Distinct live codes of the drain in progress when its dictionary completed a prior
    /// drain, else `0` (no observed reuse); set once per drain by the worker and gating
    /// direct dense admission in [`PreparedDictCodes::promote_if_reused`].
    drain_live: usize,
    /// Governed cross-query table of the drain in progress, held by the worker
    /// only while that drain runs; when present, borrowed walks fold from it
    /// instead of `active`.
    governed: Option<Arc<crate::storage::dictionary::cache::DerivedDictTable>>,
}

impl DerivedDictCodeCache {
    /// Creates an empty cache charging `pool`.
    fn new(pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Self {
        let res = FusedReservation::new("cw_derived_dict_cache", pool);
        Self { active: None, dicts: HashMap::new(), budget: DerivedCacheBudget { table_bytes: 0, map_bytes: 0, res, pool: Arc::clone(pool) }, drain_live: 0, governed: None }
    }

    /// Parks the active mapping among the inactive ones. Growing a full inactive map admits
    /// its rehash peak (old plus grown table) beside every retained mapping, evicting the
    /// inactive mappings once on refusal, and releases the old table's charge only after
    /// the rehash succeeds; a final refusal drops the active mapping instead.
    fn stash_active(&mut self) {
        let Some((old_key, old_table)) = self.active.take() else {
            return;
        };
        let admit = |c: &mut Self| map_slot_growth(&c.dicts).is_none_or(|g| c.budget.try_admit(c.budget.current_bytes().saturating_add(g)));
        let mut admitted = admit(self);
        if !admitted && !self.dicts.is_empty() {
            evict_inactive_dicts(&mut self.dicts, &mut self.budget);
            admitted = admit(self);
        }
        if admitted && self.dicts.try_reserve(1).is_ok() {
            self.budget.map_bytes = hash_map_cap_bytes(&self.dicts);
            self.dicts.insert(old_key, old_table);
        } else {
            self.budget.table_bytes = self.budget.table_bytes.saturating_sub(old_table.backing_bytes());
        }
        self.budget.sync();
    }

    /// Activates `id_key`'s prepared mapping once per chunk with zero `HashMap` hashing
    /// on the steady-state active dictionary, promoting it to dense entries when reused
    /// or when [`Self::drain_live`] proves a repeat drain covers an eighth of the domain.
    fn activate_dict(&mut self, id_key: DictCacheKey, dict_len: usize) -> Option<ActiveDictCacheHandle<'_>> {
        if dict_len == 0 {
            return None;
        }
        if self.active.as_ref().is_none_or(|(k, _)| *k != id_key) {
            self.stash_active();
            let table = self.dicts.remove(&id_key).unwrap_or_default();
            self.active = Some((id_key, table));
        }
        let table = &mut self.active.as_mut()?.1;
        table.dict_len = dict_len;
        table.promote_if_reused(self.drain_live, &mut self.budget, &mut self.dicts);
        Some(ActiveDictCacheHandle { table, budget: &mut self.budget, inactive: &mut self.dicts })
    }

    /// Test hook returning `code`'s prepared entry of `id_key`.
    #[cfg(test)]
    fn get(&self, id_key: DictCacheKey, code: u32) -> Option<DerivedCodeCacheEntry> {
        if let Some((k, t)) = &self.active
            && *k == id_key
        {
            return t.get(code);
        }
        self.dicts.get(&id_key).and_then(|t| t.get(code))
    }

    /// Test hook inserting `entry` at code `entry.rep_code` of the active `id_key`.
    #[cfg(test)]
    fn insert(&mut self, id_key: DictCacheKey, entry: DerivedCodeCacheEntry) {
        if let Some((k, t)) = &mut self.active
            && *k == id_key
        {
            t.insert(entry.rep_code, entry, &mut self.budget, &mut self.dicts);
        }
    }

    /// Drops every prepared mapping and the governed table handle and releases the
    /// whole reservation.
    fn clear(&mut self) {
        (self.active, self.dicts, self.governed) = (None, HashMap::new(), None);
        (self.budget.table_bytes, self.budget.map_bytes) = (0, 0);
        self.budget.sync();
    }
}

impl Drop for DerivedDictCodeCache {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Worker BlockStore sink giving mandatory `T1` spill growth priority over the optional
/// derived cache: an admission refusal releases every prepared mapping and retries once,
/// which is safe because BlockStore flushes are all-or-nothing.
struct CacheYieldingSink<'s> {
    /// The worker's mandatory spill store.
    store: &'s mut crate::oracle::engine::block_store::BlockStore,
    /// The worker's optional cache, cleared to free pool budget for `store`.
    cache: &'s mut DerivedDictCodeCache,
}

impl CacheYieldingSink<'_> {
    /// Runs `op` on the store, clearing a charged cache and retrying once on refusal.
    ///
    /// # Errors
    ///
    /// Propagates `op`'s error when it is not an admission refusal, no cache bytes are
    /// reclaimable, or the retry fails.
    fn yielding<R>(&mut self, mut op: impl FnMut(&mut crate::oracle::engine::block_store::BlockStore) -> DataFusionResult<R>) -> DataFusionResult<R> {
        match op(self.store) {
            Err(e) if matches!(e.find_root(), DataFusionError::ResourcesExhausted(_)) && self.cache.budget.res.reserved() > 0 => {
                self.cache.clear();
                op(self.store)
            }
            res => res,
        }
    }
}

impl crate::oracle::engine::t1::BlockSink for CacheYieldingSink<'_> {
    /// Flushes `count` `records` of `part` to the store, yielding the cache on refusal.
    ///
    /// # Errors
    /// Propagates `BlockStore::flush_block` errors after one optional cache-reclaim retry.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        self.yielding(|s| s.flush_block(part, records, count))
    }
}

/// Records `code`'s prepared `entry` into the active mapping, if any.
#[inline]
fn cache_insert_active(active: Option<&mut ActiveDictCacheHandle<'_>>, code: u32, entry: DerivedCodeCacheEntry) {
    if let Some(h) = active {
        h.table.insert(code, entry, h.budget, h.inactive);
    }
}

/// Prepares valid `code` of derived-image `class` (the carried run's class after the fold
/// proved byte equality) into the active mapping, if any.
#[inline]
fn cache_miss_valid(active: Option<&mut ActiveDictCacheHandle<'_>>, fp: [u64; 2], (code, class): (u32, u32), code_len: u64) {
    if let Ok(orig_len_u32) = u32::try_from(code_len) {
        let entry = DerivedCodeCacheEntry { fp, orig_len_u32, rep_code: class, predicate_pass: DerivedCodeCacheEntry::STATE_VALID };
        cache_insert_active(active, code, entry);
    }
}

/// Binds a freshly started miss run to its fingerprint's canonical class, confirming
/// exact derived-byte equality against that class's code once per prepared run start,
/// so later hits fold runs and buckets of one image by class without touching bytes.
/// The first run of a fingerprint becomes its canonical class; a collision keeps its own.
///
/// # Errors
///
/// Propagates dictionary resolution or decode errors.
fn bind_canonical_class(
    carried: &mut CarriedDerivedAggregate,
    h: &mut ActiveDictCacheHandle<'_>,
    ctx: &mut BorrowedDerivedCtx<'_>,
) -> DataFusionResult<()> {
    let Some(class) = h.table.classes.get(&Fp128Key(carried.fp)).copied() else {
        h.table.insert_class(carried.fp, carried.class, h.budget, h.inactive);
        return Ok(());
    };
    if class != carried.class
        && with_dict_code_opt_bytes(ctx.dict_slice, class, ctx.fc_scratch, |opt| {
            Ok(opt.is_some_and(|o| extract_borrowed_derived(o, ctx.pattern, ctx.check_tail_newline) == carried.derived_bytes.as_slice()))
        })?
    {
        carried.class = class;
    }
    Ok(())
}

/// Process-wide count of [`BorrowedCodeWalk::fold_unprepared`] calls, so tests
/// prove a warm governed derived table leaves no code to resolve.
#[cfg(test)]
static FOLD_UNPREPARED_CALLS: AtomicU64 = AtomicU64::new(0);

/// One borrowed live-code walk of a dictionary chunk: the chunk's fixed dictionary,
/// predicate, and layout shape, the worker scratch its runs fold into, and the walk's
/// running prefix-match and source-NULL state. The caller picks the walk path
/// (dense-prepared, sparse-prepared, or unprepared) once per chunk.
struct BorrowedCodeWalk<'a> {
    /// Bucket table and carried run every code folds into.
    scratch: &'a mut CountWalkChunkScratch,
    /// Source dictionary of the chunk's codes.
    dict_slice: &'a DictValuesSlice,
    /// Whether entries may end in `\n`, which prefix extraction must honor.
    has_newline: bool,
    /// Name of the predicate's single column.
    col_name: &'a str,
    /// Inline single-column predicate evaluated on unprepared codes.
    pred: Option<&'a Arc<dyn PhysicalExpr>>,
    /// Compiled form of `pred` when it is a recognized emptiness or nullability test.
    fast_pred: Option<InlineStrPredFast>,
    /// Layout, dictionary sortedness, and derived-key presence.
    shape: (&'a EngineCountWalkLayout, bool, bool),
    /// Front-coded block resolution scratch.
    fc_scratch: &'a mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Copy buffer for front-coded entry bytes of unprepared codes.
    miss_buf: &'a mut Vec<u8>,
    /// Reservation charged for `miss_buf` growth.
    derived_res: &'a mut FusedReservation,
    /// Derived fingerprint of the previous code while its matched prefix sits in
    /// `scratch.prefix_buf`, so the next code may fold by prefix comparison alone.
    prev_prefix_fp: Option<[u64; 2]>,
    /// Rows of NULL entries seen, routed to the null group once per chunk.
    source_nulls: u64,
}

impl BorrowedCodeWalk<'_> {
    /// Folds `(code, count)` from its prepared `slot` without original bytes, which are
    /// read lazily only for exact collision confirmation or unsorted `MIN`/`MAX` selection.
    ///
    /// # Errors
    /// Propagates dictionary resolution or bucket/arena admission errors.
    #[inline]
    fn fold_prepared(&mut self, slot: DerivedCodeCacheEntry, code: u32, count: u64) -> DataFusionResult<()> {
        self.prev_prefix_fp = None;
        match slot.predicate_pass {
            DerivedCodeCacheEntry::STATE_NULL => self.source_nulls = self.source_nulls.saturating_add(count),
            DerivedCodeCacheEntry::STATE_VALID => {
                let pattern = self.shape.0.native_prefix_pattern;
                let mut ctx = BorrowedDerivedCtx { dict_slice: self.dict_slice, fc_scratch: &mut *self.fc_scratch, pattern, check_tail_newline: self.has_newline };
                let row = (code, count, u64::from(slot.orig_len_u32));
                self.scratch.fold_or_carry_cached(self.shape, row, (slot.fp, slot.rep_code), &mut ctx)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Walks `live` through a governed dictionary-wide `table`: prepared codes fold
    /// without original bytes, and unprepared (faulting) codes resolve and evaluate
    /// as today, so a fault raises its original error only because the code is live.
    ///
    /// # Errors
    /// Propagates cancellation and fold errors.
    fn walk_governed(&mut self, table: &[DerivedCodeCacheEntry], live: &[(u32, u64)], cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
        for (idx, &(code, count)) in live.iter().enumerate() {
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(cancel)?;
            }
            match table.get(code as usize) {
                Some(&slot) if slot.predicate_pass != DerivedCodeCacheEntry::STATE_UNPREPARED => self.fold_prepared(slot, code, count)?,
                _ => self.fold_unprepared(None, code, count)?,
            }
        }
        Ok(())
    }

    /// Resolves unprepared `code`'s original bytes and evaluates its predicate, length, and
    /// derived key on them, fusing a prefix-matched successor straight into the carried run;
    /// given `cache`, prepares the code once with the carried run's class after the fold
    /// proved their derived bytes equal (a fresh run first binds its canonical class).
    ///
    /// # Errors
    /// Returns [`DataFusionError::Execution`] on invalid UTF-8 for `char_length`, propagates
    /// dictionary decode errors, or [`DataFusionError::ResourcesExhausted`] on refused admission.
    fn fold_unprepared(&mut self, mut cache: Option<&mut ActiveDictCacheHandle<'_>>, code: u32, count: u64) -> DataFusionResult<()> {
        use crate::storage::dictionary::key::fp128_bytes;
        use crate::oracle::vortex_engine::dict_eval::compact::matches_prev_prefix;
        use crate::storage::dictionary::derive::extract_prefix_delim_bytes;

        #[cfg(test)]
        FOLD_UNPREPARED_CALLS.fetch_add(1, Ordering::Relaxed);
        let opt_orig = resolve_dict_code_opt_bytes_opt(self.dict_slice, code, self.miss_buf, self.fc_scratch, Some(&mut *self.derived_res))?;
        let lay = self.shape.0;
        let pred_pass = match (self.fast_pred, self.pred) {
            (Some(fast), _) => crate::oracle::vortex_scan::derived_dict::inline_str_pred_admits(fast, opt_orig),
            (None, Some(p)) => eval_inline_str_pred_value(p, self.col_name, opt_orig).unwrap_or(false),
            (None, None) => true,
        };
        let Some(orig) = opt_orig.filter(|_| pred_pass) else {
            self.prev_prefix_fp = None;
            let predicate_pass = if pred_pass {
                self.source_nulls = self.source_nulls.saturating_add(count);
                DerivedCodeCacheEntry::STATE_NULL
            } else {
                DerivedCodeCacheEntry::STATE_FILTERED
            };
            cache_insert_active(cache, code, DerivedCodeCacheEntry { predicate_pass, ..DerivedCodeCacheEntry::EMPTY });
            return Ok(());
        };
        let code_len = measure_fallback_row_len(orig, lay)?;
        let (derived, fp) = if let Some(p) = lay.native_prefix_pattern {
            let carried = &self.scratch.carried;
            if let Some(prev_fp) = self.prev_prefix_fp
                && carried.active
                && carried.bytes_resolved
                && carried.fp == prev_fp
                && matches_prev_prefix(orig, &self.scratch.prefix_buf, self.has_newline)
            {
                self.scratch.fold_into_carried_matched(self.shape, code, count, code_len, orig)?;
                cache_miss_valid(cache, prev_fp, (code, self.scratch.carried.class), code_len);
                return Ok(());
            }
            let (d, matched) = extract_prefix_delim_bytes(orig, p, self.has_newline);
            let fp = fp128_bytes(d);
            self.prev_prefix_fp = None;
            if let Some((_, sp)) = matched
                && sp < 512
            {
                self.scratch.store_prev_prefix(&orig[..=sp])?;
                self.prev_prefix_fp = Some(fp);
            }
            (d, fp)
        } else {
            self.prev_prefix_fp = None;
            (orig, fp128_bytes(orig))
        };
        let mut ctx = BorrowedDerivedCtx { dict_slice: self.dict_slice, fc_scratch: &mut *self.fc_scratch, pattern: lay.native_prefix_pattern, check_tail_newline: self.has_newline };
        self.scratch.fold_or_carry_derived_with_ctx(self.shape, (code, count, code_len), fp, orig, derived, Some(&mut ctx))?;
        if self.scratch.carried.rep_code == code
            && !needs_orig_extrema(self.shape)
            && let Some(h) = cache.as_deref_mut()
        {
            bind_canonical_class(&mut self.scratch.carried, h, &mut ctx)?;
        }
        cache_miss_valid(cache, fp, (code, self.scratch.carried.class), code_len);
        Ok(())
    }
}

/// Borrow resolution state for [`RepCompareScratch`], separating borrowed
/// slices from scratch-copied front-coded entries without extending mutable
/// borrows across sibling slots.
enum RepResolvedSlot<'p> {
    None,
    Borrowed(&'p [u8]),
    Scratch,
}

/// Resolves raw bytes for `rep` from `parts`, reusing `fc_scratch` and charging
/// any `scratch` capacity growth to `res`.
fn resolve_rep_slot<'p>(
    rep: crate::oracle::engine::key::CodeRepresentative,
    parts: &'p [Option<RetainedPartSource>],
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    scratch: &mut Vec<u8>,
    res: &mut FusedReservation,
) -> DataFusionResult<RepResolvedSlot<'p>> {
    let (part_id, code) = (rep.part() as usize, rep.code());
    let Some(Some(src)) = parts.get(part_id) else {
        let msg = format!("missing retained part source {part_id} for code {code}");
        return Err(DataFusionError::Internal(msg));
    };
    let mut admit = |extra: usize| res.try_grow(extra);
    #[cfg(test)]
    let resolved = src.resolve_bytes_into(code, scratch, fc_scratch, None, &mut admit)?;
    #[cfg(not(test))]
    let resolved = src.resolve_bytes_into(code, scratch, fc_scratch, &mut admit)?;
    Ok(match resolved {
        Some(ResolvedPartBytes::Borrowed(bytes)) => RepResolvedSlot::Borrowed(bytes),
        Some(ResolvedPartBytes::Scratch) => RepResolvedSlot::Scratch,
        None => RepResolvedSlot::None,
    })
}

/// Reusable two-slot decode scratch and reservation for comparing and
/// rendering [`CodeRepresentative`] payloads across [`CountWalk`] merges.
///
/// Field declaration order drops byte buffers and front-coded decode
/// scratches before releasing the governing [`FusedReservation`].
struct RepCompareScratch {
    buf_a: Vec<u8>,
    buf_b: Vec<u8>,
    fc_a: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    fc_b: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    res: FusedReservation,
}

impl RepCompareScratch {
    /// Creates an empty [`RepCompareScratch`] charged to `pool`.
    fn new(label: impl Into<String>, pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Self {
        Self { buf_a: Vec::new(), buf_b: Vec::new(), fc_a: None, fc_b: None, res: FusedReservation::new(label, pool) }
    }

    /// Resolves and compares actual payload bytes of two [`CodeRepresentative`]s,
    /// reusing both decode buffers and front-coded scratches across calls.
    ///
    /// # Errors
    ///
    /// Propagates dictionary representative resolution or reservation errors.
    fn compare_rep_bytes(
        &mut self,
        a: crate::oracle::engine::key::CodeRepresentative,
        b: crate::oracle::engine::key::CodeRepresentative,
        parts: &[Option<RetainedPartSource>],
    ) -> DataFusionResult<std::cmp::Ordering> {
        let Self { buf_a, buf_b, fc_a, fc_b, res } = self;
        let sa = resolve_rep_slot(a, parts, fc_a, buf_a, res)?;
        let sb = resolve_rep_slot(b, parts, fc_b, buf_b, res)?;
        res.sync_exact(buf_a.capacity().saturating_add(buf_b.capacity()))?;
        let ab = match sa {
            RepResolvedSlot::None => &[],
            RepResolvedSlot::Borrowed(s) => s,
            RepResolvedSlot::Scratch => buf_a.as_slice(),
        };
        let bb = match sb {
            RepResolvedSlot::None => &[],
            RepResolvedSlot::Borrowed(s) => s,
            RepResolvedSlot::Scratch => buf_b.as_slice(),
        };
        Ok(ab.cmp(bb))
    }

    /// Resolves raw bytes for `rep` into slot `a`, reusing `fc_a` and `buf_a`.
    ///
    /// # Errors
    ///
    /// Returns internal errors on missing part, decode failure, or reservation refusal.
    fn resolve_a<'a>(
        &'a mut self,
        rep: crate::oracle::engine::key::CodeRepresentative,
        parts: &'a [Option<RetainedPartSource>],
    ) -> DataFusionResult<Option<&'a [u8]>> {
        let Self { buf_a, buf_b, fc_a, res, .. } = self;
        let slot = resolve_rep_slot(rep, parts, fc_a, buf_a, res)?;
        res.sync_exact(buf_a.capacity().saturating_add(buf_b.capacity()))?;
        Ok(match slot {
            RepResolvedSlot::None => None,
            RepResolvedSlot::Borrowed(s) => Some(s),
            RepResolvedSlot::Scratch => Some(buf_a.as_slice()),
        })
    }
}

/// Invokes `f` with directly borrowed dictionary entry bytes (`Option<&[u8]>`)
/// without copying into an intermediate scratch vector.
///
/// # Errors
///
/// Propagates dictionary resolution or decode errors.
fn with_dict_code_opt_bytes<R>(
    dict_slice: &DictValuesSlice,
    code: u32,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    f: impl FnOnce(Option<&[u8]>) -> DataFusionResult<R>,
) -> DataFusionResult<R> {
    if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
        let sc = fc_scratch.get_or_insert_with(|| crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(fp_entry));
        return sc.with_entry(fp_entry, code, f)?;
    }
    f(dict_slice.get_opt_bytes(code)?)
}

/// Resolves raw dictionary bytes for `code` into `scratch_buf` when needed
/// (e.g. front-coded dictionaries), or borrows directly from `dict_slice`.
///
/// # Errors
///
/// Propagates dictionary resolution or decode errors.
fn resolve_dict_code_opt_bytes<'a>(
    dict_slice: &'a DictValuesSlice,
    code: u32,
    scratch_buf: &'a mut Vec<u8>,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<Option<&'a [u8]>> {
    resolve_dict_code_opt_bytes_opt(dict_slice, code, scratch_buf, fc_scratch, None)
}

/// Resolves raw dictionary bytes for `code` into `scratch_buf` when needed
/// (e.g. front-coded dictionaries), pre-admitting growth on `res` when `Some`.
fn resolve_dict_code_opt_bytes_opt<'a>(
    dict_slice: &'a DictValuesSlice,
    code: u32,
    scratch_buf: &'a mut Vec<u8>,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    res: Option<&mut FusedReservation>,
) -> DataFusionResult<Option<&'a [u8]>> {
    if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
        let sc = fc_scratch.get_or_insert_with(|| crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(fp_entry));
        let has_val =
            sc.with_entry(fp_entry, code, |opt| -> DataFusionResult<bool> {
                let Some(bytes) = opt else {
                    return Ok(false);
                };
                if bytes.len() > scratch_buf.capacity() {
                    let next_cap = bytes.len().max(scratch_buf.capacity().saturating_mul(2)).max(256);
                    if let Some(r) = res {
                        r.try_grow(next_cap - scratch_buf.capacity())?;
                    }
                    // Drop the old buffer first so its bytes never overlap the replacement.
                    *scratch_buf = Vec::new();
                    scratch_buf.try_reserve_exact(next_cap).map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!("miss_buf alloc failed: {e}"))
                    })?;
                } else {
                    scratch_buf.clear();
                }
                scratch_buf.extend_from_slice(bytes);
                Ok(true)
            })??;
        return Ok(has_val.then_some(scratch_buf.as_slice()));
    }
    dict_slice.get_opt_bytes(code)
}
