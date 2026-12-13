/// Dispatches a `DType::Primitive` array through [`PreparedPrimitive`] into
/// `span_ctx.scratch`, returning `Ok(true)` if consumed.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_primitive_dispatch(
    sliced: &VortexArrayRef,
    ptype: PType,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<i64>(sliced.len());
    let _ = reserve_temp_decode(span_ctx.scratch_res, prep_aux_bytes)?;
    let cur_scratch_bytes = span_ctx.scratch.allocated_bytes();
    match (ptype, &mut *span_ctx.state) {
        (PType::I8, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i8,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i8>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I16, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i16,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i16>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I32, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i32,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i32>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I64, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i64,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i64>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U8, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u8,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u8>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U16, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u16,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u16>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U32, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u32,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u32>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U64, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u64,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u64>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        _ => Ok(false),
    }
}

/// Consumes one peeled Vortex column span in Pass 1, preferring
/// [`PreparedPrimitive`] zero-Arrow tiles, direct `Dict`/`RunEnd` decoders, and
/// canonical Vortex array execution so primitive, temporal, dictionary, string,
/// and boolean columns never fall back to generic Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass1_column_span(
    col_leaf: VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<()> {
    let span_prev_reserved = span_ctx.scratch_res.reserved();
    let span_scratch_before = span_ctx.scratch.allocated_bytes();
    let unwrapped = unwrap_or_exec_prim_extension(col_leaf, span_ctx.ctx, span_ctx.scratch_res)?;
    let sliced = if span_off == 0 && span_len == unwrapped.len() {
        unwrapped
    } else {
        unwrapped
            .slice(span_off..span_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };

    if let DType::Primitive(ptype, _) = *sliced.dtype() {
        if try_pass1_prepared_primitive_dispatch(&sliced, ptype, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        if try_pass1_dict_primitive(&sliced, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        if try_pass1_run_end_primitive(&sliced, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        // Other Vortex primitive encodings (Filter, Masked, ALP, Pco, Delta,
        // ZigZag, Sequence, Sparse): pre-admit canonical buffer bytes, execute
        // directly to Vortex `PrimitiveArray`, and stream through
        // `PreparedPrimitive` tiles into `ScalarTileScratch` without crossing
        // into Arrow conversion.
        let est_bytes = sliced
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(sliced.len().div_ceil(8));
        let _ = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
        let prim = sliced
            .clone()
            .execute::<PrimitiveArray>(span_ctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let consumed =
            try_pass1_prepared_primitive_dispatch(&prim.into_array(), ptype, &ancestor, span_ctx)?;
        release_temp_decode(
            span_ctx.scratch_res,
            span_prev_reserved,
            span_scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        if consumed {
            return Ok(());
        }
    } else if matches!(*span_ctx.state, Pass1WorkerState::Bytes { .. }) {
        if try_pass1_dict_bytes(&sliced, &ancestor, span_ctx)?
            || try_pass1_varbinview_bytes(&sliced, &ancestor, span_ctx)?
        {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
    } else if matches!(*span_ctx.state, Pass1WorkerState::Bool { .. })
        && try_pass1_bool(&sliced, &ancestor, span_ctx)?
    {
        release_temp_decode(
            span_ctx.scratch_res,
            span_prev_reserved,
            span_scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(());
    }
    release_temp_decode(
        span_ctx.scratch_res,
        span_prev_reserved,
        span_scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );

    // Single-column Arrow fallback (only reachable for unsupported dtypes).
    if let Some(d) = span_ctx.diag {
        d.pass1_arrow_fallbacks.add(1);
        d.generic_decode_spans.add(1);
    }
    let arrow_arr = sliced
        .execute_arrow(None, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match &ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(span_len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    ingest_pass1_arrow_array(
        arrow_arr.as_ref(),
        ancestor_mask.as_ref(),
        span_ctx.state,
        span_ctx.cancel,
    )
}

/// Prepared-tile Pass-1 bare run-collapsing ingestion for signed integer columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    scatter: &mut Pass1PrimScatter<i64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    (cancel, diag): (Option<&CancellationToken>, Option<&TwoPassDiagCounters>),
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut prev: Option<i64> = None;
    let mut run_dup = false;

    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if let Some(d) = diag {
            d.pass1_prepared_tiles.add(1);
        }
        match tile.validity {
            TileValidity::AllNull => {
                if let Some(p) = prev.take() {
                    scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    scatter.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if !is_valid {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                        continue;
                    }
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
        }
        row = end;
    }
    if let Some(p) = prev {
        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
    }
    Ok(true)
}

/// Prepared-tile Pass-1 bare run-collapsing ingestion for unsigned integer
/// columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    scatter: &mut Pass1PrimScatter<u64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    (cancel, diag): (Option<&CancellationToken>, Option<&TwoPassDiagCounters>),
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut prev: Option<u64> = None;
    let mut run_dup = false;

    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if let Some(d) = diag {
            d.pass1_prepared_tiles.add(1);
        }
        match tile.validity {
            TileValidity::AllNull => {
                if let Some(p) = prev.take() {
                    scatter.record_run(p, p, run_dup)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    scatter.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p, run_dup)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if !is_valid {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p, run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                        continue;
                    }
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p, run_dup)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
        }
        row = end;
    }
    if let Some(p) = prev {
        scatter.record_run(p, p, run_dup)?;
    }
    Ok(true)
}

/// Ingests one Arrow scalar column into bare Pass 1 with borrowed probes,
/// consecutive-run collapsing, and periodic cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow type, state mismatch,
/// cancellation, or memory exhaustion.
fn ingest_pass1_arrow_array(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    state: &mut Pass1WorkerState,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let len = array.len();
    match state {
        Pass1WorkerState::I64(scatter) => {
            let mut prev: Option<i64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                        run_dup = false;
                    }
                    scatter.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                    }
                    BorrowedKeyVal::Int64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                            }
                            prev = Some(v);
                            run_dup = false;
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 I64 state received {other:?}"
                        )));
                    }
                }
            }
            if let Some(p) = prev {
                scatter.record_run(p, p.cast_unsigned(), run_dup)?;
            }
            Ok(())
        }
        Pass1WorkerState::U64(scatter) => {
            let mut prev: Option<u64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        scatter.record_run(p, p, run_dup)?;
                        run_dup = false;
                    }
                    scatter.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p, run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                    }
                    BorrowedKeyVal::UInt64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                scatter.record_run(p, p, run_dup)?;
                            }
                            prev = Some(v);
                            run_dup = false;
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 U64 state received {other:?}"
                        )));
                    }
                }
            }
            if let Some(p) = prev {
                scatter.record_run(p, p, run_dup)?;
            }
            Ok(())
        }
        Pass1WorkerState::Bool {
            false_state,
            true_state,
            has_null,
            ..
        } => {
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    *has_null = true;
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => *has_null = true,
                    BorrowedKeyVal::Bool(b) => {
                        if b {
                            *true_state = true_state.saturating_add(1).min(2);
                        } else {
                            *false_state = false_state.saturating_add(1).min(2);
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 Bool state received {other:?}"
                        )));
                    }
                }
            }
            Ok(())
        }
        Pass1WorkerState::Bytes {
            shards,
            part_mask,
            hasher,
        } => {
            let mask = *part_mask;
            let mut last_slot: Option<(usize, usize)> = None;
            let mut last_bytes: Option<&[u8]> = None;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    last_slot = None;
                    last_bytes = None;
                    shards[0].record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        last_slot = None;
                        last_bytes = None;
                        shards[0].record_null();
                    }
                    BorrowedKeyVal::Bytes(b) => {
                        if let (Some((part, slot)), Some(prev_b)) = (last_slot, last_bytes)
                            && prev_b == b
                        {
                            shards[part].mark_slot_dup(slot);
                            continue;
                        }
                        let h = HashedStringKey::hash_bytes(b, hasher);
                        let part = partition_for_hash(h, mask);
                        let slot = shards[part].record_bytes_with_hash(b, h)?;
                        last_slot = Some((part, slot));
                        last_bytes = Some(b);
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 Bytes state received {other:?}"
                        )));
                    }
                }
            }
            Ok(())
        }
    }
}

// ============================================================================
// Pass 2: Parallel scalar-probe-first survivor-only + compact CompositeGroupTable
// ============================================================================

/// Conservative physical byte estimate for a SwissTable-backed [`HashMap<K, V>`]
/// with logical capacity `cap` (`buckets = max(16, ceil(8 * cap / 7)).next_power_of_two()`,
/// plus 16 trailing SIMD control bytes).
#[inline]
#[must_use]
fn estimate_hashmap_bytes<K, V>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(16)
        .next_power_of_two();
    buckets
        .saturating_mul(size_of::<(K, V)>().saturating_add(1))
        .saturating_add(16)
}

/// Bitmask for polling cancellation every 256 dictionary registrations during
/// cross-worker and winner compaction merges.
const DICT_CANCEL_POLL_MASK: usize = 255;

/// Zero-allocation borrowed scalar or composite column value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BorrowedKeyVal<'a> {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Bytes(&'a [u8]),
    /// Dictionary-encoded string/binary component carrying zero-copy borrowed
    /// bytes plus its `(dict_slot, code)` representative in the worker's
    /// [`DictRegistry`].
    DictBytes {
        bytes: &'a [u8],
        dict_slot: u32,
        code: u32,
    },
}

/// Compact string/binary key component stored in [`CompositeGroupTable`] and
/// [`WinningRows`].
///
/// Dictionary-encoded columns store a zero-copy `(dict_slot, code)` handle
/// plus cached 64-bit hash, consuming zero [`StringArena`] bytes during Pass-2
/// aggregation and merge until Top-K winners are materialized at emission.
#[derive(Debug, Clone, Copy)]
enum CompactBytesKey {
    /// Inline (`<= 12 B`) or [`StringArena`]-backed key.
    Arena(HashedStringKey),
    /// Zero-copy dictionary representative referencing `DictRegistry[dict_slot][code]`.
    Dict {
        hash: u64,
        dict_slot: u32,
        code: u32,
    },
}

impl CompactBytesKey {
    /// Returns the cached 64-bit content hash for this key.
    #[inline]
    const fn hash(self) -> u64 {
        match self {
            Self::Arena(k) => k.hash(),
            Self::Dict { hash, .. } => hash,
        }
    }

    /// Borrows the exact raw byte slice for this key without heap allocation.
    #[inline]
    fn as_bytes<'a>(
        self,
        arena: &'a StringArena,
        dicts: &'a DictRegistry,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
    ) -> &'a [u8] {
        match self {
            Self::Arena(k) => k.as_bytes(arena, inline_buf),
            Self::Dict {
                dict_slot, code, ..
            } => dicts
                .get(dict_slot)
                .get_opt_bytes(code)
                .ok()
                .flatten()
                .unwrap_or(&[]),
        }
    }

    /// Returns `true` when this stored key equals raw `bytes`.
    #[inline]
    fn eq_raw_bytes(self, bytes: &[u8], arena: &StringArena, dicts: &DictRegistry) -> bool {
        match self {
            Self::Arena(k) => k.eq_raw_bytes(bytes, arena),
            Self::Dict {
                dict_slot, code, ..
            } => dicts
                .get(dict_slot)
                .get_opt_bytes(code)
                .ok()
                .flatten()
                .is_some_and(|b| b == bytes),
        }
    }
}

/// Columnar storage for one key column inside [`CompositeGroupTable`].
enum CompactKeyCol {
    Int64(Vec<Option<i64>>),
    UInt64(Vec<Option<u64>>),
    Bool(Vec<Option<bool>>),
    Bytes(Vec<Option<CompactBytesKey>>),
}

/// Borrowed backing stores (`StringArena` + `DictRegistry`) for
/// resolving [`CompactBytesKey`] values during cross-table equality
/// comparisons.
#[derive(Clone, Copy)]
struct KeyBacking<'a> {
    arena: &'a StringArena,
    dicts: &'a DictRegistry,
}

impl CompactKeyCol {
    /// Creates an empty column store for `family`.
    fn new(family: ScalarKeyFamily) -> Self {
        match family {
            ScalarKeyFamily::I64 => Self::Int64(Vec::new()),
            ScalarKeyFamily::U64 => Self::UInt64(Vec::new()),
            ScalarKeyFamily::Bool => Self::Bool(Vec::new()),
            ScalarKeyFamily::Bytes => Self::Bytes(Vec::new()),
        }
    }

    /// Creates an empty column store with pre-allocated capacity `cap` for
    /// `family`.
    fn with_capacity(family: ScalarKeyFamily, cap: usize) -> Self {
        match family {
            ScalarKeyFamily::I64 => Self::Int64(Vec::with_capacity(cap)),
            ScalarKeyFamily::U64 => Self::UInt64(Vec::with_capacity(cap)),
            ScalarKeyFamily::Bool => Self::Bool(Vec::with_capacity(cap)),
            ScalarKeyFamily::Bytes => Self::Bytes(Vec::with_capacity(cap)),
        }
    }

    /// Returns the logical [`ScalarKeyFamily`] of this column.
    #[inline]
    const fn family(&self) -> ScalarKeyFamily {
        match self {
            Self::Int64(_) => ScalarKeyFamily::I64,
            Self::UInt64(_) => ScalarKeyFamily::U64,
            Self::Bool(_) => ScalarKeyFamily::Bool,
            Self::Bytes(_) => ScalarKeyFamily::Bytes,
        }
    }

    /// Returns bytes currently allocated by this column's backing `Vec`.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Int64(v) => v.capacity().saturating_mul(size_of::<Option<i64>>()),
            Self::UInt64(v) => v.capacity().saturating_mul(size_of::<Option<u64>>()),
            Self::Bool(v) => v.capacity().saturating_mul(size_of::<Option<bool>>()),
            Self::Bytes(v) => v
                .capacity()
                .saturating_mul(size_of::<Option<CompactBytesKey>>()),
        }
    }

    /// Per-slot element byte size.
    #[inline]
    const fn elem_bytes(&self) -> usize {
        match self {
            Self::Int64(_) => size_of::<Option<i64>>(),
            Self::UInt64(_) => size_of::<Option<u64>>(),
            Self::Bool(_) => size_of::<Option<bool>>(),
            Self::Bytes(_) => size_of::<Option<CompactBytesKey>>(),
        }
    }

    /// Checks whether stored `slot` equals borrowed `val`.
    #[inline]
    fn eq_val(
        &self,
        slot: usize,
        val: BorrowedKeyVal<'_>,
        arena: &StringArena,
        dicts: &DictRegistry,
        worker_dicts: Option<&DictRegistry>,
    ) -> bool {
        match (self, val) {
            (Self::Int64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Int64(v), BorrowedKeyVal::Int64(x)) => v[slot] == Some(x),
            (Self::UInt64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::UInt64(v), BorrowedKeyVal::UInt64(x)) => v[slot] == Some(x),
            (Self::Bool(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bool(v), BorrowedKeyVal::Bool(x)) => v[slot] == Some(x),
            (Self::Bytes(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bytes(v), BorrowedKeyVal::Bytes(b)) => {
                v[slot].is_some_and(|k| k.eq_raw_bytes(b, arena, dicts))
            }
            (
                Self::Bytes(v),
                BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot,
                    code,
                },
            ) => v[slot].is_some_and(|k| {
                if let CompactBytesKey::Dict {
                    dict_slot: s_slot,
                    code: s_code,
                    ..
                } = k
                    && s_code == code
                    && worker_dicts.is_some_and(|wd| {
                        dicts.get(s_slot).identity_key() == wd.get(dict_slot).identity_key()
                    })
                {
                    return true;
                }
                k.eq_raw_bytes(bytes, arena, dicts)
            }),
            _ => false,
        }
    }

    /// Compares stored `dst_slot` in `self` against `src_slot` in `other`
    /// without allocating any probe buffer.
    #[inline]
    fn eq_from_other(
        &self,
        dst_slot: usize,
        dst: KeyBacking<'_>,
        other: &Self,
        src_slot: usize,
        src: KeyBacking<'_>,
    ) -> bool {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => a[dst_slot] == b[src_slot],
            (Self::UInt64(a), Self::UInt64(b)) => a[dst_slot] == b[src_slot],
            (Self::Bool(a), Self::Bool(b)) => a[dst_slot] == b[src_slot],
            (Self::Bytes(a), Self::Bytes(b)) => match (a[dst_slot], b[src_slot]) {
                (None, None) => true,
                (Some(ka), Some(kb)) => {
                    if ka.hash() != kb.hash() {
                        return false;
                    }
                    if let (
                        CompactBytesKey::Dict {
                            dict_slot: da,
                            code: ca,
                            ..
                        },
                        CompactBytesKey::Dict {
                            dict_slot: db,
                            code: cb,
                            ..
                        },
                    ) = (ka, kb)
                        && ca == cb
                        && dst.dicts.get(da).identity_key() == src.dicts.get(db).identity_key()
                    {
                        return true;
                    }
                    let mut buf = [0u8; INLINE_STR_MAX];
                    ka.eq_raw_bytes(
                        kb.as_bytes(src.arena, src.dicts, &mut buf),
                        dst.arena,
                        dst.dicts,
                    )
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Returns extra arena bytes required to copy `src_slot` from `other`
    /// (`0` for dictionary representatives since they stay zero-copy).
    #[inline]
    fn extra_arena_bytes_at(&self, slot: usize, arena: &StringArena) -> usize {
        match self {
            Self::Bytes(v) => v[slot].map_or(0, |k| match k {
                CompactBytesKey::Arena(hk) => {
                    let mut buf = [0u8; INLINE_STR_MAX];
                    let len = hk.as_bytes(arena, &mut buf).len();
                    if len > INLINE_STR_MAX { len } else { 0 }
                }
                CompactBytesKey::Dict { .. } => 0,
            }),
            Self::Int64(_) | Self::UInt64(_) | Self::Bool(_) => 0,
        }
    }

    /// Pushes `src_slot` from `other` into `self`, preserving zero-copy
    /// dictionary representatives via `dict_slot_map` and copying out-of-line
    /// arena bytes only for non-dictionary keys.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column type mismatch.
    #[inline]
    fn push_from_other(
        &mut self,
        dst_arena: &mut StringArena,
        other: &Self,
        src_slot: usize,
        src_arena: &StringArena,
        dict_slot_map: &[u32],
    ) -> DataFusionResult<()> {
        match (self, other) {
            (Self::Int64(dst), Self::Int64(src)) => dst.push(src[src_slot]),
            (Self::UInt64(dst), Self::UInt64(src)) => dst.push(src[src_slot]),
            (Self::Bool(dst), Self::Bool(src)) => dst.push(src[src_slot]),
            (Self::Bytes(dst), Self::Bytes(src)) => match src[src_slot] {
                None => dst.push(None),
                Some(CompactBytesKey::Arena(k)) => {
                    let mut buf = [0u8; INLINE_STR_MAX];
                    let bytes = k.as_bytes(src_arena, &mut buf);
                    dst.push(Some(CompactBytesKey::Arena(
                        HashedStringKey::from_bytes_with_hash(bytes, k.hash(), dst_arena),
                    )));
                }
                Some(CompactBytesKey::Dict {
                    hash,
                    dict_slot,
                    code,
                }) => {
                    let mapped_slot = dict_slot_map[dict_slot as usize];
                    dst.push(Some(CompactBytesKey::Dict {
                        hash,
                        dict_slot: mapped_slot,
                        code,
                    }));
                }
            },
            _ => {
                return Err(DataFusionError::Internal(
                    "composite key merge column type mismatch".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Pushes `val` into this column (storing zero-copy `(dict_slot, code)`
    /// for dictionary components and interning `> 12B` non-dict byte slices
    /// into `arena`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column/value type mismatch.
    #[inline]
    fn push(
        &mut self,
        val: BorrowedKeyVal<'_>,
        arena: &mut StringArena,
        dicts: &mut DictRegistry,
        worker_dicts: Option<&DictRegistry>,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        match (self, val) {
            (Self::Int64(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Int64(v), BorrowedKeyVal::Int64(x)) => v.push(Some(x)),
            (Self::UInt64(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::UInt64(v), BorrowedKeyVal::UInt64(x)) => v.push(Some(x)),
            (Self::Bool(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Bool(v), BorrowedKeyVal::Bool(x)) => v.push(Some(x)),
            (Self::Bytes(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Bytes(v), BorrowedKeyVal::Bytes(b)) => {
                v.push(Some(CompactBytesKey::Arena(HashedStringKey::from_bytes(
                    b, arena, hasher,
                ))));
            }
            (
                Self::Bytes(v),
                BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot,
                    code,
                },
            ) => {
                let hash = HashedStringKey::hash_bytes(bytes, hasher);
                if let Some(wd) = worker_dicts {
                    let local_slot = dicts.register(wd.get(dict_slot).clone());
                    v.push(Some(CompactBytesKey::Dict {
                        hash,
                        dict_slot: local_slot,
                        code,
                    }));
                } else {
                    v.push(Some(CompactBytesKey::Arena(
                        HashedStringKey::from_bytes_with_hash(bytes, hash, arena),
                    )));
                }
            }
            _ => {
                return Err(DataFusionError::Internal(
                    "composite key column/value type mismatch".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Compact open-addressed composite group table using [`FlatTagTable`] +
/// columnar key vectors + [`StringArena`] + zero-copy [`DictRegistry`] (zero
/// per-row `Vec`/`String` allocations and chunked pre-admission on
/// [`FusedReservation`]).
struct CompositeGroupTable {
    table: FlatTagTable<u32>,
    hashes: Vec<u64>,
    counts: Vec<u64>,
    /// Shared immutable descriptor of ordinary scalar rider kinds accumulated
    /// per group (allocated once per execution and shared across all shards).
    rider_kinds: Arc<[RiderKind]>,
    /// Flat row-major ordinary scalar rider states (`counts.len() * rider_kinds.len()`).
    riders: Vec<RiderState>,
    cols: Vec<CompactKeyCol>,
    arena: StringArena,
    /// Exact payload bytes written into [`Self::arena`] to prevent phantom
    /// doubling when remaining buffer capacity fits the next key.
    arena_used_bytes: usize,
    /// Pinned [`DictValuesSlice`] entries referenced by zero-copy
    /// [`CompactBytesKey::Dict`] handles in [`Self::cols`].
    dicts: DictRegistry,
    hasher: LocalByteHasher,
    pool: Arc<dyn MemoryPool>,
    reservation: FusedReservation,
}

impl CompositeGroupTable {
    /// Creates an empty [`CompositeGroupTable`] for `group_scan_cols` without
    /// ordinary scalar riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    #[cfg(test)]
    fn try_new(
        group_scan_cols: &[(usize, DataType)],
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_riders(group_scan_cols, Arc::from([]), pool)
    }

    /// Creates an empty [`CompositeGroupTable`] for `group_scan_cols` and
    /// `rider_kinds`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    fn try_new_with_riders(
        group_scan_cols: &[(usize, DataType)],
        rider_kinds: Arc<[RiderKind]>,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let mut cols = Vec::with_capacity(group_scan_cols.len());
        for (_, dt) in group_scan_cols {
            cols.push(CompactKeyCol::new(ScalarKeyFamily::from_data_type(dt)?));
        }
        Ok(Self {
            table: FlatTagTable::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            rider_kinds,
            riders: Vec::new(),
            cols,
            arena: StringArena::default(),
            arena_used_bytes: 0,
            dicts: DictRegistry::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            pool: Arc::clone(pool),
            reservation: FusedReservation::new("FusedTwoPassTopK::pass2", pool),
        })
    }

    /// Returns the number of distinct composite groups stored in this table.
    #[inline]
    fn len(&self) -> usize {
        self.counts.len()
    }

    /// Returns `true` when this table holds no composite groups.
    #[inline]
    fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// Returns live allocated heap bytes across hash table, columns, arena,
    /// and pinned dictionary registry.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let col_bytes: usize = self.cols.iter().map(CompactKeyCol::allocated_bytes).sum();
        self.table
            .allocation_size()
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(col_bytes)
            .saturating_add(self.arena.allocated_bytes())
            .saturating_add(self.dicts.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector/arena reallocation) before inserting a new group,
    /// passing each individual out-of-line field length in `extra_arena_lengths`
    /// to [`StringArena::estimate_growth_for_lengths`] so multi-field composite
    /// keys account for per-slab fragmentation accurately.
    /// Returns `true` when any underlying buffer is expected to grow so the
    /// caller reconciles exact live bytes after old buffers drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected table/column/arena growth.
    fn reserve_for_insert(
        &mut self,
        extra_arena_lengths: impl IntoIterator<Item = usize>,
        extra_dict_slots: usize,
        extra_dict_payload_bytes: usize,
    ) -> DataFusionResult<bool> {
        let next_len = self.counts.len().saturating_add(1);
        let vec_growing = next_len > self.counts.capacity();
        let projected_cap = if vec_growing {
            self.counts.capacity().saturating_mul(2).max(16)
        } else {
            self.counts.capacity()
        };
        let per_row_col_bytes: usize = self.cols.iter().map(CompactKeyCol::elem_bytes).sum();
        let per_row_total = per_row_col_bytes.saturating_add(2 * size_of::<u64>());
        let cur_table = self.table.allocation_size();
        let table_growing = next_len > self.table.capacity();
        let table_est = if table_growing {
            cur_table.saturating_add(estimate_flat_tag_table_bytes(next_len))
        } else {
            cur_table
        };
        let vecs_est = if vec_growing {
            self.counts
                .capacity()
                .saturating_add(projected_cap)
                .saturating_mul(per_row_total)
        } else {
            projected_cap.saturating_mul(per_row_total)
        };
        let num_riders = self.rider_kinds.len();
        let next_riders_len = next_len.saturating_mul(num_riders);
        let riders_growing = num_riders > 0 && next_riders_len > self.riders.capacity();
        let projected_riders_cap = if riders_growing {
            self.riders
                .capacity()
                .saturating_mul(2)
                .max(16usize.saturating_mul(num_riders))
                .max(next_riders_len)
        } else {
            self.riders.capacity()
        };
        let riders_est = if riders_growing {
            self.riders
                .capacity()
                .saturating_add(projected_riders_cap)
                .saturating_mul(size_of::<RiderState>())
        } else {
            projected_riders_cap.saturating_mul(size_of::<RiderState>())
        };
        let cur_arena = self.arena.allocated_bytes();
        let arena_projected =
            cur_arena.saturating_add(self.arena.estimate_growth_for_lengths(extra_arena_lengths));
        let arena_growing = arena_projected > cur_arena;
        let dict_est = self
            .dicts
            .allocated_bytes()
            .saturating_add(self.dicts.worst_case_growth_bytes(extra_dict_slots))
            .saturating_add(extra_dict_payload_bytes);
        let projected = table_est
            .saturating_add(vecs_est)
            .saturating_add(riders_est)
            .saturating_add(arena_projected)
            .saturating_add(dict_est);
        self.reservation.sync(projected)?;
        Ok(table_growing
            || vec_growing
            || riders_growing
            || arena_growing
            || extra_dict_slots > 0
            || extra_dict_payload_bytes > 0)
    }

    /// Probes or inserts borrowed composite key `vals` with precomputed `hash`,
    /// preserving zero-copy dictionary representatives from `worker_dicts` and
    /// returning the group's dense slot index.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    fn add_group_with_hash(
        &mut self,
        vals: &[BorrowedKeyVal<'_>],
        worker_dicts: Option<&DictRegistry>,
        hash: u64,
        delta: u64,
    ) -> DataFusionResult<usize> {
        if let Some(&slot) = self.table.find(hash, |&s| {
            let idx = s as usize;
            if self.hashes[idx] != hash {
                return false;
            }
            for (col, &val) in self.cols.iter().zip(vals) {
                if !col.eq_val(idx, val, &self.arena, &self.dicts, worker_dicts) {
                    return false;
                }
            }
            true
        }) {
            let idx = slot as usize;
            self.counts[idx] = self.counts[idx].saturating_add(delta);
            return Ok(idx);
        }

        let mut extra_arena = 0usize;
        let mut extra_dict_slots = 0usize;
        let mut extra_dict_payload_bytes = 0usize;
        for &val in vals {
            match val {
                BorrowedKeyVal::Bytes(b) if b.len() > INLINE_STR_MAX => {
                    extra_arena = extra_arena.saturating_add(b.len());
                }
                BorrowedKeyVal::DictBytes { dict_slot, .. } => {
                    if let Some(wd) = worker_dicts {
                        let d = wd.get(dict_slot);
                        if !self.dicts.contains(d) {
                            extra_dict_slots = extra_dict_slots.saturating_add(1);
                            extra_dict_payload_bytes =
                                extra_dict_payload_bytes.saturating_add(d.owned_heap_bytes());
                        }
                    } else if let BorrowedKeyVal::DictBytes { bytes, .. } = val
                        && bytes.len() > INLINE_STR_MAX
                    {
                        extra_arena = extra_arena.saturating_add(bytes.len());
                    }
                }
                _ => {}
            }
        }
        let extra_arena_lengths = vals.iter().filter_map(|&val| match val {
            BorrowedKeyVal::Bytes(b) if b.len() > INLINE_STR_MAX => Some(b.len()),
            BorrowedKeyVal::DictBytes { bytes, .. }
                if worker_dicts.is_none() && bytes.len() > INLINE_STR_MAX =>
            {
                Some(bytes.len())
            }
            _ => None,
        });
        let grew = self.reserve_for_insert(
            extra_arena_lengths,
            extra_dict_slots,
            extra_dict_payload_bytes,
        )?;

        let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
        for (col, &val) in self.cols.iter_mut().zip(vals) {
            col.push(
                val,
                &mut self.arena,
                &mut self.dicts,
                worker_dicts,
                &self.hasher,
            )?;
        }
        self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra_arena);
        self.hashes.push(hash);
        self.counts.push(delta);
        for kind in self.rider_kinds.iter() {
            self.riders.push(RiderState::for_kind(kind));
        }
        let hashes_ref = &self.hashes;
        self.table
            .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
        if grew {
            self.reservation.sync_exact(self.allocated_bytes())?;
        }
        Ok(slot as usize)
    }

    /// Updates all ordinary scalar rider accumulators for group `slot` from
    /// full-span Arrow arrays at `row`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on unsupported rider array types or
    /// mismatched rider state.
    #[inline]
    fn update_riders_from_arrow(
        &mut self,
        slot: usize,
        rider_arrays: &[Option<&dyn Array>],
        row: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let num_riders = self.rider_kinds.len();
        if num_riders == 0 {
            return Ok(());
        }
        let base = slot * num_riders;
        for (r_idx, kind) in self.rider_kinds.iter().enumerate() {
            update_rider_state_from_arrow(
                &mut self.riders[base + r_idx],
                kind,
                rider_arrays[r_idx],
                row,
                row_valid,
            )?;
        }
        Ok(())
    }

    /// Updates all ordinary scalar rider accumulators for group `slot` from
    /// Pass-2 decoded rider columns (which may be either `take`-compacted at
    /// `compact_idx` or full-span at `orig_row`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on unsupported rider array types or
    /// mismatched rider state.
    #[inline]
    fn update_riders_from_pass2_cols(
        &mut self,
        slot: usize,
        rider_cols: &[Option<Pass2RiderCol>],
        orig_row: usize,
        compact_idx: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let num_riders = self.rider_kinds.len();
        if num_riders == 0 {
            return Ok(());
        }
        let base = slot * num_riders;
        for (r_idx, kind) in self.rider_kinds.iter().enumerate() {
            let (arr_opt, row) = match &rider_cols[r_idx] {
                Some(rc) => (
                    Some(rc.array.as_ref()),
                    if rc.is_full_span {
                        orig_row
                    } else {
                        compact_idx
                    },
                ),
                None => (None, orig_row),
            };
            update_rider_state_from_arrow(
                &mut self.riders[base + r_idx],
                kind,
                arr_opt,
                row,
                row_valid,
            )?;
        }
        Ok(())
    }

    /// Registers every dictionary from `src_dicts` into `self.dicts` in O(1)
    /// per dictionary, pre-admitting registry growth on [`Self::reservation`]
    /// and the temporary `slot_map` on its own independent [`FusedReservation`]
    /// (so `reserve_for_insert()` during merge never under-admits while
    /// `slot_map` is live), and polling `cancel` every 256 dictionaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pre-admission fails
    /// or [`DataFusionError::Execution`] on cancellation.
    fn merge_dict_registry(
        &mut self,
        src_dicts: &DictRegistry,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<u32>, Option<FusedReservation>)> {
        let src_len = src_dicts.dicts().len();
        if src_len == 0 {
            return Ok((Vec::new(), None));
        }
        let slot_map_bytes = src_len.saturating_mul(size_of::<u32>());
        let mut map_res = FusedReservation::new("FusedTwoPassTopK::pass2_dict_remap", &self.pool);
        map_res.sync_exact(slot_map_bytes)?;
        let extra_dict_bytes = self
            .dicts
            .worst_case_growth_bytes(src_len)
            .saturating_add(src_dicts.varbinview_bytes());
        self.reservation
            .sync(self.allocated_bytes().saturating_add(extra_dict_bytes))?;
        let mut slot_map = Vec::with_capacity(src_len);
        for (i, d) in src_dicts.dicts().iter().enumerate() {
            if (i & DICT_CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            slot_map.push(self.dicts.register(d.clone()));
        }
        map_res.sync_exact(slot_map.capacity().saturating_mul(size_of::<u32>()))?;
        self.reservation.sync_exact(self.allocated_bytes())?;
        Ok((slot_map, Some(map_res)))
    }

    /// Merges another worker's [`CompositeGroupTable`] shard into `self`,
    /// reusing cached 64-bit composite hashes, preserving zero-copy dictionary
    /// representatives, and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_from(
        &mut self,
        other: Self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let _fit = self.merge_filtered_bounded(&other, 0, 0, usize::MAX, cancel)?;
        Ok(())
    }

    /// Folds entries from `other` whose cached hash matches `(split_depth,
    /// split_path)` into `self`, returning `Ok(false)` BEFORE inserting if
    /// adding a new distinct group would exceed `max_groups`.
    ///
    /// Preserves zero-copy dictionary representatives, pre-admits all growth
    /// on [`Self::reservation`], and polls `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_filtered_bounded(
        &mut self,
        other: &Self,
        split_depth: u8,
        split_path: u64,
        max_groups: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        let (dict_slot_map, dict_slot_map_res) = self.merge_dict_registry(&other.dicts, cancel)?;
        for src_slot in 0..other.len() {
            if (src_slot & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let hash = other.hashes[src_slot];
            if split_depth > 0 && !hash_matches_split_path(hash, split_depth, split_path) {
                continue;
            }
            let cnt = other.counts[src_slot];
            if let Some(&slot) = self.table.find(hash, |&s| {
                let dst_slot = s as usize;
                if self.hashes[dst_slot] != hash {
                    return false;
                }
                for (dst_col, src_col) in self.cols.iter().zip(&other.cols) {
                    if !dst_col.eq_from_other(
                        dst_slot,
                        KeyBacking {
                            arena: &self.arena,
                            dicts: &self.dicts,
                        },
                        src_col,
                        src_slot,
                        KeyBacking {
                            arena: &other.arena,
                            dicts: &other.dicts,
                        },
                    ) {
                        return false;
                    }
                }
                true
            }) {
                let idx = slot as usize;
                self.counts[idx] = self.counts[idx].saturating_add(cnt);
                let num_riders = self.rider_kinds.len();
                if num_riders > 0 {
                    let dst_base = idx * num_riders;
                    let src_base = src_slot * num_riders;
                    for r in 0..num_riders {
                        self.riders[dst_base + r].merge_from(&other.riders[src_base + r]);
                    }
                }
                continue;
            }

            if self.counts.len() >= max_groups {
                return Ok(false);
            }

            let extra_arena: usize = other
                .cols
                .iter()
                .map(|c| c.extra_arena_bytes_at(src_slot, &other.arena))
                .sum();
            let extra_arena_lengths = other
                .cols
                .iter()
                .map(|c| c.extra_arena_bytes_at(src_slot, &other.arena));
            let grew = self.reserve_for_insert(extra_arena_lengths, 0, 0)?;

            let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
            for (dst_col, src_col) in self.cols.iter_mut().zip(&other.cols) {
                dst_col.push_from_other(
                    &mut self.arena,
                    src_col,
                    src_slot,
                    &other.arena,
                    &dict_slot_map,
                )?;
            }
            self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra_arena);
            self.hashes.push(hash);
            self.counts.push(cnt);
            let num_riders = self.rider_kinds.len();
            if num_riders > 0 {
                let src_base = src_slot * num_riders;
                self.riders
                    .extend_from_slice(&other.riders[src_base..src_base + num_riders]);
            }
            let hashes_ref = &self.hashes;
            self.table
                .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
            if grew {
                self.reservation.sync_exact(self.allocated_bytes())?;
            }
        }
        drop(dict_slot_map);
        drop(dict_slot_map_res);
        Ok(true)
    }
}

/// Computes a combined 64-bit hash over borrowed composite key columns.
#[inline]
fn hash_composite_probe(vals: &[BorrowedKeyVal<'_>], hasher: &LocalByteHasher) -> u64 {
    let mut h = 0x9e37_79b9_7f4a_7c15_u64;
    for &val in vals {
        let part = match val {
            BorrowedKeyVal::Null => NULL_KEY_HASH,
            BorrowedKeyVal::Bool(b) => mix_u64(u64::from(b) + 1),
            BorrowedKeyVal::Int64(v) => mix_u64(v.cast_unsigned()),
            BorrowedKeyVal::UInt64(v) => mix_u64(v),
            BorrowedKeyVal::Bytes(b) | BorrowedKeyVal::DictBytes { bytes: b, .. } => {
                HashedStringKey::hash_bytes(b, hasher)
            }
        };
        h = mix_u64(h.rotate_left(13) ^ part);
    }
    h
}

/// Hash-partitioned per-worker Pass-2 shard container routing composite rows
/// into `num_partitions` disjoint [`CompositeGroupTable`]s so owner tasks can
/// merge and run bounded [`StreamingTopK`] concurrently.
struct Pass2WorkerShards {
    shards: Vec<CompositeGroupTable>,
    part_mask: usize,
    worker_dicts: DictRegistry,
    worker_dict_reservation: FusedReservation,
    hasher: LocalByteHasher,
}

impl Pass2WorkerShards {
    /// Creates `num_partitions` empty Pass-2 shards for `group_scan_cols`
    /// without ordinary scalar riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    #[cfg(test)]
    fn try_new(
        group_scan_cols: &[(usize, DataType)],
        num_partitions: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_riders(group_scan_cols, Arc::from([]), num_partitions, pool)
    }

    /// Creates `num_partitions` empty Pass-2 shards for `group_scan_cols` and
    /// `rider_kinds`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    fn try_new_with_riders(
        group_scan_cols: &[(usize, DataType)],
        rider_kinds: Arc<[RiderKind]>,
        num_partitions: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let mut shards = Vec::with_capacity(p);
        for _ in 0..p {
            shards.push(CompositeGroupTable::try_new_with_riders(
                group_scan_cols,
                Arc::clone(&rider_kinds),
                pool,
            )?);
        }
        Ok(Self {
            shards,
            part_mask: p - 1,
            worker_dicts: DictRegistry::default(),
            worker_dict_reservation: FusedReservation::new("FusedTwoPassTopK::pass2_dicts", pool),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        })
    }

    /// Registers a pinned [`DictValuesSlice`] in [`Self::worker_dicts`] in O(1),
    /// pre-admitting projected growth against [`Self::worker_dict_reservation`]
    /// before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected dictionary-registry growth.
    fn register_worker_dict(&mut self, dict: DictValuesSlice) -> DataFusionResult<u32> {
        let cur_bytes = self.worker_dicts.allocated_bytes();
        let extra_payload = if self.worker_dicts.contains(&dict) {
            0
        } else {
            dict.owned_heap_bytes()
        };
        let growth = self
            .worker_dicts
            .worst_case_growth_bytes(1)
            .saturating_add(extra_payload);
        if growth > 0 {
            self.worker_dict_reservation
                .sync(cur_bytes.saturating_add(growth))?;
        }
        let slot = self.worker_dicts.register(dict);
        let actual = self.worker_dicts.allocated_bytes();
        if actual != cur_bytes {
            self.worker_dict_reservation.sync_exact(actual)?;
        }
        Ok(slot)
    }

    /// Hashes `vals` once and routes the composite group update into its
    /// disjoint hash partition, preserving zero-copy dictionary handles from
    /// [`Self::worker_dicts`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    #[inline]
    fn add_group_with_riders(
        &mut self,
        vals: &[BorrowedKeyVal<'_>],
        delta: u64,
        rider_arrays: &[Option<&dyn Array>],
        row: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let hash = hash_composite_probe(vals, &self.hasher);
        let part = partition_for_hash(hash, self.part_mask);
        let worker_dicts = (!self.worker_dicts.dicts().is_empty()).then_some(&self.worker_dicts);
        let slot = self.shards[part].add_group_with_hash(vals, worker_dicts, hash, delta)?;
        if !rider_arrays.is_empty() {
            self.shards[part].update_riders_from_arrow(slot, rider_arrays, row, row_valid)?;
        }
        Ok(())
    }
}

/// Compact winning-row container holding at most `offset + limit` rows
/// extracted from one completed Pass-2 owner partition so the owner can drop
/// its full [`CompositeGroupTable`] and reservation immediately.
struct WinningRows {
    cols: Vec<CompactKeyCol>,
    counts: Vec<u64>,
    /// Flat row-major finalized rider states (`counts.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Number of ordinary scalar rider accumulators stored per winning row.
    num_riders: usize,
    arena: StringArena,
    dicts: DictRegistry,
    _reservation: FusedReservation,
}
