#[cfg(test)]
use super::Cell;
use super::{
    Array, BinaryArray, BinaryViewArray, BoundedStringInterner, ByteArena, ContiguousIntSlice,
    ContiguousU64Slice, DataFusionError, DataFusionResult, DataType, DictCodeCache, DictCodeRef,
    DictDistinctSwwcStage, DictGroupCodeCache, DictRegistry, DictTileRef, DictWorkerGroupTable,
    DistinctSwwcStage, FusedGroupKey, IngestBudget, Int64GroupKey, LargeBinaryArray,
    LargeStringArray, LocalByteHasher, MergeGroupKey, NULL_KEY_HASH, StringArray, StringViewArray,
    TileColumn, TileValidity, TypedDictDistinctStream, TypedDistinctStream, WorkerGroupTable,
    downcast, mix_u64,
};

#[cfg(test)]
thread_local! {
    /// Test-only counter recording rows in
    /// [`ingest_int64_key_single_prim_distinct`] that fell back to per-row
    /// dynamic `TileColumn::extract_*` extraction instead of once-per-tile
    /// typed slice resolution.
    static INT_KEY_SCALAR_FALLBACK_ROWS: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only scalar fallback row counter for
/// [`ingest_int64_key_single_prim_distinct`].
#[cfg(test)]
pub(crate) fn reset_int_key_scalar_fallback_rows() {
    INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(0));
}

/// Returns the test-only scalar fallback row count for
/// [`ingest_int64_key_single_prim_distinct`].
#[cfg(test)]
pub(crate) fn int_key_scalar_fallback_rows() -> usize {
    INT_KEY_SCALAR_FALLBACK_ROWS.with(Cell::get)
}

/// Fast-path tile ingestion for integer-keyed single-primitive-distinct queries
/// with no riders (`SELECT k, COUNT(DISTINCT v) FROM t GROUP BY k`).
///
/// Resolves both prepared primitive tiles and Arrow-backed integer/temporal
/// columns to typed slices once per tile so the inner loop never performs
/// per-row dynamic `extract_i64_value` downcasts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on unsupported stream/column combinations, or
/// [`DataFusionError::Execution`] on value extraction failure.
pub(super) fn ingest_int64_key_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    groups: &mut WorkerGroupTable<Int64GroupKey>,
    stream: &mut TypedDistinctStream<Int64GroupKey>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let mut tile_hashes = 0usize;

    macro_rules! run_all_valid_pair_loop {
        ($g_slice:expr, $g_conv:expr, $d_vals:expr, $d_conv:expr, $hash_d:expr, $s:expr) => {{
            let mut stage = DistinctSwwcStage::from_stream($s.prepare_stage(budget)?);
            let mut prev_pair = None;
            let mut last_g: Option<(i64, u64)> = None;
            let mut last_pushed = None;
            for (&raw_g, &raw_d) in $g_slice.iter().zip($d_vals.iter()) {
                let g: i64 = ($g_conv)(raw_g);
                let val = ($d_conv)(raw_d);
                if prev_pair == Some((g, val)) {
                    continue;
                }
                let is_first = prev_pair.is_none();
                prev_pair = Some((g, val));
                let gh = if let Some((lg, lgh)) = last_g
                    && lg == g
                {
                    lgh
                } else {
                    let h = mix_u64(g.cast_unsigned());
                    last_g = Some((g, h));
                    tile_hashes = tile_hashes.saturating_add(1);
                    h
                };
                let vh = ($hash_d)(val);
                tile_hashes = tile_hashes.saturating_add(1);
                let gk = Int64GroupKey(Some(g));
                if is_first {
                    stage.try_push((gk, gh), (val, vh), arena, $s, budget)?;
                } else {
                    stage.try_push_skip_last((gk, gh), (val, vh), arena, $s, budget)?;
                }
                last_pushed = Some((gk, val));
            }
            stage.set_staged_last(last_pushed);
            stage.try_flush($s, budget)?;
            return Ok(tile_hashes);
        }};
    }

    macro_rules! run_all_valid_int_group {
        ($g_slice:expr, $g_conv:expr) => {{
            match stream {
                TypedDistinctStream::I64(s) => {
                    if let Some(d_slice) = d_col.as_contiguous_i64_convertible(num_rows) {
                        match d_slice {
                            ContiguousIntSlice::I64(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                |v: i64| v,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I32(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I16(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I8(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U32(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U16(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U8(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                        }
                    }
                }
                TypedDistinctStream::I32(s) => {
                    if let Some(d) = d_col.as_contiguous_i32_slice(num_rows) {
                        run_all_valid_pair_loop!(
                            $g_slice,
                            $g_conv,
                            d,
                            |v: i32| v,
                            |v: i32| mix_u64(u64::from(v.cast_unsigned())),
                            s
                        );
                    }
                }
                TypedDistinctStream::U64(s) => {
                    if let Some(d_slice) = d_col.as_contiguous_u64_convertible(num_rows) {
                        match d_slice {
                            ContiguousU64Slice::U64(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    |v: u64| v,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U32(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U16(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U8(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                        }
                    }
                }
                TypedDistinctStream::Bytes(_) => {
                    return Err(DataFusionError::Internal(
                        "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
                    ));
                }
            }
        }};
    }

    if let Some(g_slice) = g_col.as_contiguous_i64_convertible(num_rows) {
        match g_slice {
            ContiguousIntSlice::I8(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I16(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I32(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I64(vals) => run_all_valid_int_group!(vals, |v: i64| v),
            ContiguousIntSlice::U8(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::U16(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::U32(vals) => run_all_valid_int_group!(vals, i64::from),
        }
    }

    let mut last_g: Option<(Option<i64>, u64)> = None;
    let mut resolve_gh = |g: Option<i64>, hashes: &mut usize| -> u64 {
        if let Some((lg, lgh)) = last_g
            && lg == g
        {
            return lgh;
        }
        let h = match g {
            Some(v) => {
                *hashes = hashes.saturating_add(1);
                mix_u64(v.cast_unsigned())
            }
            None => NULL_KEY_HASH,
        };
        last_g = Some((g, h));
        h
    };

    if let (Some(g_resolved), Some(d_resolved)) = (
        g_col.resolve_nullable_prim(num_rows),
        d_col.resolve_nullable_prim(num_rows),
    ) {
        macro_rules! run_resolved_nullable {
            ($s:expr, $get_d:ident, $hash_d:expr) => {{
                let mut stage = DistinctSwwcStage::from_stream($s.prepare_stage(budget)?);
                let mut prev_pair = None;
                let mut last_null_g: Option<Option<i64>> = None;
                for r in 0..num_rows {
                    let g = g_resolved.get_i64(r)?;
                    if let Some(val) = d_resolved.$get_d(r)? {
                        if prev_pair == Some((g, val)) {
                            continue;
                        }
                        prev_pair = Some((g, val));
                        let gh = resolve_gh(g, &mut tile_hashes);
                        let vh = ($hash_d)(val);
                        tile_hashes = tile_hashes.saturating_add(1);
                        stage.try_push((Int64GroupKey(g), gh), (val, vh), arena, $s, budget)?;
                    } else if last_null_g != Some(g) {
                        last_null_g = Some(g);
                        let gh = resolve_gh(g, &mut tile_hashes);
                        let _ = groups.try_probe_or_insert(Int64GroupKey(g), gh, arena, budget)?;
                    }
                }
                stage.try_flush($s, budget)?;
                return Ok(tile_hashes);
            }};
        }

        match stream {
            TypedDistinctStream::I64(s) => {
                run_resolved_nullable!(s, get_i64, |v: i64| mix_u64(v.cast_unsigned()));
            }
            TypedDistinctStream::I32(s) => {
                run_resolved_nullable!(s, get_i32, |v: i32| mix_u64(u64::from(v.cast_unsigned())));
            }
            TypedDistinctStream::U64(s) => {
                run_resolved_nullable!(s, get_u64, mix_u64);
            }
            TypedDistinctStream::Bytes(_) => {
                return Err(DataFusionError::Internal(
                    "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
                ));
            }
        }
    }

    macro_rules! run_nullable_fallback {
        ($s:expr, $extract:ident, $hash_d:expr) => {{
            #[cfg(test)]
            INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(c.get().saturating_add(num_rows)));
            let mut stage = DistinctSwwcStage::from_stream($s.prepare_stage(budget)?);
            let mut prev_pair = None;
            let mut last_null_g: Option<Option<i64>> = None;
            for r in 0..num_rows {
                let g = g_col.extract_i64(r)?;
                if let Some(val) = d_col.$extract(r)? {
                    if prev_pair == Some((g, val)) {
                        continue;
                    }
                    prev_pair = Some((g, val));
                    let gh = resolve_gh(g, &mut tile_hashes);
                    let vh = ($hash_d)(val);
                    tile_hashes = tile_hashes.saturating_add(1);
                    stage.try_push((Int64GroupKey(g), gh), (val, vh), arena, $s, budget)?;
                } else if last_null_g != Some(g) {
                    last_null_g = Some(g);
                    let gh = resolve_gh(g, &mut tile_hashes);
                    let _ = groups.try_probe_or_insert(Int64GroupKey(g), gh, arena, budget)?;
                }
            }
            stage.try_flush($s, budget)?;
            Ok(tile_hashes)
        }};
    }

    match stream {
        TypedDistinctStream::I64(s) => {
            run_nullable_fallback!(s, extract_i64, |v: i64| mix_u64(v.cast_unsigned()))
        }
        TypedDistinctStream::I32(s) => {
            run_nullable_fallback!(s, extract_i32, |v: i32| mix_u64(u64::from(
                v.cast_unsigned()
            )))
        }
        TypedDistinctStream::U64(s) => run_nullable_fallback!(s, extract_u64, mix_u64),
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
        )),
    }
}

/// Extracts `num_rows` [`Int64GroupKey`] keys and 64-bit hashes from `col`,
/// reusing the cached hash across consecutive identical values and returning
/// the number of group-key hashes actually computed.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` cannot yield `i64` values.
pub(super) fn extract_tile_i64_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    keys_out: &mut Vec<Int64GroupKey>,
    hashes_out: &mut Vec<u64>,
) -> DataFusionResult<usize> {
    let mut hashes_computed = 0usize;
    let mut prev: Option<(i64, u64)> = None;

    macro_rules! push_val {
        ($v:expr) => {{
            let v: i64 = $v;
            let h = if let Some((pv, ph)) = prev
                && pv == v
            {
                ph
            } else {
                let h = mix_u64(v.cast_unsigned());
                prev = Some((v, h));
                hashes_computed = hashes_computed.saturating_add(1);
                h
            };
            keys_out.push(Int64GroupKey(Some(v)));
            hashes_out.push(h);
        }};
    }

    macro_rules! extract_prim_i64 {
        ($tile:expr, $conv:expr) => {{
            let vals = &$tile.values[..num_rows];
            match $tile.validity {
                TileValidity::AllValid => {
                    for &raw in vals {
                        push_val!(($conv)(raw));
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, Int64GroupKey(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for (r, &raw) in vals.iter().enumerate() {
                        if mask[r] {
                            push_val!(($conv)(raw));
                        } else {
                            keys_out.push(Int64GroupKey(None));
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            return Ok(hashes_computed);
        }};
    }

    match col {
        TileColumn::I8(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I16(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I32(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I64(t) => extract_prim_i64!(t, |v: i64| v),
        TileColumn::U8(t) => extract_prim_i64!(t, i64::from),
        TileColumn::U16(t) => extract_prim_i64!(t, i64::from),
        TileColumn::U32(t) => extract_prim_i64!(t, i64::from),
        _ => {
            if let Some(slice) = col.as_contiguous_i64_convertible(num_rows) {
                match slice {
                    ContiguousIntSlice::I8(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I16(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I32(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I64(vals) => {
                        for &v in vals {
                            push_val!(v);
                        }
                    }
                    ContiguousIntSlice::U8(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::U16(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::U32(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                }
                return Ok(hashes_computed);
            }
            if let Some(resolved) = col.resolve_nullable_prim(num_rows) {
                for r in 0..num_rows {
                    if let Some(v) = resolved.get_i64(r)? {
                        push_val!(v);
                    } else {
                        keys_out.push(Int64GroupKey(None));
                        hashes_out.push(NULL_KEY_HASH);
                    }
                }
                return Ok(hashes_computed);
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_i64(r)? {
                    push_val!(v);
                } else {
                    keys_out.push(Int64GroupKey(None));
                    hashes_out.push(NULL_KEY_HASH);
                }
            }
            Ok(hashes_computed)
        }
    }
}

/// Extracts `num_rows` group keys and hashes from `col` into `keys_out` and
/// `hashes_out`, applying [`DictCodeCache`] for dictionary-encoded string/binary
/// columns and [`BoundedStringInterner`] for non-dictionary `ArrowFallback`
/// string/binary columns so repeated strings are copied at most once per unique
/// value into `arena` while strictly pre-admitting all capacity increases via
/// `budget`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal group-key extraction helper passing column, dict cache, string interner, arena, hasher, output buffers, and memory budget"
)]
pub(super) fn extract_tile_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<FusedGroupKey>,
    hashes_out: &mut Vec<u64>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! extract_dict_codes {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind($dict, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            match $codes.validity {
                TileValidity::AllValid => {
                    for &raw_code in &$codes.values[..num_rows] {
                        let interned = dict_cache.resolve_or_intern(
                            flat,
                            entry_hashes,
                            u32::from(raw_code),
                            arena,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(FusedGroupKey::Str(Some(interned)));
                        hashes_out.push(interned.hash);
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, FusedGroupKey::Str(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let interned = dict_cache.resolve_or_intern(
                                flat,
                                entry_hashes,
                                u32::from($codes.values[r]),
                                arena,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                        } else {
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            return Ok(0);
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::Arrow {
            array,
            offset,
            mask_offset,
            ancestor_mask,
        } => {
            macro_rules! extract_arrow_bytes_group {
                ($arr_ty:ty, $to_bytes:expr) => {{
                    let typed = downcast::<$arr_ty>(*array)?;
                    for r in 0..num_rows {
                        let idx = offset + r;
                        if ancestor_mask.is_some_and(|m| !m.value(mask_offset + r))
                            || typed.is_null(idx)
                        {
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                        } else {
                            let bytes: &[u8] = ($to_bytes)(typed.value(idx));
                            let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                        }
                    }
                    return Ok(0);
                }};
            }
            match array.data_type() {
                DataType::Utf8 => extract_arrow_bytes_group!(StringArray, str::as_bytes),
                DataType::LargeUtf8 => extract_arrow_bytes_group!(LargeStringArray, str::as_bytes),
                DataType::Utf8View => extract_arrow_bytes_group!(StringViewArray, str::as_bytes),
                DataType::Binary => {
                    extract_arrow_bytes_group!(BinaryArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                DataType::LargeBinary => {
                    extract_arrow_bytes_group!(LargeBinaryArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                DataType::BinaryView => {
                    extract_arrow_bytes_group!(BinaryViewArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                _ => {
                    let mut prim_hashes = 0usize;
                    for r in 0..num_rows {
                        let gk = col.extract_group_key(r, str_interner, arena, hasher, budget)?;
                        let gh = gk.hash_key(arena, hasher);
                        if matches!(
                            gk,
                            FusedGroupKey::Int64(Some(_)) | FusedGroupKey::UInt64(Some(_))
                        ) {
                            prim_hashes = prim_hashes.saturating_add(1);
                        }
                        keys_out.push(gk);
                        hashes_out.push(gh);
                    }
                    Ok(prim_hashes)
                }
            }
        }
        _ => {
            let mut prim_hashes = 0usize;
            for r in 0..num_rows {
                let gk = col.extract_group_key(r, str_interner, arena, hasher, budget)?;
                let gh = gk.hash_key(arena, hasher);
                if matches!(
                    gk,
                    FusedGroupKey::Int64(Some(_)) | FusedGroupKey::UInt64(Some(_))
                ) {
                    prim_hashes = prim_hashes.saturating_add(1);
                }
                keys_out.push(gk);
                hashes_out.push(gh);
            }
            Ok(prim_hashes)
        }
    }
}

/// Extracts `num_rows` dictionary-encoded group keys, hashes, and memoized
/// [`WorkerGroupTable`] slots into `keys_out`, `hashes_out`, and `slots_out`,
/// interning each unique dictionary code and probing `groups` at most once per
/// dictionary slice (reusing [`RetainedFlatDict::entry_hashes`] when cached).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes or
/// non-dictionary column input.
#[expect(
    clippy::too_many_arguments,
    reason = "internal dict-grouped slot-memoization helper passing column, dict cache, group table, arena, hasher, output scratches, and memory budget"
)]
pub(super) fn extract_tile_dict_group_keys_with_slots(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<FusedGroupKey>,
    hashes_out: &mut Vec<u64>,
    slots_out: &mut Vec<usize>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    slots_out.clear();
    macro_rules! extract_dict_with_slots {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind_with_slots($dict, true, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            match $codes.validity {
                TileValidity::AllValid => {
                    for &raw_code in &$codes.values[..num_rows] {
                        let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                            flat,
                            entry_hashes,
                            u32::from(raw_code),
                            groups,
                            arena,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(FusedGroupKey::Str(Some(interned)));
                        hashes_out.push(interned.hash);
                        slots_out.push(slot);
                    }
                }
                TileValidity::AllNull => {
                    let null_slot = groups.try_probe_or_insert(
                        FusedGroupKey::Str(None),
                        NULL_KEY_HASH,
                        arena,
                        budget,
                    )?;
                    keys_out.resize(num_rows, FusedGroupKey::Str(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                    slots_out.resize(num_rows, null_slot);
                }
                TileValidity::Mask(mask) => {
                    let mut cached_null_slot: Option<usize> = None;
                    for r in 0..num_rows {
                        if mask[r] {
                            let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                                flat,
                                entry_hashes,
                                u32::from($codes.values[r]),
                                groups,
                                arena,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                            slots_out.push(slot);
                        } else {
                            let null_slot = match cached_null_slot {
                                Some(s) => s,
                                None => {
                                    let s = groups.try_probe_or_insert(
                                        FusedGroupKey::Str(None),
                                        NULL_KEY_HASH,
                                        arena,
                                        budget,
                                    )?;
                                    cached_null_slot = Some(s);
                                    s
                                }
                            };
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(null_slot);
                        }
                    }
                }
            }
            Ok(())
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_dict_with_slots!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_dict_with_slots!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_dict_with_slots!(dict, codes),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_group_keys_with_slots called on non-dictionary column".to_owned(),
        )),
    }
}

/// Zero-copy fused ingestion for a dictionary-encoded string group column
/// paired with a single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or
/// `U64`) and no ordinary riders.
///
/// Represents group keys as compact 8-byte [`DictCodeRef`] handles pointing
/// into `dict_registry` with zero [`ByteArena`] byte copies, reuses cached
/// [`RetainedFlatDict::entry_hashes`] in `O(1)`, performs 2-register
/// `(code, val)` consecutive-run dedup, and scatters 24-byte
/// [`DictDistinctPair`] entries.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal zero-copy dict-grouped distinct helper passing columns, dict cache, registry, groups, stream, arena, hasher, and budget"
)]
pub(super) fn ingest_dict_key_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    stream: &mut TypedDictDistinctStream,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! run_dict_key_group {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
            let code_vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            let mut tile_hashes = 0usize;

            macro_rules! run_dict_key_nullable {
                ($s:expr, $stage:expr, $extract:ident, $hash_fn:expr) => {{
                    let mut prev_pair = None;
                    for r in 0..num_rows {
                        let gk = match $codes.validity {
                            TileValidity::AllValid => {
                                let code = u32::from(code_vals[r]);
                                if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                    DictCodeRef::new(dict_id, code)
                                } else {
                                    DictCodeRef::NULL
                                }
                            }
                            TileValidity::AllNull => DictCodeRef::NULL,
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let code = u32::from(code_vals[r]);
                                    if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                        DictCodeRef::new(dict_id, code)
                                    } else {
                                        DictCodeRef::NULL
                                    }
                                } else {
                                    DictCodeRef::NULL
                                }
                            }
                        };
                        if let Some(val) = d_col.$extract(r)? {
                            if prev_pair == Some((gk, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            prev_pair = Some((gk, val));
                            let gh = if gk.is_null() {
                                NULL_KEY_HASH
                            } else {
                                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
                            };
                            let vh = ($hash_fn)(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            $stage.try_push(
                                (gk, gh),
                                (val, vh),
                                arena,
                                dict_registry,
                                $s,
                                budget,
                            )?;
                        } else {
                            let gh = if gk.is_null() {
                                NULL_KEY_HASH
                            } else {
                                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
                            };
                            let _ = groups.try_probe_or_insert(gk, gh, dict_registry, budget)?;
                        }
                    }
                    $stage.try_flush($s, budget)?;
                    Ok(tile_hashes)
                }};
            }

            let all_keys_valid =
                matches!($codes.validity, TileValidity::AllValid) && all_vals_valid;

            match stream {
                TypedDictDistinctStream::I64(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    if all_keys_valid {
                        if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(DictCodeRef, i64)> = None;
                            for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                let gk = DictCodeRef::new(dict_id, code);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                        if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(DictCodeRef, i64)> = None;
                            for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                let val = i64::from(raw_val);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                let gk = DictCodeRef::new(dict_id, code);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                    }
                    run_dict_key_nullable!(s, stage, extract_i64, |v: i64| mix_u64(
                        v.cast_unsigned()
                    ))
                }
                TypedDictDistinctStream::I32(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    if all_keys_valid && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                        let mut prev: Option<(u32, i32)> = None;
                        let mut last_pushed: Option<(DictCodeRef, i32)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            let gk = DictCodeRef::new(dict_id, code);
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    run_dict_key_nullable!(s, stage, extract_i32, |v: i32| mix_u64(u64::from(
                        v.cast_unsigned()
                    )))
                }
                TypedDictDistinctStream::U64(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    if all_keys_valid && let Some(vals) = d_col.as_contiguous_u64_slice(num_rows) {
                        let mut prev: Option<(u32, u64)> = None;
                        let mut last_pushed: Option<(DictCodeRef, u64)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            let gk = DictCodeRef::new(dict_id, code);
                            let vh = mix_u64(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    run_dict_key_nullable!(s, stage, extract_u64, mix_u64)
                }
                TypedDictDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
                    "ingest_dict_key_single_prim_distinct called on Bytes stream".to_owned(),
                )),
            }
        }};
    }

    match g_col {
        TileColumn::DictFlatU32 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "ingest_dict_key_single_prim_distinct called on non-dictionary group column".to_owned(),
        )),
    }
}
