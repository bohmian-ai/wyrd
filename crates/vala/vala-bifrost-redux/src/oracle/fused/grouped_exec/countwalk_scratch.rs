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
        self.fp_map
            .capacity()
            .saturating_mul(size_of::<([u64; 2], u32)>().saturating_add(8))
            .saturating_add(
                self.buckets
                    .capacity()
                    .saturating_mul(size_of::<DerivedBucketSlot>()),
            )
            .saturating_add(self.bucket_bytes.capacity())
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

    /// Ensures `buckets` and `fp_map` have room for one more distinct bucket.
    fn reserve_new_bucket_slot(&mut self, arena_bytes: usize) -> DataFusionResult<()> {
        let extra_buckets = if self.buckets.len() == self.buckets.capacity() {
            self.buckets
                .capacity()
                .max(64)
                .saturating_mul(size_of::<DerivedBucketSlot>())
        } else {
            0
        };
        let extra_map = if self.fp_map.len() >= self.fp_map.capacity() {
            self.fp_map
                .capacity()
                .max(64)
                .saturating_mul(size_of::<([u64; 2], u32)>().saturating_add(8))
        } else {
            0
        };
        let extra = extra_buckets.saturating_add(extra_map);
        if extra > 0 {
            self.ensure_reserved_bytes(
                self.backing_bytes().saturating_add(arena_bytes).saturating_add(extra),
            )?;
            if self.buckets.len() == self.buckets.capacity() {
                self.buckets.reserve(self.buckets.capacity().max(64));
            }
            if self.fp_map.len() >= self.fp_map.capacity() {
                self.fp_map.reserve(self.fp_map.capacity().max(64));
            }
        }
        Ok(())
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
        }
    }

    /// Returns currently reserved pool bytes governing this scratch.
    #[cfg(test)]
    pub(super) const fn reserved_bytes(&self) -> usize {
        self.table.group_res.reserved()
    }

    /// Computes allocated backing bytes for arena/span/tmp buffers outside [`Self::table`].
    fn arena_backing_bytes(&self) -> usize {
        self.arena
            .capacity()
            .saturating_add(
                self.spans
                    .capacity()
                    .saturating_mul(size_of::<Option<(usize, usize)>>()),
            )
            .saturating_add(self.keep.capacity().saturating_mul(size_of::<bool>()))
            .saturating_add(self.tmp_buf.capacity())
    }

    /// Computes total allocated backing bytes across all retained containers.
    fn backing_bytes(&self) -> usize {
        self.table
            .backing_bytes()
            .saturating_add(self.arena_backing_bytes())
    }

    /// Grows `table.group_res` in power-of-two batches to cover `needed_bytes`.
    fn ensure_reserved_bytes(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        self.table.ensure_reserved_bytes(needed_bytes)
    }

    /// Pre-admits initial bucket-table capacity for a zero-copy borrowed chunk.
    fn prepare_for_borrowed_chunk(&mut self, live_len: usize) -> DataFusionResult<()> {
        self.table.fp_map.clear();
        self.table.buckets.clear();
        self.table.bucket_bytes.clear();
        let est_buckets = live_len.min(1_024);
        let need_buckets = est_buckets.saturating_sub(self.table.buckets.capacity());
        let need_map = est_buckets.saturating_sub(self.table.fp_map.capacity());
        let extra = need_buckets
            .saturating_mul(size_of::<DerivedBucketSlot>())
            .saturating_add(
                need_map.saturating_mul(size_of::<([u64; 2], u32)>().saturating_add(8)),
            );
        if extra > 0 {
            self.table
                .ensure_reserved_bytes(self.backing_bytes().saturating_add(extra))?;
            if self.table.buckets.capacity() < est_buckets {
                self.table
                    .buckets
                    .reserve(est_buckets - self.table.buckets.len());
            }
            if self.table.fp_map.capacity() < est_buckets {
                self.table
                    .fp_map
                    .reserve(est_buckets - self.table.fp_map.len());
            }
        }
        Ok(())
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
        self.table.fp_map.clear();
        self.table.buckets.clear();
        self.table.bucket_bytes.clear();
        self.arena.clear();
        self.spans.clear();
        self.keep.clear();
        self.tmp_buf.clear();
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
        let _ = self.table.group_res.sync_exact(0);
    }
}

/// Evaluates simple single-column emptiness/nullability predicates directly on
/// `entry` bytes without building Arrow arrays, returning `None` if `pred`
/// uses an unsupported operator.
fn eval_inline_str_pred_value(
    pred: &Arc<dyn PhysicalExpr>,
    col_name: &str,
    entry: Option<&[u8]>,
) -> Option<bool> {
    use std::any::Any;

    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, IsNotNullExpr, IsNullExpr, Literal, NotExpr,
    };

    let is_named_col = |expr: &Arc<dyn PhysicalExpr>| -> bool {
        (expr.as_ref() as &dyn Any)
            .downcast_ref::<Column>()
            .is_some_and(|c| c.name() == col_name)
    };
    let is_empty_lit = |expr: &Arc<dyn PhysicalExpr>| -> bool {
        let Some(lit) = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>() else {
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
    };

    if let Some(is_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>()
        && is_named_col(is_null.arg())
    {
        return Some(entry.is_none());
    }
    if let Some(is_not_null) = (pred.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>()
        && is_named_col(is_not_null.arg())
    {
        return Some(entry.is_some());
    }
    if let Some(not) = (pred.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return eval_inline_str_pred_value(not.arg(), col_name, entry).map(|v| !v);
    }
    if let Some(bin) = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And => {
                let l = eval_inline_str_pred_value(bin.left(), col_name, entry)?;
                let r = eval_inline_str_pred_value(bin.right(), col_name, entry)?;
                return Some(l && r);
            }
            Operator::Or => {
                let l = eval_inline_str_pred_value(bin.left(), col_name, entry)?;
                let r = eval_inline_str_pred_value(bin.right(), col_name, entry)?;
                return Some(l || r);
            }
            Operator::Eq
                if (is_named_col(bin.left()) && is_empty_lit(bin.right()))
                    || (is_named_col(bin.right()) && is_empty_lit(bin.left())) =>
            {
                return Some(entry.is_some_and(<[u8]>::is_empty));
            }
            Operator::NotEq
                if (is_named_col(bin.left()) && is_empty_lit(bin.right()))
                    || (is_named_col(bin.right()) && is_empty_lit(bin.left())) =>
            {
                return Some(entry.is_some_and(|b| !b.is_empty()));
            }
            _ => {}
        }
    }
    None
}

/// Folds one surviving `(code, count, code_len)` with borrowed `orig` and
/// `derived_bytes` directly into `table` without upfront arena copies.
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
    use crate::oracle::engine::key::fp128_bytes;

    let fp = fp128_bytes(derived_bytes);
    fold_derived_bucket_with_fp(
        table,
        arena_bytes,
        shape_pair(lay, is_sorted, has_derived),
        (code, count, code_len),
        fp,
        orig,
        derived_bytes,
    )
}

#[inline]
const fn shape_pair(
    lay: &EngineCountWalkLayout,
    is_sorted: bool,
    has_derived: bool,
) -> (&EngineCountWalkLayout, bool, bool) {
    (lay, is_sorted, has_derived)
}

/// Folds one surviving `(code, count, code_len)` with a precomputed `fp` and
/// borrowed `orig`/`derived_bytes`, preserving exact byte collision checking.
fn fold_derived_bucket_with_fp(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    (code, count, code_len): (u32, u64, u64),
    fp: [u64; 2],
    orig: &[u8],
    derived_bytes: &[u8],
) -> DataFusionResult<()> {
    let weighted_len = code_len.saturating_mul(count);
    let existing_head = table.fp_map.get(&Fp128Key(fp)).copied();
    if let Some(head_idx) = existing_head {
        let mut cur = head_idx;
        loop {
            let b = table.buckets[cur as usize];
            let lo = b.key_off as usize;
            let hi = lo + b.key_len as usize;
            if &table.bucket_bytes[lo..hi] == derived_bytes {
                let slot = &mut table.buckets[cur as usize];
                slot.count = slot.count.saturating_add(count);
                slot.sum_len = slot.sum_len.saturating_add(weighted_len);
                slot.min_len = slot.min_len.min(code_len);
                slot.max_len = slot.max_len.max(code_len);
                if lay.has_min_same_col {
                    table.update_bucket_min(
                        cur as usize,
                        (is_sorted, has_derived),
                        code,
                        orig,
                        arena_bytes,
                    )?;
                }
                if lay.max_code_slot.is_some() {
                    table.update_bucket_max(
                        cur as usize,
                        (is_sorted, has_derived),
                        code,
                        orig,
                        arena_bytes,
                    )?;
                }
                return Ok(());
            }
            if b.next_in_chain == u32::MAX {
                break;
            }
            cur = b.next_in_chain;
        }
    }
    insert_new_derived_bucket(
        table,
        arena_bytes,
        (lay, is_sorted, has_derived),
        (code, count, code_len),
        (fp, existing_head.unwrap_or(u32::MAX)),
        (orig, derived_bytes),
    )
}

/// Inserts a new [`DerivedBucketSlot`] into `table`.
fn insert_new_derived_bucket(
    table: &mut CountWalkBucketTable,
    arena_bytes: usize,
    (lay, is_sorted, has_derived): (&EngineCountWalkLayout, bool, bool),
    (code, count, code_len): (u32, u64, u64),
    (fp, next_in_chain): ([u64; 2], u32),
    (orig, derived_bytes): (&[u8], &[u8]),
) -> DataFusionResult<()> {
    table.reserve_new_bucket_slot(arena_bytes)?;
    let (key_off, key_len) = table.push_bucket_bytes(derived_bytes, arena_bytes)?;
    let track_min = has_derived && lay.has_min_same_col && !is_sorted;
    let track_max = has_derived && lay.max_code_slot.is_some() && !is_sorted;
    let (min_off, min_len_bytes) = if track_min {
        table.push_bucket_bytes(orig, arena_bytes)?
    } else {
        (0, 0)
    };
    let (max_off, max_len_bytes) = if track_max {
        table.push_bucket_bytes(orig, arena_bytes)?
    } else {
        (0, 0)
    };
    let new_idx = u32::try_from(table.buckets.len()).map_err(|_| {
        DataFusionError::Execution("CountWalk bucket index exceeds u32".to_owned())
    })?;
    table.buckets.push(DerivedBucketSlot {
        fp,
        key_off,
        key_len,
        count,
        sum_len: code_len.saturating_mul(count),
        min_len: code_len,
        max_len: code_len,
        min_code: code,
        max_code: code,
        min_off,
        min_len_bytes,
        min_cap: min_len_bytes,
        max_off,
        max_len_bytes,
        max_cap: max_len_bytes,
        next_in_chain,
    });
    table.fp_map.insert(Fp128Key(fp), new_idx);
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
    put(
        lay.min_code_slot,
        CodeRepresentative::new(part_id, min_code).word(),
    );
    if let Some(s) = lay.max_code_slot {
        put(s, CodeRepresentative::new(part_id, max_code).word());
    }
    t1.push(slice, store)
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
    scratch.clear_for_next_chunk();
    Ok(())
}

/// One locally collapsed fingerprint group record waiting to enter `T1`.
#[derive(Clone, Copy)]
struct LocalFpEntry {
    fp: [u64; 2],
    part_id: u32,
    code: u32,
    count: u64,
}

/// Worker-local scratch buffer for [`FrontLightWorkerState`] local code draining.
struct LocalFrontLightFpFold {
    rows: Vec<LocalFpEntry>,
    tmp_buf: Vec<u8>,
}

impl LocalFrontLightFpFold {
    /// Creates an empty [`LocalFrontLightFpFold`].
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            tmp_buf: Vec::new(),
        }
    }

    /// Clears rows while retaining backing capacity.
    fn clear(&mut self) {
        self.rows.clear();
    }

    /// Releases all retained memory.
    fn release(&mut self) {
        self.rows = Vec::new();
        self.tmp_buf = Vec::new();
    }
}

/// Maximum dictionary entry count eligible for per-code derived fingerprint
/// caching (`524,288 * 32B = 16 MiB` upper bound, subject to pool admission).
const MAX_CACHED_DERIVED_DICT_CODES: usize = 524_288;

/// Cached per-dictionary-code derived slice offsets, length, and 128-bit
/// fingerprint stored across `flush_borrowed_live_code_chunk` flushes.
#[derive(Clone, Copy)]
struct DerivedCodeCacheEntry {
    fp: [u64; 2],
    code_len: u64,
    derived_start: u32,
    derived_end: u32,
    state: u8,
}

impl DerivedCodeCacheEntry {
    const UNSET: Self = Self {
        fp: [0, 0],
        code_len: 0,
        derived_start: 0,
        derived_end: 0,
        state: 0,
    };
    const STATE_NULL: u8 = 1;
    const STATE_FILTERED: u8 = 2;
    const STATE_VALID: u8 = 3;
}

/// Estimates live hashbrown table + payload byte capacity for `HashMap<K, V, S>`.
pub(super) fn hash_map_cap_bytes<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    let cap = map.capacity();
    if cap == 0 {
        return 0;
    }
    let buckets = cap.saturating_mul(8).div_ceil(7).next_power_of_two().max(8);
    buckets.saturating_mul(size_of::<(K, V)>().saturating_add(1))
}

/// Reservation-backed per-dictionary derived metadata cache reusing `[u64; 2]`
/// fingerprints and extracted prefix slices across flushes for the dictionary's
/// lifetime while retaining byte-level collision verification.
struct DerivedDictCodeCache {
    dicts: HashMap<(u8, usize, usize), Vec<DerivedCodeCacheEntry>>,
    vec_bytes: usize,
    map_bytes: usize,
    res: FusedReservation,
}

impl DerivedDictCodeCache {
    fn new(pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Self {
        Self {
            dicts: HashMap::new(),
            vec_bytes: 0,
            map_bytes: 0,
            res: FusedReservation::new("cw_derived_dict_cache", pool),
        }
    }

    fn current_bytes(&self) -> usize {
        self.vec_bytes.saturating_add(self.map_bytes)
    }

    fn ensure_dict(
        &mut self,
        id_key: (u8, usize, usize),
        dict_len: usize,
    ) -> Option<&mut Vec<DerivedCodeCacheEntry>> {
        if dict_len == 0 || dict_len > MAX_CACHED_DERIVED_DICT_CODES {
            return None;
        }
        if !self.dicts.contains_key(&id_key) {
            let need_vec = dict_len.checked_mul(size_of::<DerivedCodeCacheEntry>())?;
            let est_total = self.current_bytes().checked_add(need_vec)?.saturating_add(
                size_of::<((u8, usize, usize), Vec<DerivedCodeCacheEntry>)>() * 2,
            );
            if est_total > (16 << 20) || self.res.try_grow_to(est_total).is_err() {
                let _ = self.res.sync_exact(self.current_bytes());
                return None;
            }
            if self.dicts.try_reserve(1).is_err() {
                let _ = self.res.sync_exact(self.current_bytes());
                return None;
            }
            let new_map_bytes = hash_map_cap_bytes(&self.dicts);
            let mut entries = Vec::new();
            if entries.try_reserve_exact(dict_len).is_err() {
                self.map_bytes = new_map_bytes;
                let _ = self.res.sync_exact(self.current_bytes());
                return None;
            }
            entries.resize(dict_len, DerivedCodeCacheEntry::UNSET);
            let actual_vec = entries
                .capacity()
                .saturating_mul(size_of::<DerivedCodeCacheEntry>());
            let next_total = self
                .vec_bytes
                .saturating_add(actual_vec)
                .saturating_add(new_map_bytes);
            if next_total > (16 << 20) || self.res.try_grow_to(next_total).is_err() {
                self.map_bytes = new_map_bytes;
                let _ = self.res.sync_exact(self.current_bytes());
                return None;
            }
            self.vec_bytes = self.vec_bytes.saturating_add(actual_vec);
            self.map_bytes = new_map_bytes;
            self.dicts.insert(id_key, entries);
        }
        self.dicts.get_mut(&id_key)
    }

    fn clear(&mut self) {
        self.dicts.clear();
        self.dicts.shrink_to_fit();
        self.vec_bytes = 0;
        self.map_bytes = 0;
        let _ = self.res.sync_exact(0);
    }
}

/// Attempts to fold `(code, count)` using a cached derived entry without
/// re-evaluating predicate, prefix extraction, or `fp128_bytes`. Returns
/// `Ok(true)` if handled via cache (`STATE_NULL`, `STATE_FILTERED`, or
/// `STATE_VALID`), or `Ok(false)` on cache miss.
fn try_fold_cached_derived_code(
    cache_slot: Option<&DerivedCodeCacheEntry>,
    dict_slice: &DictValuesSlice,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    (table, arena_bytes): (&mut CountWalkBucketTable, usize),
    shape: (&EngineCountWalkLayout, bool, bool),
    (code, count): (u32, u64),
    source_nulls: &mut u64,
) -> DataFusionResult<bool> {
    let Some(slot) = cache_slot else {
        return Ok(false);
    };
    match slot.state {
        DerivedCodeCacheEntry::STATE_NULL => {
            *source_nulls = source_nulls.saturating_add(count);
            Ok(true)
        }
        DerivedCodeCacheEntry::STATE_FILTERED => Ok(true),
        DerivedCodeCacheEntry::STATE_VALID => {
            let (cached_fp, cached_len) = (slot.fp, slot.code_len);
            let (d_start, d_end) = (slot.derived_start as usize, slot.derived_end as usize);
            with_dict_code_opt_bytes(dict_slice, code, fc_scratch, |opt| {
                let Some(orig) = opt else {
                    return Ok(());
                };
                fold_derived_bucket_with_fp(
                    table,
                    arena_bytes,
                    shape,
                    (code, count, cached_len),
                    cached_fp,
                    orig,
                    &orig[d_start..d_end],
                )
            })?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod fp128_key_tests {
    use std::hash::BuildHasher as _;

    use super::*;

    #[test]
    fn fp128_key_hashes_distinct_fingerprints_distinctly() {
        let builder = std::hash::BuildHasherDefault::<IdentityFpHasher>::default();
        let h1 = builder.hash_one(Fp128Key([0x1111_2222_3333_4444, 0xAAAA]));
        let h2 = builder.hash_one(Fp128Key([0x5555_6666_7777_8888, 0xBBBB]));
        let h3 = builder.hash_one(Fp128Key([0x9999_AAAA_BBBB_CCCC, 0xCCCC]));
        assert_eq!(h1, 0x1111_2222_3333_4444);
        assert_eq!(h2, 0x5555_6666_7777_8888);
        assert_eq!(h3, 0x9999_AAAA_BBBB_CCCC);
        assert_ne!(h1, h2);
        assert_ne!(h2, h3);
    }
}
