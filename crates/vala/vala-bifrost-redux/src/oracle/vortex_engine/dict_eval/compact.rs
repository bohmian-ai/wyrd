use super::*;

/// Fast matcher checking whether any `OnPair` tail token code contains `b'\n'`.
///
/// Production `OnPair` dictionaries always include all 256 single-byte tokens
/// (including `b'\n'`). Classifying the dictionary once selects the narrowest
/// tail check: immediate `false`, an auto-vectorized `u16` slice scan for the
/// common single-token case, or an L1-resident bitset when multiple tokens
/// contain `b'\n'`.
enum NewlineTokenMatcher {
    /// No token in the dictionary contains `b'\n'`.
    None,
    /// Exactly one token in the dictionary contains `b'\n'`.
    Single(u16),
    /// Two or more tokens contain `b'\n'`; checked via an L1-resident bitset.
    Bitset(Vec<u64>),
}

impl NewlineTokenMatcher {
    /// Builds the narrowest newline matcher directly from precomputed
    /// [`TokenDelimMeta`] entries without rescanning token bytes.
    fn from_meta(token_meta: &[TokenDelimMeta]) -> Self {
        let num_tokens = token_meta.len();
        let mut first: Option<u16> = None;
        let mut words: Option<Vec<u64>> = None;
        for (id, &meta) in token_meta.iter().enumerate() {
            if meta.has_newline() {
                let code = u16::try_from(id).expect("OnPair token ID fits in u16");
                if let Some(w) = words.as_mut() {
                    w[id >> 6] |= 1u64 << (id & 63);
                } else if let Some(prev) = first {
                    let mut w = vec![0u64; num_tokens.div_ceil(64)];
                    let p = usize::from(prev);
                    w[p >> 6] |= 1u64 << (p & 63);
                    w[id >> 6] |= 1u64 << (id & 63);
                    words = Some(w);
                } else {
                    first = Some(code);
                }
            }
        }
        if let Some(w) = words {
            Self::Bitset(w)
        } else if let Some(code) = first {
            Self::Single(code)
        } else {
            Self::None
        }
    }

    /// Returns `true` when any token code in `tail_codes` decodes to bytes
    /// containing `b'\n'`.
    #[inline]
    fn any_contains_newline(&self, tail_codes: &[u16]) -> bool {
        match self {
            Self::None => false,
            Self::Single(nl_code) => tail_codes.contains(nl_code),
            Self::Bitset(words) => tail_codes.iter().any(|&code| {
                let idx = usize::from(code);
                let word = words.get(idx >> 6).copied().unwrap_or(0);
                (word & (1u64 << (idx & 63))) != 0
            }),
        }
    }
}

/// Execution counters returned by [`eval_native_prefix_delim_with_stats`] for
/// verifying prefix-only early stopping in unit tests.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrefixDelimStats {
    /// Rows that halted token expansion at the closing `'/'` without decoding
    /// their remaining tail tokens.
    pub(crate) early_stopped_rows: usize,
    /// Total trailing token codes skipped across all early-stopped rows.
    pub(crate) tail_tokens_skipped: usize,
}

/// Test-visible entry point returning both the extracted [`CachedEvalResult`]
/// and [`PrefixDelimStats`] proving that prefix-only early stopping executed.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if unpacking the `OnPair` dictionary fails or
/// compacted dictionary cardinality exceeds `u32::MAX`.
#[cfg(test)]
pub(crate) fn eval_native_prefix_delim_with_stats(
    values: &VortexArrayRef,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(CachedEvalResult, PrefixDelimStats)>> {
    let Some(view) = CompressedOnPairDict::try_new(values, ctx)? else {
        return Ok(None);
    };
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[prefix_delim_test]").register(&pool);
    let (res, early_stopped_rows, tail_tokens_skipped) = eval_native_prefix_delim_inner(
        &view,
        pattern,
        output_field,
        compact_group_key,
        &mut reservation,
    )?;
    Ok(Some((
        res,
        PrefixDelimStats {
            early_stopped_rows,
            tail_tokens_skipped,
        },
    )))
}

/// Returns `(replacement_bytes, replaced_old_bytes)` when pushing `add` more
/// elements into `vec` requires a reallocation, or `(0, 0)` if existing
/// capacity suffices.
///
/// Admitting `replacement_bytes` BEFORE reallocating guarantees both the old
/// and replacement backing buffers are simultaneously admitted during `Vec`
/// growth; callers shrink by `replaced_old_bytes` immediately after the growth.
#[inline]
#[must_use]
fn vec_realloc_peak_and_replaced<T>(vec: &Vec<T>, add: usize) -> (usize, usize) {
    if add == 0 {
        return (0, 0);
    }
    let needed = vec.len().saturating_add(add);
    if needed <= vec.capacity() {
        return (0, 0);
    }
    let min_cap = if size_of::<T>() == 1 {
        8
    } else if size_of::<T>() <= 1_024 {
        4
    } else {
        1
    };
    let next_cap = vec.capacity().saturating_mul(2).max(min_cap).max(needed);
    (
        next_cap.saturating_mul(size_of::<T>()),
        vec.capacity().saturating_mul(size_of::<T>()),
    )
}

/// Appends `bytes` into `scratch`, pre-admitting the full replacement buffer
/// while the old buffer is still live, then releasing the freed old capacity.
///
/// # Errors
///
/// Returns the pool error if the next token cannot fit.
#[inline]
fn extend_scratch_reserved(
    scratch: &mut Vec<u8>,
    bytes: &[u8],
    reservation: &MemoryReservation,
) -> DataFusionResult<()> {
    let (peak, replaced) = vec_realloc_peak_and_replaced(scratch, bytes.len());
    if peak != 0 {
        reservation.try_grow(peak)?;
    }
    scratch.extend_from_slice(bytes);
    if replaced != 0 {
        reservation.shrink(replaced.min(reservation.size()));
    }
    Ok(())
}

/// Incremental 2-state prefix-only URL host extractor for one compressed
/// `OnPair` row using precomputed [`TokenDelimMeta`] for O(1) per-token
/// delimiter and newline checks.
///
/// - **State 0 (Scheme):** appends tokens until `scratch.len() >= 8` (or end of
///   row) and checks `http://` / `https://` once; non-matching rows bulk-append
///   remaining tokens with zero further checks.
/// - **State 1 (Host):** checks each token's [`TokenDelimMeta`] in O(1) without
///   scanning token bytes for `'/'`, strips optional `"www."` (preserving
///   `http://www./...` backtracking), checks tail tokens via `token_meta` and
///   `nl_matcher`, and returns `(extracted_slice, skipped_tail_token_count)`.
///
/// Pre-reserves any growth of `scratch` on `reservation` before reallocating.
///
/// # Errors
///
/// Returns the pool error if extracting this row would exceed the grant.
#[inline]
fn extract_prefix_delim_row<'a>(
    view: &CompressedOnPairDict,
    row: usize,
    pattern: PrefixDelimPattern,
    token_meta: &[TokenDelimMeta],
    nl_matcher: &NewlineTokenMatcher,
    scratch: &'a mut Vec<u8>,
    reservation: &MemoryReservation,
) -> DataFusionResult<(&'a [u8], usize)> {
    scratch.clear();
    let codes = view.row_codes(row);
    let mut idx = 0usize;
    let mut last_tok_start = 0usize;

    // State 0 (Scheme): decode tokens until >= 8 bytes (or end of row).
    while idx < codes.len() && scratch.len() < 8 {
        last_tok_start = scratch.len();
        extend_scratch_reserved(scratch, view.dict_token(codes[idx]), reservation)?;
        idx += 1;
    }
    let host_start = if scratch.starts_with(b"http://") {
        7
    } else if scratch.starts_with(b"https://") {
        8
    } else {
        for &c in &codes[idx..] {
            extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
        }
        return Ok((scratch.as_slice(), 0));
    };

    // If State 0 decoded past `host_start`, only `codes[idx - 1]` spans bytes
    // at `>= host_start` because `last_tok_start < 8`.
    if scratch.len() > host_start {
        let last_code = codes[idx - 1];
        let last_meta = token_meta[usize::from(last_code)];
        if last_meta.has_slash() {
            let slash_pos = match last_meta.first_slash_offset(view.dict_token(last_code)) {
                Some(rel) if last_tok_start + rel >= host_start => Some(last_tok_start + rel),
                _ => scratch[host_start..]
                    .iter()
                    .position(|&b| b == b'/')
                    .map(|rel| host_start + rel),
            };
            if let Some(slash_pos) = slash_pos {
                let remaining_codes = &codes[idx..];
                if slash_pos == host_start {
                    for &c in remaining_codes {
                        extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
                    }
                    return Ok((scratch.as_slice(), 0));
                }
                let tail_has_newline = (last_meta.has_newline()
                    && scratch[slash_pos + 1..].contains(&b'\n'))
                    || nl_matcher.any_contains_newline(remaining_codes);
                if tail_has_newline {
                    for &c in remaining_codes {
                        extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
                    }
                    return Ok((scratch.as_slice(), 0));
                }
                let cap_start = if pattern.strip_www
                    && slash_pos - host_start > 4
                    && scratch[host_start..host_start + 4] == *b"www."
                {
                    host_start + 4
                } else {
                    host_start
                };
                return Ok((&scratch[cap_start..slash_pos], remaining_codes.len()));
            }
        }
    }

    // State 1 (Host): check each token's precomputed metadata in O(1) without
    // scanning token bytes for '/'.
    while idx < codes.len() {
        let code = codes[idx];
        let meta = token_meta[usize::from(code)];
        let tok = view.dict_token(code);
        if !meta.has_slash() {
            extend_scratch_reserved(scratch, tok, reservation)?;
            idx += 1;
            continue;
        }
        let rel = meta
            .first_slash_offset(tok)
            .expect("has_slash guarantees a slash offset");
        let slash_pos = scratch.len() + rel;
        let remaining_codes = &codes[idx + 1..];
        if slash_pos == host_start {
            extend_scratch_reserved(scratch, tok, reservation)?;
            for &c in remaining_codes {
                extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
            }
            return Ok((scratch.as_slice(), 0));
        }
        let tail_has_newline = (meta.has_newline() && tok[rel + 1..].contains(&b'\n'))
            || nl_matcher.any_contains_newline(remaining_codes);
        if tail_has_newline {
            extend_scratch_reserved(scratch, tok, reservation)?;
            for &c in remaining_codes {
                extend_scratch_reserved(scratch, view.dict_token(c), reservation)?;
            }
            return Ok((scratch.as_slice(), 0));
        }
        extend_scratch_reserved(scratch, &tok[..rel], reservation)?;
        let cap_start = if pattern.strip_www
            && slash_pos - host_start > 4
            && scratch[host_start..host_start + 4] == *b"www."
        {
            host_start + 4
        } else {
            host_start
        };
        return Ok((&scratch[cap_start..slash_pos], remaining_codes.len()));
    }

    Ok((scratch.as_slice(), 0))
}

/// Initial out-of-line payload block size allocated by Vortex's default
/// `VarBinViewBuilder` exponential growth strategy (`4 KiB`).
const VARBINVIEW_INITIAL_BLOCK_BYTES: usize = 4 * 1024;

/// Maximum out-of-line payload block size allocated by Vortex's default
/// `VarBinViewBuilder` exponential growth strategy (`2 MiB`).
const VARBINVIEW_MAX_BLOCK_BYTES: usize = 2 * 1024 * 1024;

/// Wrapper around [`VarBinViewBuilder`] that mirrors its exact backing buffer
/// allocations (16-byte descriptors, lazy validity bitmap, exponential payload
/// blocks starting at 4 KiB up to 2 MiB, and completed-block pointer vector)
/// and pre-admits every allocation against a [`MemoryReservation`] BEFORE
/// calling into Vortex.
pub(super) struct AdmittedVarBinViewBuilder {
    /// Underlying Vortex builder.
    inner: VarBinViewBuilder,
    /// Declared row capacity for descriptor and lazy validity bitmap sizing.
    capacity: usize,
    /// Whether the lazy validity bitmap has been admitted on first null.
    null_bitmap_admitted: bool,
    /// Bytes written to the current `in_progress` payload block.
    in_progress_len: usize,
    /// Backing capacity of the current `in_progress` payload block (`0` before
    /// the first out-of-line value).
    in_progress_cap: usize,
    /// Next payload block size from Vortex's exponential growth strategy.
    next_block_size: usize,
    /// Number of flushed payload blocks in `completed`.
    completed_len: usize,
    /// Backing capacity of the `completed` `Vec<ByteBuffer>`.
    completed_cap: usize,
}

impl AdmittedVarBinViewBuilder {
    /// Pre-admits the `capacity * 16`-byte descriptor buffer and constructs the
    /// underlying [`VarBinViewBuilder`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the descriptor buffer
    /// cannot be admitted before allocation.
    pub(super) fn try_new(
        dtype: DType,
        capacity: usize,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<Self> {
        let views_bytes = capacity.saturating_mul(16);
        if views_bytes > 0 {
            reservation.try_grow(views_bytes)?;
        }
        Ok(Self {
            inner: VarBinViewBuilder::with_capacity_in(
                dtype,
                capacity,
                BufferAllocatorRef::static_ref().clone(),
            ),
            capacity,
            null_bitmap_admitted: false,
            in_progress_len: 0,
            in_progress_cap: 0,
            next_block_size: VARBINVIEW_INITIAL_BLOCK_BYTES,
            completed_len: 0,
            completed_cap: 0,
        })
    }

    /// Appends one null entry, pre-admitting Vortex's lazy validity bitmap on
    /// the first null before allocating it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the
    /// validity bitmap exceeds the pool limit.
    #[inline]
    pub(super) fn try_append_null(
        &mut self,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<()> {
        if !self.null_bitmap_admitted {
            let bitmap_bytes = self.capacity.div_ceil(64).saturating_mul(8).max(8);
            reservation.try_grow(bitmap_bytes)?;
            self.null_bitmap_admitted = true;
        }
        self.inner.append_null();
        Ok(())
    }

    /// Computes `(peak_growth, old_bytes, next_cap)` for pushing one completed
    /// payload block into Vortex's `completed: Vec<ByteBuffer>`.
    #[inline]
    fn completed_flush_growth(&self) -> (usize, usize, usize) {
        const COMPLETED_ENTRY_BYTES: usize = size_of::<vortex::buffer::ByteBuffer>();
        if self.completed_len == self.completed_cap {
            let next_cap = self.completed_cap.saturating_mul(2).max(4);
            (
                next_cap.saturating_mul(COMPLETED_ENTRY_BYTES),
                self.completed_cap.saturating_mul(COMPLETED_ENTRY_BYTES),
                next_cap,
            )
        } else {
            (0, 0, self.completed_cap)
        }
    }

    /// Appends one byte slice, pre-admitting any new exponential payload block
    /// (starting at 4 KiB) and `completed`-vector reallocation peak BEFORE
    /// calling into Vortex.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the next
    /// payload block or completed-block vector growth exceeds the pool limit.
    #[inline]
    pub(super) fn try_append_value(
        &mut self,
        value: &[u8],
        reservation: &MemoryReservation,
    ) -> DataFusionResult<()> {
        if value.len() > 12 {
            if self.in_progress_cap == 0 {
                let block_bytes = self.next_block_size.max(value.len());
                reservation.try_grow(block_bytes)?;
                self.in_progress_cap = block_bytes;
                self.in_progress_len = value.len();
                self.next_block_size = self
                    .next_block_size
                    .saturating_mul(2)
                    .min(VARBINVIEW_MAX_BLOCK_BYTES);
            } else if self.in_progress_len.saturating_add(value.len()) > self.in_progress_cap {
                let (completed_peak, completed_old, new_completed_cap) =
                    self.completed_flush_growth();
                let block_bytes = self.next_block_size.max(value.len());
                reservation.try_grow(block_bytes.saturating_add(completed_peak))?;
                self.inner.append_value(value);
                if completed_old > 0 {
                    reservation.shrink(completed_old.min(reservation.size()));
                }
                self.completed_len = self.completed_len.saturating_add(1);
                self.completed_cap = new_completed_cap;
                self.in_progress_cap = block_bytes;
                self.in_progress_len = value.len();
                self.next_block_size = self
                    .next_block_size
                    .saturating_mul(2)
                    .min(VARBINVIEW_MAX_BLOCK_BYTES);
                return Ok(());
            } else {
                self.in_progress_len = self.in_progress_len.saturating_add(value.len());
            }
        }
        self.inner.append_value(value);
        Ok(())
    }

    /// Finishes the builder into an immutable Vortex `VarBinView` array,
    /// pre-admitting any final flush growth of Vortex's `completed: Vec<ByteBuffer>`
    /// when an active out-of-line payload block is non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the final
    /// `completed` vector growth exceeds the pool limit.
    pub(super) fn try_finish(
        mut self,
        reservation: &MemoryReservation,
    ) -> DataFusionResult<VortexArrayRef> {
        let (completed_peak, completed_old) = if self.in_progress_len > 0 {
            let (peak, old, _) = self.completed_flush_growth();
            if peak > 0 {
                reservation.try_grow(peak)?;
            }
            (peak, old)
        } else {
            (0, 0)
        };
        let arr = self.inner.finish_into_varbinview().into_array();
        if completed_peak > 0 && completed_old > 0 {
            reservation.shrink(completed_old.min(reservation.size()));
        }
        Ok(arr)
    }
}

/// Bytes available for unique views after charging a raw-code remap.
/// Plain views also need out-of-line payloads, so using just their descriptor
/// bytes as the baseline is conservative for long strings.
struct CompactionBudget {
    /// Remaining savings relative to one plain view per input.
    savings: usize,
    /// Admitted initial capacity for the unique buffers.
    capacity: usize,
    /// Total scratch charge, including the remap.
    scratch: usize,
}

impl CompactionBudget {
    /// Owns optional scratch and retained output on a single reservation.
    /// Rejection or refusal drops the attempt's buffers before returning the
    /// charge, so the plain path can use the whole original grant.
    ///
    /// # Errors
    ///
    /// Propagates decoding and invalid-input errors without retrying.
    fn attempt<T>(
        n: usize,
        reservation: &MemoryReservation,
        build: impl FnOnce(Self) -> DataFusionResult<Option<T>>,
    ) -> DataFusionResult<Option<T>> {
        let prior = reservation.size();
        let Some(budget) = Self::new(n) else {
            return Ok(None);
        };
        let result = reservation
            .try_grow(budget.scratch)
            .and_then(|()| build(budget));
        if !matches!(result, Ok(Some(_))) {
            reservation.shrink(reservation.size() - prior);
        }
        Ok(optional_cache(result)?.flatten())
    }

    /// Sizes the remap and initial working set before any allocation.
    fn new(n: usize) -> Option<Self> {
        let remap = n.checked_mul(size_of::<u32>())?;
        let savings = n.checked_mul(size_of::<u128>())?.checked_sub(remap)?;
        if savings <= size_of::<u128>() {
            return None;
        }
        let slot = size_of::<(u64, usize)>() + size_of::<u128>();
        let max_unique = (savings / size_of::<u128>()).saturating_sub(1);
        let capacity = (remap / slot).max(8.min(max_unique)).max(1);
        let scratch = remap
            .checked_add(capacity.checked_mul(slot)?)?
            .checked_add(size_of::<usize>())?
            .checked_add(estimate_flat_tag_table_bytes(capacity))?;
        Some(Self {
            savings,
            capacity,
            scratch,
        })
    }

    /// Charges each new view and its non-inline payload exactly once.
    fn accepts(&mut self, len: usize) -> bool {
        let payload = if len > 12 { len } else { 0 };
        self.savings = self
            .savings
            .saturating_sub(size_of::<u128>().saturating_add(payload));
        self.savings > 0
    }

    /// Inserts one unique `(hash, position)` entry. Admit the peak while both
    /// tag tables are live, then release the replaced table.
    ///
    /// # Errors
    ///
    /// Returns a pool refusal or an error if unique IDs exceed u32.
    fn insert(
        &mut self,
        reservation: &MemoryReservation,
        table: &mut FlatTagTable<u32>,
        entries: &mut Vec<(u64, usize)>,
        hash: u64,
        position: usize,
    ) -> DataFusionResult<u32> {
        let id = u32::try_from(entries.len()).map_err(|_| {
            DataFusionError::Execution("compacted dictionary length exceeds u32".into())
        })?;
        let (e_peak, e_old) = vec_realloc_peak_and_replaced(entries, 1);
        let t_peak = flat_tag_table_next_growth_peak(table);
        let t_old = if t_peak == 0 {
            0
        } else {
            table.allocation_size()
        };
        let growth = e_peak.saturating_add(t_peak);
        let replaced = e_old.saturating_add(t_old);
        if growth > 0 {
            reservation.try_grow(growth)?;
            self.scratch = self.scratch.saturating_add(growth).saturating_sub(replaced);
        }
        entries.push((hash, position));
        table.insert_unique(hash, id, |&i| entries[i as usize].0);
        if replaced > 0 {
            reservation.shrink(replaced.min(reservation.size()));
        }
        Ok(id)
    }

    /// Copies a new fused value after admitting the full replacement arena
    /// peak while the old buffer is still live, then releasing the old buffer.
    ///
    /// # Errors
    ///
    /// Returns a pool refusal if the byte arena cannot grow.
    fn append(
        &mut self,
        reservation: &MemoryReservation,
        arena: &mut Vec<u8>,
        bytes: &[u8],
    ) -> DataFusionResult<()> {
        let (peak, replaced) = vec_realloc_peak_and_replaced(arena, bytes.len());
        if peak > 0 {
            reservation.try_grow(peak)?;
            self.scratch = self.scratch.saturating_add(peak).saturating_sub(replaced);
        }
        arena.extend_from_slice(bytes);
        if replaced > 0 {
            reservation.shrink(replaced.min(reservation.size()));
        }
        Ok(())
    }
}

/// Returns the compacted byte slice for unique entry `ci` stored in `arena`.
#[inline]
fn arena_slice<'a>(entries: &[(u64, usize)], arena: &'a [u8], ci: usize) -> &'a [u8] {
    let start = if ci == 0 { 0 } else { entries[ci - 1].1 };
    &arena[start..entries[ci].1]
}

/// Evaluates an anchored URL-host [`PrefixDelimPattern`] over a shared unpacked
/// [`CompressedOnPairDict`], fusing `FlatTagTable` compaction directly when
/// a compact group key saves bytes so low-cardinality GROUP BY
/// keys never allocate a full `N`-entry intermediate `VarBinViewArray`.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating.
/// If unique values exhaust the byte savings, aborts compaction cleanly,
/// reconstructs rows `0..row`, and finishes building the full `N`-entry
/// `VarBinViewArray`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
pub(super) fn eval_native_prefix_delim_inner(
    view: &CompressedOnPairDict,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<(CachedEvalResult, usize, usize)> {
    let token_meta = view.token_delim_meta();
    let nl_matcher = NewlineTokenMatcher::from_meta(token_meta);
    let n = view.len();
    let all_valid = view.all_valid();
    let nullability = if output_field.is_nullable() || !all_valid {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    };
    let compact = |mut budget: CompactionBudget| {
        let mut scratch = Vec::new();
        let mut early_stopped_rows = 0usize;
        let mut tail_tokens_skipped = 0usize;

        let init_cap = budget.capacity;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_entries: Vec<(u64, usize)> = Vec::with_capacity(init_cap);
        let mut unique_arena: Vec<u8> = Vec::with_capacity(init_cap.saturating_mul(16));
        let mut remap: Vec<u32> = Vec::with_capacity(n);
        let mut prev_cid: Option<u32> = None;

        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let (out_slice, skipped) = extract_prefix_delim_row(
                view,
                row,
                pattern,
                token_meta,
                &nl_matcher,
                &mut scratch,
                reservation,
            )?;
            if skipped > 0 {
                early_stopped_rows += 1;
                tail_tokens_skipped += skipped;
            }
            if let Some(pcid) = prev_cid
                && arena_slice(&unique_entries, &unique_arena, pcid as usize) == out_slice
            {
                remap.push(pcid);
                continue;
            }
            let h = table_hash(hasher.hash_bytes(out_slice));
            if let Some(&cid) = table.find(h, |&cid| {
                arena_slice(&unique_entries, &unique_arena, cid as usize) == out_slice
            }) {
                remap.push(cid);
                prev_cid = Some(cid);
            } else if !budget.accepts(out_slice.len()) {
                // Compaction abort (no remaining savings): pre-admit descriptor
                // buffer, lazy validity bitmap, and exponential payload blocks
                // via `AdmittedVarBinViewBuilder` while replaying `0..row`,
                // then free scratch.
                let mut full_builder =
                    AdmittedVarBinViewBuilder::try_new(DType::Utf8(nullability), n, reservation)?;
                for &cid in &remap {
                    if cid == COMPACT_NULL_ID {
                        full_builder.try_append_null(reservation)?;
                    } else {
                        full_builder.try_append_value(
                            arena_slice(&unique_entries, &unique_arena, cid as usize),
                            reservation,
                        )?;
                    }
                }
                full_builder.try_append_value(out_slice, reservation)?;
                drop(table);
                drop(unique_entries);
                drop(unique_arena);
                drop(remap);
                reservation.shrink(budget.scratch.min(reservation.size()));
                for rem_row in (row + 1)..n {
                    if !all_valid && !view.is_valid(rem_row) {
                        full_builder.try_append_null(reservation)?;
                        continue;
                    }
                    let (rem_slice, rem_skipped) = extract_prefix_delim_row(
                        view,
                        rem_row,
                        pattern,
                        token_meta,
                        &nl_matcher,
                        &mut scratch,
                        reservation,
                    )?;
                    if rem_skipped > 0 {
                        early_stopped_rows += 1;
                        tail_tokens_skipped += rem_skipped;
                    }
                    full_builder.try_append_value(rem_slice, reservation)?;
                }
                let scratch_cap = scratch.capacity();
                drop(scratch);
                reservation.shrink(scratch_cap.min(reservation.size()));
                return Ok(Some((
                    CachedEvalResult::Values {
                        values: full_builder.try_finish(reservation)?,
                        compacted: None,
                    },
                    early_stopped_rows,
                    tail_tokens_skipped,
                )));
            } else {
                budget.append(reservation, &mut unique_arena, out_slice)?;
                let cid = budget.insert(
                    reservation,
                    &mut table,
                    &mut unique_entries,
                    h,
                    unique_arena.len(),
                )?;
                remap.push(cid);
                prev_cid = Some(cid);
            }
        }

        let unique_len = unique_entries.len();
        let mut unique_builder = AdmittedVarBinViewBuilder::try_new(
            DType::Utf8(Nullability::NonNullable),
            unique_len,
            reservation,
        )?;
        for ci in 0..unique_len {
            unique_builder
                .try_append_value(arena_slice(&unique_entries, &unique_arena, ci), reservation)?;
        }
        let unique_values = unique_builder.try_finish(reservation)?;
        let remap_bytes = remap.capacity().saturating_mul(size_of::<u32>());
        drop(table);
        drop(unique_entries);
        drop(unique_arena);
        let scratch_cap = scratch.capacity();
        drop(scratch);
        let release_scratch = budget
            .scratch
            .saturating_sub(remap_bytes)
            .saturating_add(scratch_cap);
        reservation.shrink(release_scratch.min(reservation.size()));
        Ok(Some((
            CachedEvalResult::Values {
                values: unique_values.clone(),
                compacted: Some(CompactedDict {
                    remap: Arc::new(remap),
                    unique_values,
                }),
            },
            early_stopped_rows,
            tail_tokens_skipped,
        )))
    };
    if compact_group_key && let Some(result) = CompactionBudget::attempt(n, reservation, compact)? {
        return Ok(result);
    }

    let mut scratch = Vec::new();
    let mut early_stopped_rows = 0usize;
    let mut tail_tokens_skipped = 0usize;

    let mut builder = AdmittedVarBinViewBuilder::try_new(DType::Utf8(nullability), n, reservation)?;
    for row in 0..n {
        if !all_valid && !view.is_valid(row) {
            builder.try_append_null(reservation)?;
            continue;
        }
        let (out_slice, skipped) = extract_prefix_delim_row(
            view,
            row,
            pattern,
            token_meta,
            &nl_matcher,
            &mut scratch,
            reservation,
        )?;
        if skipped > 0 {
            early_stopped_rows += 1;
            tail_tokens_skipped += skipped;
        }
        builder.try_append_value(out_slice, reservation)?;
    }
    let scratch_cap = scratch.capacity();
    drop(scratch);
    reservation.shrink(scratch_cap.min(reservation.size()));

    Ok((
        CachedEvalResult::Values {
            values: builder.try_finish(reservation)?,
            compacted: None,
        },
        early_stopped_rows,
        tail_tokens_skipped,
    ))
}

/// Extracts an anchored URL host matching `^https?://(?:www\.)?([^/]+)/.*$`
/// (or without `(?:www\.)?` when `!pattern.strip_www`) from a raw UTF-8 byte
/// slice.
///
/// Returns `(output_slice, matched_span)`:
/// - On match: `output_slice` is the captured host and `matched_span` is
///   `Some((cap_start, slash_pos))`, where `&bytes[..=slash_pos]` is the full
///   matched `scheme://[www.]host/` prefix.
/// - On mismatch: `output_slice` is `bytes` unchanged and `matched_span` is
///   `None`.
///
/// When `check_tail_newline` is `false`, the caller guarantees `bytes`
/// contains no `b'\n'`, skipping any scan of the trailing path bytes.
#[inline]
pub fn extract_prefix_delim_bytes(
    bytes: &[u8],
    pattern: PrefixDelimPattern,
    check_tail_newline: bool,
) -> (&[u8], Option<(usize, usize)>) {
    let host_start = if bytes.starts_with(b"http://") {
        7
    } else if bytes.starts_with(b"https://") {
        8
    } else {
        return (bytes, None);
    };
    let Some(rel) = bytes[host_start..].iter().position(|&b| b == b'/') else {
        return (bytes, None);
    };
    let slash_pos = host_start + rel;
    if slash_pos == host_start {
        return (bytes, None);
    }
    if check_tail_newline && bytes[slash_pos + 1..].contains(&b'\n') {
        return (bytes, None);
    }
    let cap_start = if pattern.strip_www
        && slash_pos - host_start > 4
        && bytes[host_start..host_start + 4] == *b"www."
    {
        host_start + 4
    } else {
        host_start
    };
    (&bytes[cap_start..slash_pos], Some((cap_start, slash_pos)))
}

/// Configuration for [`eval_native_prefix_delim_from_bytes`].
struct PrefixDelimEvalOpts<'a> {
    /// Compiled URL host extraction pattern.
    pattern: PrefixDelimPattern,
    /// Target Arrow output field (used for output nullability).
    output_field: &'a arrow::datatypes::Field,
    /// Whether to fuse low-cardinality GROUP BY dictionary compaction.
    compact_group_key: bool,
    /// Whether individual rows may contain `b'\n'` after the host-closing `'/'`.
    check_tail_newline: bool,
}

/// Evaluates [`PrefixDelimPattern`] natively over a contiguous [`FlatDict`]
/// with a single whole-buffer newline check and sorted-run prefix memoization,
/// reserving scratch and output capacity on `reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
pub(super) fn eval_native_prefix_delim_flat(
    flat: &crate::storage::file_cache::FlatDict,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<CachedEvalResult> {
    let opts = PrefixDelimEvalOpts {
        pattern,
        output_field,
        compact_group_key,
        check_tail_newline: flat.bytes.contains(&b'\n'),
    };
    eval_native_prefix_delim_from_bytes(
        flat.len(),
        true,
        |_| true,
        |row| {
            let code = u32::try_from(row).expect("FlatDict row index fits in u32");
            flat.get_bytes(code).unwrap_or(&[])
        },
        &opts,
        reservation,
    )
}

/// Evaluates [`PrefixDelimPattern`] natively over a [`VarBinViewArray`] with
/// sorted-run prefix memoization and full null preservation, reserving scratch
/// and output capacity on `reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or a [`DataFusionError`] if
/// reading validity fails or compacted dictionary cardinality exceeds `u32::MAX`.
pub fn eval_native_prefix_delim_varbinview(
    vbv: &VarBinViewArray,
    pattern: PrefixDelimPattern,
    output_field: &arrow::datatypes::Field,
    compact_group_key: bool,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<CachedEvalResult> {
    let n = vbv.len();
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = validity.all_true();
    let opts = PrefixDelimEvalOpts {
        pattern,
        output_field,
        compact_group_key,
        check_tail_newline: true,
    };
    eval_native_prefix_delim_from_bytes(
        n,
        all_valid,
        |row| validity.value(row),
        |row| varbinview_bytes_at(vbv, row),
        &opts,
        reservation,
    )
}

/// Shared prefix-memoized host extractor over any random-access UTF-8 byte
/// dictionary (`FlatDict` or `VarBinViewArray`), fusing `FlatTagTable`
/// compaction when group keys benefit from remapping.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating.
/// Adjacent dictionary entries sharing the same `scheme://[www.]host/` prefix
/// (the common case on sorted URL dictionaries) reuse the previous compacted
/// ID or host slice directly without re-scanning, re-hashing, or probing the
/// hash table.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot satisfy scratch or output allocations, or [`DataFusionError::Execution`]
/// if compacted dictionary cardinality exceeds `u32::MAX`.
fn eval_native_prefix_delim_from_bytes<'a>(
    n: usize,
    all_valid: bool,
    is_valid: impl Fn(usize) -> bool,
    get_bytes: impl Fn(usize) -> &'a [u8],
    opts: &PrefixDelimEvalOpts<'_>,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<CachedEvalResult> {
    let pattern = opts.pattern;
    let check_tail_newline = opts.check_tail_newline;
    let nullability = if opts.output_field.is_nullable() || !all_valid {
        Nullability::Nullable
    } else {
        Nullability::NonNullable
    };

    let compact = |mut budget: CompactionBudget| {
        let init_cap = budget.capacity;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut unique_entries: Vec<(u64, usize)> = Vec::with_capacity(init_cap);
        let mut unique_arena: Vec<u8> = Vec::with_capacity(init_cap.saturating_mul(16));
        let mut remap: Vec<u32> = Vec::with_capacity(n);
        // Memoized `(prev_row, prefix_len, prev_cid)` for the last matched URL prefix.
        let mut prev_match: Option<(usize, usize, u32)> = None;
        let mut prev_cid: Option<u32> = None;

        for row in 0..n {
            if !all_valid && !is_valid(row) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let bytes = get_bytes(row);
            if let Some((prev_row, prefix_len, pcid)) = prev_match {
                let prev_prefix = &get_bytes(prev_row)[..prefix_len];
                if bytes.len() >= prefix_len
                    && bytes[..prefix_len] == *prev_prefix
                    && (!check_tail_newline || !bytes[prefix_len..].contains(&b'\n'))
                {
                    remap.push(pcid);
                    continue;
                }
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
            if let Some(pcid) = prev_cid
                && arena_slice(&unique_entries, &unique_arena, pcid as usize) == out_slice
            {
                remap.push(pcid);
                if let Some((_, slash_pos)) = matched_span {
                    prev_match = Some((row, slash_pos + 1, pcid));
                }
                continue;
            }
            let h = table_hash(hasher.hash_bytes(out_slice));
            let cid = if let Some(&existing_cid) = table.find(h, |&cid| {
                arena_slice(&unique_entries, &unique_arena, cid as usize) == out_slice
            }) {
                existing_cid
            } else if !budget.accepts(out_slice.len()) {
                // Compaction abort (no remaining savings): pre-admit descriptor
                // buffer, lazy validity bitmap, and exponential payload blocks
                // via `AdmittedVarBinViewBuilder` while replaying `0..row`,
                // then free scratch.
                let mut full_builder =
                    AdmittedVarBinViewBuilder::try_new(DType::Utf8(nullability), n, reservation)?;
                for &cid in &remap {
                    if cid == COMPACT_NULL_ID {
                        full_builder.try_append_null(reservation)?;
                    } else {
                        full_builder.try_append_value(
                            arena_slice(&unique_entries, &unique_arena, cid as usize),
                            reservation,
                        )?;
                    }
                }
                full_builder.try_append_value(out_slice, reservation)?;
                drop(table);
                drop(unique_entries);
                drop(unique_arena);
                drop(remap);
                reservation.shrink(budget.scratch.min(reservation.size()));
                let mut rem_prev: Option<(usize, usize, usize)> =
                    matched_span.map(|(cs, sp)| (row, cs, sp));
                for rem_row in (row + 1)..n {
                    if !all_valid && !is_valid(rem_row) {
                        full_builder.try_append_null(reservation)?;
                        continue;
                    }
                    let rem_bytes = get_bytes(rem_row);
                    if let Some((prev_row, cap_start, slash_pos)) = rem_prev {
                        let prefix_len = slash_pos + 1;
                        let prev_prefix = &get_bytes(prev_row)[..prefix_len];
                        if rem_bytes.len() >= prefix_len
                            && rem_bytes[..prefix_len] == *prev_prefix
                            && (!check_tail_newline || !rem_bytes[prefix_len..].contains(&b'\n'))
                        {
                            let host = &rem_bytes[cap_start..slash_pos];
                            full_builder.try_append_value(host, reservation)?;
                            continue;
                        }
                    }
                    let (rem_slice, rem_span) =
                        extract_prefix_delim_bytes(rem_bytes, pattern, check_tail_newline);
                    full_builder.try_append_value(rem_slice, reservation)?;
                    if let Some((cs, sp)) = rem_span {
                        rem_prev = Some((rem_row, cs, sp));
                    }
                }
                return Ok(Some(CachedEvalResult::Values {
                    values: full_builder.try_finish(reservation)?,
                    compacted: None,
                }));
            } else {
                budget.append(reservation, &mut unique_arena, out_slice)?;
                budget.insert(
                    reservation,
                    &mut table,
                    &mut unique_entries,
                    h,
                    unique_arena.len(),
                )?
            };
            remap.push(cid);
            prev_cid = Some(cid);
            if let Some((_, slash_pos)) = matched_span {
                prev_match = Some((row, slash_pos + 1, cid));
            }
        }

        let unique_len = unique_entries.len();
        let mut unique_builder = AdmittedVarBinViewBuilder::try_new(
            DType::Utf8(Nullability::NonNullable),
            unique_len,
            reservation,
        )?;
        for ci in 0..unique_len {
            unique_builder
                .try_append_value(arena_slice(&unique_entries, &unique_arena, ci), reservation)?;
        }
        let unique_values = unique_builder.try_finish(reservation)?;
        let remap_bytes = remap.capacity().saturating_mul(size_of::<u32>());
        drop(table);
        drop(unique_entries);
        drop(unique_arena);
        let release_scratch = budget.scratch.saturating_sub(remap_bytes);
        reservation.shrink(release_scratch.min(reservation.size()));
        Ok(Some(CachedEvalResult::Values {
            values: unique_values.clone(),
            compacted: Some(CompactedDict {
                remap: Arc::new(remap),
                unique_values,
            }),
        }))
    };
    if opts.compact_group_key
        && let Some(result) = CompactionBudget::attempt(n, reservation, compact)?
    {
        return Ok(result);
    }

    let mut builder = AdmittedVarBinViewBuilder::try_new(DType::Utf8(nullability), n, reservation)?;
    let mut prev_match: Option<(usize, usize, usize)> = None;
    for row in 0..n {
        if !all_valid && !is_valid(row) {
            builder.try_append_null(reservation)?;
            continue;
        }
        let bytes = get_bytes(row);
        if let Some((prev_row, cap_start, slash_pos)) = prev_match {
            let prefix_len = slash_pos + 1;
            let prev_prefix = &get_bytes(prev_row)[..prefix_len];
            if bytes.len() >= prefix_len
                && bytes[..prefix_len] == *prev_prefix
                && (!check_tail_newline || !bytes[prefix_len..].contains(&b'\n'))
            {
                let host = &bytes[cap_start..slash_pos];
                builder.try_append_value(host, reservation)?;
                continue;
            }
        }
        let (out_slice, matched_span) =
            extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
        builder.try_append_value(out_slice, reservation)?;
        if let Some((cs, sp)) = matched_span {
            prev_match = Some((row, cs, sp));
        }
    }

    Ok(CachedEvalResult::Values {
        values: builder.try_finish(reservation)?,
        compacted: None,
    })
}

/// Compacts flat and view dictionaries using the same cost as fused extraction.
/// Temporary charges unwind on cancellation, rejection, or decode failure.
///
/// # Errors
///
/// Returns decode errors or invalid dictionary codes. Admission refusal leaves
/// the original values in use.
pub fn try_compact_str_values(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
    reservation: &MemoryReservation,
) -> DataFusionResult<Option<CompactedDict>> {
    let n = values.len();
    if !matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(None);
    }
    CompactionBudget::attempt(n, reservation, |mut budget| {
        let retained = crate::storage::file_cache::extract_retained_flat_dict(values);
        let borrowed_vbv = if retained.is_none() {
            values.as_opt::<VarBinView>()
        } else {
            None
        };
        let owned_vbv = if retained.is_none() && borrowed_vbv.is_none() {
            Some(
                values
                    .clone()
                    .execute::<VarBinViewArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            )
        } else {
            None
        };
        let mask = match (borrowed_vbv.as_ref(), owned_vbv.as_ref()) {
            (Some(array), _) => {
                let validity = array
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if matches!(
                    validity,
                    vortex::array::validity::Validity::NonNullable
                        | vortex::array::validity::Validity::AllValid
                ) {
                    None
                } else {
                    Some(
                        validity
                            .execute_mask(n, ctx)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?,
                    )
                }
            }
            (None, Some(array)) => {
                let validity = array
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if matches!(
                    validity,
                    vortex::array::validity::Validity::NonNullable
                        | vortex::array::validity::Validity::AllValid
                ) {
                    None
                } else {
                    Some(
                        validity
                            .execute_mask(n, ctx)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?,
                    )
                }
            }
            (None, None) => None,
        };
        let bytes_at = |i: usize| {
            if let Some(ref array) = borrowed_vbv {
                let view = &array.views()[i];
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let view_ref = view.as_view();
                    Some(
                        &array.buffer(view_ref.buffer_index as usize).as_slice()
                            [view_ref.as_range()],
                    )
                }
            } else if let Some(ref array) = owned_vbv {
                Some(varbinview_bytes_at(array, i))
            } else {
                retained.as_ref()?.flat().get_bytes(u32::try_from(i).ok()?)
            }
        };
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut table = FlatTagTable::<u32>::with_capacity(budget.capacity);
        let mut entries: Vec<(u64, usize)> = Vec::with_capacity(budget.capacity);
        let mut remap = Vec::with_capacity(n);
        for i in 0..n {
            if mask.as_ref().is_some_and(|m| !m.value(i)) {
                remap.push(COMPACT_NULL_ID);
                continue;
            }
            let bytes = bytes_at(i)
                .ok_or_else(|| DataFusionError::Execution("invalid dictionary index".into()))?;
            let hash = table_hash(hasher.hash_bytes(bytes));
            if let Some(&id) =
                table.find(hash, |&id| bytes_at(entries[id as usize].1) == Some(bytes))
            {
                remap.push(id);
                continue;
            }
            if !budget.accepts(bytes.len()) {
                return Ok(None);
            }
            let id = budget.insert(reservation, &mut table, &mut entries, hash, i)?;
            remap.push(id);
        }
        let dtype = match values.dtype() {
            DType::Binary(_) => DType::Binary(Nullability::NonNullable),
            _ => DType::Utf8(Nullability::NonNullable),
        };
        let mut builder = AdmittedVarBinViewBuilder::try_new(dtype, entries.len(), reservation)?;
        for &(_, i) in &entries {
            let bytes = bytes_at(i)
                .ok_or_else(|| DataFusionError::Execution("invalid dictionary index".into()))?;
            builder.try_append_value(bytes, reservation)?;
        }
        let remap_bytes = remap.capacity().saturating_mul(size_of::<u32>());
        drop(table);
        drop(entries);
        // The remap stays on the original reservation across publication.
        reservation.shrink(budget.scratch - remap_bytes);
        Ok(Some(CompactedDict {
            remap: Arc::new(remap),
            unique_values: builder.try_finish(reservation)?,
        }))
    })
}

/// Memory-pool-admitted byte buffer passed to derived dictionary transforms.
///
/// Every capacity growth is admitted against the query [`MemoryReservation`]
/// before the underlying `Vec<u8>` reallocates, so an expanding transform on a
/// short input is refused before allocating the expanded buffer.
pub struct AdmittedByteScratch<'a> {
    /// Underlying byte buffer owned by [`try_eval_derived_str_values`].
    buf: &'a mut Vec<u8>,
    /// Query memory reservation governing capacity growth.
    reservation: &'a MemoryReservation,
    /// Capacity bytes currently accounted for on `reservation`.
    charged_cap: &'a mut usize,
}

impl AdmittedByteScratch<'_> {
    /// Returns the number of bytes written to the scratch buffer.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Returns `true` if no bytes have been written to the scratch buffer.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Returns the current allocated capacity of the backing byte buffer.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Admits and reserves capacity for at least `additional` more bytes before
    /// reallocating the backing buffer.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] without growing the
    /// underlying buffer if the peak reallocation exceeds the memory pool.
    #[inline]
    pub fn try_reserve(&mut self, additional: usize) -> DataFusionResult<()> {
        let (peak, old) = vec_realloc_peak_and_replaced(self.buf, additional);
        if peak == 0 {
            return Ok(());
        }
        self.reservation.try_grow(peak)?;
        self.buf.reserve(additional);
        if old > 0 {
            self.reservation.shrink(old.min(self.reservation.size()));
        }
        let actual_cap = self.buf.capacity();
        let net_charged = self.charged_cap.saturating_add(peak).saturating_sub(old);
        if actual_cap > net_charged {
            let extra = actual_cap - net_charged;
            if let Err(err) = self.reservation.try_grow(extra) {
                *self.charged_cap = net_charged;
                return Err(err);
            }
            *self.charged_cap = actual_cap;
        } else {
            let excess = net_charged - actual_cap;
            if excess > 0 {
                self.reservation.shrink(excess.min(self.reservation.size()));
            }
            *self.charged_cap = actual_cap;
        }
        Ok(())
    }

    /// Appends a single byte after admitting any required capacity growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] before growing the
    /// backing buffer if the pool refuses the reallocation.
    #[inline]
    pub fn push(&mut self, byte: u8) -> DataFusionResult<()> {
        self.try_reserve(1)?;
        self.buf.push(byte);
        Ok(())
    }

    /// Appends `bytes` after admitting any required capacity growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] before growing the
    /// backing buffer if the pool refuses the reallocation.
    #[inline]
    pub fn extend_from_slice(&mut self, bytes: &[u8]) -> DataFusionResult<()> {
        self.try_reserve(bytes.len())?;
        self.buf.extend_from_slice(bytes);
        Ok(())
    }
}

/// Output of [`try_eval_derived_str_values`], reporting both the evaluated
/// dictionary representation and exact distinct / evaluated counts.
pub struct DerivedStrEval {
    /// Derived string or binary dictionary values (either compacted unique
    /// values when `compacted` is `Some`, or the plain derived array).
    pub values: VortexArrayRef,
    /// Optional compacted remap when deduplication saves view descriptor bytes.
    pub compacted: Option<CompactedDict>,
    /// Exact number of distinct non-null derived values (computed in O(n)).
    pub distinct_count: usize,
    /// Number of non-null input dictionary codes evaluated.
    pub evaluated_codes: usize,
}

/// Evaluates a derived byte transform over `values` into an admitted
/// [`VarBinViewArray`], attempts dictionary compaction via
/// [`try_compact_str_values`], and computes the exact distinct value count in
/// O(n) linear time even when compaction is intentionally declined.
///
/// The transform writes into an [`AdmittedByteScratch`] that admits every
/// capacity growth against `reservation` before reallocating the scratch
/// buffer.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any scratch, output, or
/// distinct-counting allocation exceeds `reservation`'s memory pool, or
/// [`DataFusionError::External`] if Vortex validity execution fails.
pub fn try_eval_derived_str_values(
    values: &VarBinViewArray,
    mut transform: impl FnMut(&[u8], &mut AdmittedByteScratch<'_>) -> DataFusionResult<()>,
    reservation: &MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<DerivedStrEval> {
    const INIT_ARENA_CAP: usize = 64;
    const INIT_SCRATCH_CAP: usize = 64;
    let n = values.len();
    let validity = values
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mask = if matches!(
        validity,
        vortex::array::validity::Validity::NonNullable
            | vortex::array::validity::Validity::AllValid
    ) {
        None
    } else {
        Some(
            validity
                .execute_mask(n, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        )
    };
    let all_valid = mask.as_ref().is_none_or(Mask::all_true);
    let nullability = if all_valid {
        Nullability::NonNullable
    } else {
        Nullability::Nullable
    };
    let dtype = match values.dtype() {
        DType::Binary(_) => DType::Binary(nullability),
        _ => DType::Utf8(nullability),
    };

    // Single-pass derived evaluation + O(n) distinct counting with fully admitted scratch.
    let initial_reserved = reservation.size();
    let mut builder = AdmittedVarBinViewBuilder::try_new(dtype, n, reservation)?;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let init_cap = n.clamp(8, 64);
    let init_tbl_bytes = estimate_flat_tag_table_bytes(init_cap);
    let init_entries_bytes = init_cap.saturating_mul(size_of::<(u64, usize)>());
    let mut scratch_bytes = init_tbl_bytes
        .saturating_add(init_entries_bytes)
        .saturating_add(INIT_ARENA_CAP);
    let mut scratch_cap_charged = INIT_SCRATCH_CAP;
    reservation.try_grow(scratch_bytes.saturating_add(scratch_cap_charged))?;
    let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
    let mut entries: Vec<(u64, usize)> = Vec::with_capacity(init_cap);
    let mut arena: Vec<u8> = Vec::with_capacity(INIT_ARENA_CAP);
    let mut scratch: Vec<u8> = Vec::with_capacity(INIT_SCRATCH_CAP);
    let mut evaluated_codes = 0usize;
    let eval_loop_res: DataFusionResult<()> = (|| {
        for code in 0..n {
            if let Some(ref m) = mask
                && !m.value(code)
            {
                builder.try_append_null(reservation)?;
                continue;
            }
            evaluated_codes += 1;
            let src = varbinview_bytes_at(values, code);
            scratch.clear();
            let mut admitted_scratch = AdmittedByteScratch {
                buf: &mut scratch,
                reservation,
                charged_cap: &mut scratch_cap_charged,
            };
            transform(src, &mut admitted_scratch)?;
            builder.try_append_value(&scratch, reservation)?;

            let h = table_hash(hasher.hash_bytes(&scratch));
            let found = table
                .find(h, |&eid| {
                    let idx = eid as usize;
                    entries[idx].0 == h && arena_slice(&entries, &arena, idx) == scratch.as_slice()
                })
                .is_some();
            if !found {
                let id = u32::try_from(entries.len()).map_err(|_| {
                    DataFusionError::Execution("dictionary distinct count exceeds u32".into())
                })?;
                let (a_peak, a_old) = vec_realloc_peak_and_replaced(&arena, scratch.len());
                let (e_peak, e_old) = vec_realloc_peak_and_replaced(&entries, 1);
                let t_peak = flat_tag_table_next_growth_peak(&table);
                let t_old = if t_peak == 0 {
                    0
                } else {
                    table.allocation_size()
                };
                let growth = a_peak.saturating_add(e_peak).saturating_add(t_peak);
                let replaced = a_old.saturating_add(e_old).saturating_add(t_old);
                if growth > 0 {
                    reservation.try_grow(growth)?;
                    scratch_bytes = scratch_bytes
                        .saturating_add(growth)
                        .saturating_sub(replaced);
                }
                arena.extend_from_slice(&scratch);
                entries.push((h, arena.len()));
                table.insert_unique(h, id, |&eid| entries[eid as usize].0);
                if replaced > 0 {
                    reservation.shrink(replaced.min(reservation.size()));
                }
            }
        }
        Ok(())
    })();
    let distinct_count = entries.len();
    drop(table);
    drop(entries);
    drop(arena);
    drop(scratch);
    let total_scratch_charged = scratch_bytes.saturating_add(scratch_cap_charged);
    if total_scratch_charged > 0 {
        reservation.shrink(total_scratch_charged.min(reservation.size()));
    }
    if let Err(err) = eval_loop_res {
        drop(builder);
        let excess = reservation.size().saturating_sub(initial_reserved);
        if excess > 0 {
            reservation.shrink(excess);
        }
        return Err(err);
    }
    let derived_arr = builder.try_finish(reservation)?;
    // Only invoke compaction when `distinct * 16 + n * 4 < n * 16` can actually save views.
    let worth_compacting = distinct_count
        .saturating_mul(16)
        .saturating_add(n.saturating_mul(4))
        < n.saturating_mul(16);
    if worth_compacting && let Some(c) = try_compact_str_values(&derived_arr, ctx, reservation)? {
        let unique_values = c.unique_values.clone();
        return Ok(DerivedStrEval {
            values: unique_values,
            compacted: Some(c),
            distinct_count,
            evaluated_codes,
        });
    }
    Ok(DerivedStrEval {
        values: derived_arr,
        compacted: None,
        distinct_count,
        evaluated_codes,
    })
}

/// Evaluates [`PrefixDelimPattern`] over a specified sequence of dictionary
/// `codes` (supporting sparse subsets and out-of-order access) on `vbv`,
/// producing a compacted dictionary whose `remap` covers `0..vbv.len()` with
/// `COMPACT_NULL_ID` for any unvisited or null code.
///
/// Prefix memoization tracks only the immediately preceding matched code and
/// resets on any unmatched or null entry so out-of-order access never reuses a
/// stale host across an intervening unmatched URL.
///
/// Returns `(CachedEvalResult, evaluated_codes)` where `evaluated_codes` is the
/// count of non-null visited codes actually evaluated.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any remap, deduplication,
/// or output allocation exceeds `reservation`'s memory pool, or
/// [`DataFusionError::External`] if Vortex validity execution fails.
pub fn eval_native_prefix_delim_varbinview_codes(
    vbv: &VarBinViewArray,
    codes: &[u32],
    pattern: PrefixDelimPattern,
    _output_field: &arrow::datatypes::Field,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(CachedEvalResult, usize)> {
    let n = vbv.len();
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mask = validity
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = mask.all_true();

    let remap_bytes = n.saturating_mul(size_of::<u32>());
    let init_cap = codes.len().clamp(8, 256);
    let init_tbl = estimate_flat_tag_table_bytes(init_cap);
    let init_entries = init_cap.saturating_mul(size_of::<(u64, usize)>());
    let init_scratch = init_tbl.saturating_add(init_entries);
    reservation.try_grow(remap_bytes.saturating_add(init_scratch))?;
    let mut remap = vec![COMPACT_NULL_ID; n];

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
    let mut unique_entries: Vec<(u64, usize)> = Vec::with_capacity(init_cap);
    let mut unique_arena: Vec<u8> = Vec::new();
    let mut scratch_bytes = init_scratch;

    let mut prev_match: Option<(usize, usize, u32)> = None;
    let mut evaluated_codes = 0usize;

    for &raw_code in codes {
        let row = raw_code as usize;
        if row >= n || (!all_valid && !mask.value(row)) {
            prev_match = None;
            continue;
        }
        evaluated_codes += 1;
        let bytes = varbinview_bytes_at(vbv, row);
        if let Some((prev_row, slash_pos, prev_cid)) = prev_match {
            let prefix_len = slash_pos + 1;
            let prev_prefix = &varbinview_bytes_at(vbv, prev_row)[..prefix_len];
            if bytes.len() >= prefix_len
                && bytes[..prefix_len] == *prev_prefix
                && !bytes[prefix_len..].contains(&b'\n')
            {
                remap[row] = prev_cid;
                continue;
            }
        }
        let (out_slice, matched_span) = extract_prefix_delim_bytes(bytes, pattern, true);
        let h = table_hash(hasher.hash_bytes(out_slice));
        let cid = if let Some(&existing_cid) = table.find(h, |&ci| {
            let idx = ci as usize;
            unique_entries[idx].0 == h
                && arena_slice(&unique_entries, &unique_arena, idx) == out_slice
        }) {
            existing_cid
        } else {
            let (a_peak, a_old) = vec_realloc_peak_and_replaced(&unique_arena, out_slice.len());
            if a_peak > 0 {
                reservation.try_grow(a_peak)?;
                scratch_bytes = scratch_bytes.saturating_add(a_peak).saturating_sub(a_old);
            }
            unique_arena.extend_from_slice(out_slice);
            if a_old > 0 {
                reservation.shrink(a_old.min(reservation.size()));
            }
            let end = unique_arena.len();

            let new_id = u32::try_from(unique_entries.len()).map_err(|_| {
                DataFusionError::Execution("compacted dictionary length exceeds u32".into())
            })?;
            let (e_peak, e_old) = vec_realloc_peak_and_replaced(&unique_entries, 1);
            let t_peak = flat_tag_table_next_growth_peak(&table);
            let t_old = if t_peak == 0 {
                0
            } else {
                table.allocation_size()
            };
            let growth = e_peak.saturating_add(t_peak);
            let replaced = e_old.saturating_add(t_old);
            if growth > 0 {
                reservation.try_grow(growth)?;
                scratch_bytes = scratch_bytes
                    .saturating_add(growth)
                    .saturating_sub(replaced);
            }
            unique_entries.push((h, end));
            table.insert_unique(h, new_id, |&ci| unique_entries[ci as usize].0);
            if replaced > 0 {
                reservation.shrink(replaced.min(reservation.size()));
            }
            new_id
        };
        remap[row] = cid;
        prev_match = matched_span.map(|(_, sp)| (row, sp, cid));
    }

    let unique_len = unique_entries.len();
    let mut unique_builder = AdmittedVarBinViewBuilder::try_new(
        DType::Utf8(Nullability::NonNullable),
        unique_len,
        reservation,
    )?;
    for ci in 0..unique_len {
        unique_builder
            .try_append_value(arena_slice(&unique_entries, &unique_arena, ci), reservation)?;
    }
    let unique_values = unique_builder.try_finish(reservation)?;
    drop(table);
    drop(unique_entries);
    drop(unique_arena);
    if scratch_bytes > 0 {
        reservation.shrink(scratch_bytes.min(reservation.size()));
    }
    Ok((
        CachedEvalResult::Values {
            values: unique_values.clone(),
            compacted: Some(CompactedDict {
                remap: Arc::new(remap),
                unique_values,
            }),
        },
        evaluated_codes,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::session::VortexSession;

    use super::try_eval_derived_str_values;

    #[test]
    fn expanding_derived_transform_refused_before_allocating() {
        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let short_vbv = VarBinViewArray::from_iter_str(["a"]);

        // Tight pool fits initial builder/table/arena/64B scratch, not a 64 KiB expansion.
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
        let res = MemoryConsumer::new("derived_expand_slice_test").register(&pool);

        // 1. `extend_from_slice` refuses before growing the scratch Vec.
        let payload = vec![b'x'; 65_536];
        let mut observed_cap_after_err = usize::MAX;
        let err = try_eval_derived_str_values(
            &short_vbv,
            |_src, out| {
                let r = out.extend_from_slice(&payload);
                observed_cap_after_err = out.capacity();
                r
            },
            &res,
            &mut ctx,
        );
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert!(
            observed_cap_after_err <= 64,
            "scratch buffer must not grow before admission, cap={observed_cap_after_err}"
        );
        assert_eq!(
            res.size(),
            0,
            "failed eval must release all scratch charges"
        );

        // 2. Byte-by-byte `push` refuses before allocating past the pool limit.
        let mut pushed = 0usize;
        let mut cap_on_push_err = usize::MAX;
        let err = try_eval_derived_str_values(
            &short_vbv,
            |_src, out| {
                for _ in 0..65_536 {
                    if let Err(e) = out.push(b'y') {
                        cap_on_push_err = out.capacity();
                        return Err(e);
                    }
                    pushed += 1;
                }
                Ok(())
            },
            &res,
            &mut ctx,
        );
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert!(
            pushed < 4096 && cap_on_push_err < 4096,
            "push expansion must stop before exceeding pool: pushed={pushed}, cap={cap_on_push_err}"
        );
        assert_eq!(res.size(), 0);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }
}
