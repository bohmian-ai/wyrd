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
}

/// Reusable carried aggregate collapsing contiguous equal derived host images
/// before inserting or folding into [`CountWalkBucketTable`].
struct CarriedDerivedAggregate {
    active: bool,
    fp: [u64; 2],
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
        Self {
            active: false,
            fp: [0, 0],
            derived_bytes: Vec::new(),
            count: 0,
            sum_len: 0,
            min_len: 0,
            max_len: 0,
            min_code: 0,
            max_code: 0,
            min_orig: Vec::new(),
            max_orig: Vec::new(),
        }
    }

    /// Computes retained heap backing bytes across carried byte buffers.
    fn backing_bytes(&self) -> usize {
        self.derived_bytes
            .capacity()
            .saturating_add(self.min_orig.capacity())
            .saturating_add(self.max_orig.capacity())
    }

    /// Marks the carried aggregate inactive while retaining backing capacity.
    fn clear(&mut self) {
        self.active = false;
        self.derived_bytes.clear();
        self.min_orig.clear();
        self.max_orig.clear();
    }

    /// Releases all retained byte buffers.
    fn release(&mut self) {
        self.active = false;
        self.derived_bytes = Vec::new();
        self.min_orig = Vec::new();
        self.max_orig = Vec::new();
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
            carried: CarriedDerivedAggregate::new(),
        }
    }

    /// Returns currently reserved pool bytes governing this scratch.
    #[cfg(test)]
    pub(super) const fn reserved_bytes(&self) -> usize {
        self.table.group_res.reserved()
    }

    /// Computes allocated backing bytes for arena/span/tmp/carried buffers outside [`Self::table`].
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
            .saturating_add(self.carried.backing_bytes())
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
        self.carried.clear();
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
        self.carried.release();
        let _ = self.table.group_res.sync_exact(0);
    }

    /// Updates carried MIN/MAX extrema when another contiguous code shares the
    /// same derived key image.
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

    /// Folds `(code, count, code_len)` into the carried contiguous aggregate if
    /// `fp` and exact `derived_bytes` match, flushing the previous aggregate to
    /// [`Self::table`] first when they differ.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if buffer or bucket
    /// reservation admission fails.
    fn fold_or_carry_derived(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
        (code, count, code_len): (u32, u64, u64),
        fp: [u64; 2],
        orig: &[u8],
        derived_bytes: &[u8],
    ) -> DataFusionResult<()> {
        if self.carried.active
            && self.carried.fp == fp
            && self.carried.derived_bytes.as_slice() == derived_bytes
        {
            self.carried.count = self.carried.count.saturating_add(count);
            self.carried.sum_len = self
                .carried
                .sum_len
                .saturating_add(code_len.saturating_mul(count));
            self.carried.min_len = self.carried.min_len.min(code_len);
            self.carried.max_len = self.carried.max_len.max(code_len);
            return self.update_carried_extrema(shape, code, orig);
        }
        self.flush_carried_derived(shape)?;
        let (lay, is_sorted, has_derived) = shape;
        let arena_bytes = self.arena_backing_bytes();
        copy_carried_bytes(
            &mut self.carried.derived_bytes,
            derived_bytes,
            &mut self.table,
            arena_bytes,
        )?;
        if !is_sorted && has_derived && lay.has_min_same_col {
            let arena_bytes = self.arena_backing_bytes();
            copy_carried_bytes(&mut self.carried.min_orig, orig, &mut self.table, arena_bytes)?;
        }
        if !is_sorted && has_derived && lay.max_code_slot.is_some() {
            let arena_bytes = self.arena_backing_bytes();
            copy_carried_bytes(&mut self.carried.max_orig, orig, &mut self.table, arena_bytes)?;
        }
        self.carried.fp = fp;
        self.carried.count = count;
        self.carried.sum_len = code_len.saturating_mul(count);
        self.carried.min_len = code_len;
        self.carried.max_len = code_len;
        self.carried.min_code = code;
        self.carried.max_code = code;
        self.carried.active = true;
        Ok(())
    }

    /// Flushes any active [`CarriedDerivedAggregate`] into [`Self::table`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if bucket or arena
    /// reservation admission fails.
    fn flush_carried_derived(
        &mut self,
        shape: (&EngineCountWalkLayout, bool, bool),
    ) -> DataFusionResult<()> {
        if !self.carried.active {
            return Ok(());
        }
        self.carried.active = false;
        let (_, _, has_derived) = shape;
        let arena_bytes = self.arena_backing_bytes();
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
        fold_derived_aggregate_with_fp(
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
            },
        )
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
    shape: (&EngineCountWalkLayout, bool, bool),
    (code, count, code_len): (u32, u64, u64),
    fp: [u64; 2],
    orig: &[u8],
    derived_bytes: &[u8],
) -> DataFusionResult<()> {
    fold_derived_aggregate_with_fp(
        table,
        arena_bytes,
        shape,
        DerivedAggregateArgs {
            fp,
            derived_bytes,
            count,
            sum_len: code_len.saturating_mul(count),
            min_len: code_len,
            max_len: code_len,
            min_code: code,
            min_orig: orig,
            max_code: code,
            max_orig: orig,
        },
    )
}

/// Folds one pre-aggregated [`DerivedAggregateArgs`] into `table`, checking
/// exact `derived_bytes` equality on fingerprint match.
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
            let lo = b.key_off as usize;
            let hi = lo + b.key_len as usize;
            if &table.bucket_bytes[lo..hi] == agg.derived_bytes {
                let slot = &mut table.buckets[cur as usize];
                slot.count = slot.count.saturating_add(agg.count);
                slot.sum_len = slot.sum_len.saturating_add(agg.sum_len);
                slot.min_len = slot.min_len.min(agg.min_len);
                slot.max_len = slot.max_len.max(agg.max_len);
                if lay.has_min_same_col {
                    table.update_bucket_min(
                        cur as usize,
                        (is_sorted, has_derived),
                        agg.min_code,
                        agg.min_orig,
                        arena_bytes,
                    )?;
                }
                if lay.max_code_slot.is_some() {
                    table.update_bucket_max(
                        cur as usize,
                        (is_sorted, has_derived),
                        agg.max_code,
                        agg.max_orig,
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
        agg,
        existing_head.unwrap_or(u32::MAX),
    )
}

/// Inserts a new [`DerivedBucketSlot`] into `table`.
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
    chunk_scratch: &mut CountWalkChunkScratch,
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
                chunk_scratch.fold_or_carry_derived(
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

/// Cursor state for streaming live `(code, count)` entries out of
/// [`LocalCodeCounter`] in bounded [`COUNTWALK_SPARSE_FLUSH_CODES`] chunks.
enum LocalCodeDrainKind {
    DenseSeq { idx: usize, limit: usize },
    DenseTouched { idx: usize },
    SparseMap,
}

/// Pre-admits and reserves the reusable [`COUNTWALK_SPARSE_FLUSH_CODES`] live-code
/// buffer through `derived_res` before allocating.
fn ensure_live_scratch_reserved(
    live_scratch: &mut Vec<(u32, u64)>,
    counter: &LocalCodeCounter,
    derived_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    if live_scratch.capacity() >= COUNTWALK_SPARSE_FLUSH_CODES {
        return Ok(());
    }
    let counter_bytes = counter.counter_backing_bytes();
    let cap_bytes = COUNTWALK_SPARSE_FLUSH_CODES.saturating_mul(size_of::<(u32, u64)>());
    derived_res.try_grow_to(counter_bytes.saturating_add(cap_bytes))?;
    live_scratch.clear();
    live_scratch
        .try_reserve_exact(COUNTWALK_SPARSE_FLUSH_CODES)
        .map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("live code scratch alloc failed: {e}"))
        })?;
    let actual = counter_bytes.saturating_add(
        live_scratch
            .capacity()
            .saturating_mul(size_of::<(u32, u64)>()),
    );
    derived_res.sync_exact(actual)
}

impl LocalCodeCounter {
    /// Returns the currently reserved counter backing bytes (`dense_counts`, `touched`, and `sparse_counts`).
    fn counter_backing_bytes(&self) -> usize {
        self.dense_counts
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(self.touched.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(crate::oracle::fused::grouped_exec::hash_map_cap_bytes(
                &self.sparse_counts,
            ))
    }

    /// Prepares the counter for `(id_key, dict_len)` when the active dictionary
    /// changes, charging `dense_counts`, `touched`, and `sparse_counts` while
    /// preserving any existing `live_bytes` reservation.
    fn reset_for_dict_with_live(
        &mut self,
        id_key: (u8, usize, usize),
        dict_len: usize,
        live_bytes: usize,
        derived_res: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        use crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN;

        self.id_key = id_key;
        self.dict_len = dict_len;
        self.is_dense = dict_len <= PERCODE_CODE_DOMAIN;
        let cur_sparse = crate::oracle::fused::grouped_exec::hash_map_cap_bytes(&self.sparse_counts);
        if self.is_dense && (self.dense_counts.len() < dict_len || self.touched.capacity() < dict_len)
        {
            let need_dense = self
                .dense_counts
                .capacity()
                .max(dict_len)
                .saturating_mul(size_of::<u64>());
            let need_touched = self
                .touched
                .capacity()
                .max(dict_len)
                .saturating_mul(size_of::<u32>());
            let need_total = need_dense
                .saturating_add(need_touched)
                .saturating_add(cur_sparse)
                .saturating_add(live_bytes);
            derived_res.try_grow_to(need_total)?;
            if self.dense_counts.len() < dict_len {
                self.dense_counts
                    .try_reserve_exact(dict_len - self.dense_counts.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "dense code counter alloc failed: {e}"
                        ))
                    })?;
                self.dense_counts.resize(dict_len, 0);
            }
            if self.touched.capacity() < dict_len {
                self.touched
                    .try_reserve_exact(dict_len - self.touched.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "dense touched counter alloc failed: {e}"
                        ))
                    })?;
            }
            let actual = self.counter_backing_bytes().saturating_add(live_bytes);
            derived_res.sync_exact(actual)?;
        } else if !self.is_dense && self.sparse_counts.capacity() == 0 {
            let est_buckets = COUNTWALK_SPARSE_FLUSH_CODES
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .max(8);
            let est_sparse = est_buckets.saturating_mul(size_of::<(u32, u64)>().saturating_add(1));
            let cur_dense_touched = self
                .dense_counts
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(self.touched.capacity().saturating_mul(size_of::<u32>()));
            derived_res.try_grow_to(
                cur_dense_touched
                    .saturating_add(est_sparse)
                    .saturating_add(live_bytes),
            )?;
            self.sparse_counts
                .try_reserve(COUNTWALK_SPARSE_FLUSH_CODES)
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "sparse code counter alloc failed: {e}"
                    ))
                })?;
            let actual = self.counter_backing_bytes().saturating_add(live_bytes);
            derived_res.sync_exact(actual)?;
        }
        Ok(())
    }

    /// Initializes a bounded streaming drain cursor over live entries.
    fn begin_drain(&self) -> LocalCodeDrainKind {
        if self.is_dense {
            if self.touched.len().saturating_mul(3) >= self.dict_len {
                LocalCodeDrainKind::DenseSeq {
                    idx: 0,
                    limit: self.dict_len.min(self.dense_counts.len()),
                }
            } else {
                LocalCodeDrainKind::DenseTouched { idx: 0 }
            }
        } else {
            LocalCodeDrainKind::SparseMap
        }
    }

    /// Fills `out` with up to [`COUNTWALK_SPARSE_FLUSH_CODES`] live `(code, count)`
    /// pairs and clears their counter slots, returning `Ok(false)` when exhausted.
    fn next_live_chunk(
        &mut self,
        cursor: &mut LocalCodeDrainKind,
        out: &mut Vec<(u32, u64)>,
    ) -> DataFusionResult<bool> {
        out.clear();
        match cursor {
            LocalCodeDrainKind::DenseSeq { idx, limit } => {
                while *idx < *limit {
                    let code = *idx;
                    *idx += 1;
                    let cnt = self.dense_counts[code];
                    if cnt == 0 {
                        continue;
                    }
                    self.dense_counts[code] = 0;
                    let code_u32 = u32::try_from(code).map_err(|_| {
                        DataFusionError::Internal("code index exceeds u32".to_owned())
                    })?;
                    out.push((code_u32, cnt));
                    if out.len() == COUNTWALK_SPARSE_FLUSH_CODES {
                        return Ok(true);
                    }
                }
                self.touched.clear();
                Ok(!out.is_empty())
            }
            LocalCodeDrainKind::DenseTouched { idx } => {
                while *idx < self.touched.len() {
                    let code = self.touched[*idx];
                    *idx += 1;
                    let cnt = self.dense_counts[code as usize];
                    self.dense_counts[code as usize] = 0;
                    if cnt == 0 {
                        continue;
                    }
                    out.push((code, cnt));
                    if out.len() == COUNTWALK_SPARSE_FLUSH_CODES {
                        out.sort_unstable_by_key(|&(c, _)| c);
                        return Ok(true);
                    }
                }
                self.touched.clear();
                out.sort_unstable_by_key(|&(c, _)| c);
                Ok(!out.is_empty())
            }
            LocalCodeDrainKind::SparseMap => {
                if self.sparse_counts.is_empty() {
                    return Ok(false);
                }
                if self.sparse_counts.len() <= COUNTWALK_SPARSE_FLUSH_CODES {
                    out.extend(self.sparse_counts.drain().filter(|&(_, cnt)| cnt > 0));
                } else {
                    self.sparse_counts.retain(|&code, &mut cnt| {
                        if out.len() < COUNTWALK_SPARSE_FLUSH_CODES {
                            if cnt > 0 {
                                out.push((code, cnt));
                            }
                            false
                        } else {
                            true
                        }
                    });
                }
                out.sort_unstable_by_key(|&(c, _)| c);
                Ok(!out.is_empty())
            }
        }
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
    fn new(
        label: impl Into<String>,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
            fc_a: None,
            fc_b: None,
            res: FusedReservation::new(label, pool),
        }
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
        let Self {
            buf_a,
            buf_b,
            fc_a,
            fc_b,
            res,
        } = self;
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
        let Self {
            buf_a,
            buf_b,
            fc_a,
            res,
            ..
        } = self;
        let slot = resolve_rep_slot(rep, parts, fc_a, buf_a, res)?;
        res.sync_exact(buf_a.capacity().saturating_add(buf_b.capacity()))?;
        Ok(match slot {
            RepResolvedSlot::None => None,
            RepResolvedSlot::Borrowed(s) => Some(s),
            RepResolvedSlot::Scratch => Some(buf_a.as_slice()),
        })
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
