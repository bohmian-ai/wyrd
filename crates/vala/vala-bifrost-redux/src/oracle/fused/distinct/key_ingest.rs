#[cfg(test)]
use super::Cell;
use super::{
    Array, BinaryArray, BinaryViewArray, BoundedStringInterner, ByteArena, ContiguousIntSlice,
    ContiguousU64Slice, DataFusionError, DataFusionResult, DataType, DictCodeCache, DictCodeRef,
    DictCodeTile, DictDistinctSwwcStage, DictDistinctWorkerStream, DictGroupCodeCache,
    DictRegistry, DictTileRef, DictWorkerGroupTable, DistinctStreamSet, DistinctSwwcStage,
    DistinctValue, DistinctWorkerStream, FusedDistinctAggregator, FusedGroupKey, IngestBudget,
    Int32GroupKey, Int64GroupKey, LargeBinaryArray, LargeStringArray, LocalByteHasher,
    MergeGroupKey, NULL_KEY_HASH, PrimitiveTile, RetainedFlatDict, StringArray, StringViewArray,
    TileColumn, TileScratch, TileValidity, TypedDictDistinctStream, TypedDistinctStream,
    WorkerGroupTable, downcast, mix_u64,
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

/// Helper mapping physical integer scalar widths (`i32` / `i64`) to their
/// compact [`MergeGroupKey`] representations (`Int32GroupKey` / `Int64GroupKey`).
trait ScalarIntGroupKey: MergeGroupKey {
    /// Physical signed integer width stored inline by this group key.
    type Raw: Copy + Eq;

    /// Wraps an optional physical integer into this group key.
    fn from_opt(v: Option<Self::Raw>) -> Self;

    /// Computes the canonical 64-bit group hash for a non-null physical value.
    fn hash_raw(v: Self::Raw) -> u64;

    /// Reads row `row` from a resolved nullable primitive column view.
    fn get_resolved(
        col: &super::tile::ResolvedNullablePrimCol<'_>,
        row: usize,
    ) -> DataFusionResult<Option<Self::Raw>>;
}

impl ScalarIntGroupKey for Int32GroupKey {
    type Raw = i32;

    #[inline]
    fn from_opt(v: Option<i32>) -> Self {
        Self(v)
    }

    #[inline]
    fn hash_raw(v: i32) -> u64 {
        mix_u64(i64::from(v).cast_unsigned())
    }

    #[inline]
    fn get_resolved(
        col: &super::tile::ResolvedNullablePrimCol<'_>,
        row: usize,
    ) -> DataFusionResult<Option<i32>> {
        col.get_i32(row)
    }
}

impl ScalarIntGroupKey for Int64GroupKey {
    type Raw = i64;

    #[inline]
    fn from_opt(v: Option<i64>) -> Self {
        Self(v)
    }

    #[inline]
    fn hash_raw(v: i64) -> u64 {
        mix_u64(v.cast_unsigned())
    }

    #[inline]
    fn get_resolved(
        col: &super::tile::ResolvedNullablePrimCol<'_>,
        row: usize,
    ) -> DataFusionResult<Option<i64>> {
        col.get_i64(row)
    }
}

/// Pushes an all-valid integer group slice paired with an all-valid primitive
/// distinct slice into `stream` with consecutive-run dedup, returning the
/// number of group and value hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
#[inline]
fn run_all_valid_int_pair_loop<K, G, D, V>(
    slices: (&[G], &[D]),
    convs: (impl Fn(G) -> K::Raw, impl Fn(D) -> V, impl Fn(V) -> u64),
    stream: &mut DistinctWorkerStream<K, V>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    K: ScalarIntGroupKey,
    G: Copy,
    D: Copy,
    V: DistinctValue + Eq,
{
    let (g_slice, d_slice) = slices;
    let (g_conv, d_conv, hash_d) = convs;
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev_pair: Option<(K::Raw, V)> = None;
    let mut last_g: Option<(K::Raw, u64)> = None;
    let mut last_pushed: Option<(K, V)> = None;
    let mut tile_hashes = 0usize;
    for (&raw_g, &raw_d) in g_slice.iter().zip(d_slice.iter()) {
        let g = g_conv(raw_g);
        let val = d_conv(raw_d);
        if prev_pair == Some((g, val)) {
            stream.consecutive_hits = stream.consecutive_hits.saturating_add(1);
            continue;
        }
        let is_first = prev_pair.is_none();
        prev_pair = Some((g, val));
        let gh = if let Some((lg, lgh)) = last_g
            && lg == g
        {
            lgh
        } else {
            let h = K::hash_raw(g);
            last_g = Some((g, h));
            tile_hashes = tile_hashes.saturating_add(1);
            h
        };
        let vh = hash_d(val);
        tile_hashes = tile_hashes.saturating_add(1);
        let gk = K::from_opt(Some(g));
        if is_first {
            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
        } else {
            stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
        }
        last_pushed = Some((gk, val));
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Dispatches an all-valid integer group slice against an `i64` contiguous
/// distinct slice, returning `Ok(None)` when `d_col` is not contiguous.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
#[inline]
fn try_run_all_valid_int_to_i64<K: ScalarIntGroupKey, G: Copy>(
    g_slice: &[G],
    g_conv: impl Fn(G) -> K::Raw + Copy,
    d_col: &TileColumn<'_>,
    stream: &mut DistinctWorkerStream<K, i64>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<Option<usize>> {
    let Some(d_slice) = d_col.as_contiguous_i64_convertible(g_slice.len()) else {
        return Ok(None);
    };
    let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
    let hashes = match d_slice {
        ContiguousIntSlice::I64(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, |v| v, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::I32(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::I16(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::I8(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::U32(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::U16(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
        ContiguousIntSlice::U8(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, i64::from, hash_i64),
            stream,
            arena,
            budget,
        )?,
    };
    Ok(Some(hashes))
}

/// Dispatches an all-valid integer group slice against a `u64` contiguous
/// distinct slice, returning `Ok(None)` when `d_col` is not contiguous.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
#[inline]
fn try_run_all_valid_int_to_u64<K: ScalarIntGroupKey, G: Copy>(
    g_slice: &[G],
    g_conv: impl Fn(G) -> K::Raw + Copy,
    d_col: &TileColumn<'_>,
    stream: &mut DistinctWorkerStream<K, u64>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<Option<usize>> {
    let Some(d_slice) = d_col.as_contiguous_u64_convertible(g_slice.len()) else {
        return Ok(None);
    };
    let hashes = match d_slice {
        ContiguousU64Slice::U64(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, |v| v, mix_u64),
            stream,
            arena,
            budget,
        )?,
        ContiguousU64Slice::U32(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, u64::from, mix_u64),
            stream,
            arena,
            budget,
        )?,
        ContiguousU64Slice::U16(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, u64::from, mix_u64),
            stream,
            arena,
            budget,
        )?,
        ContiguousU64Slice::U8(d) => run_all_valid_int_pair_loop(
            (g_slice, d),
            (g_conv, u64::from, mix_u64),
            stream,
            arena,
            budget,
        )?,
    };
    Ok(Some(hashes))
}

/// Dispatches an all-valid integer group slice against a contiguous primitive
/// distinct column when available, returning `Ok(None)` to fall back to
/// nullable extraction when `d_col` is not contiguous.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or unsupported `Bytes` stream.
#[inline]
fn try_run_all_valid_int_group<K: ScalarIntGroupKey, G: Copy>(
    g_slice: &[G],
    g_conv: impl Fn(G) -> K::Raw + Copy,
    d_col: &TileColumn<'_>,
    stream: &mut TypedDistinctStream<K>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<Option<usize>> {
    match stream {
        TypedDistinctStream::I64(s) => {
            try_run_all_valid_int_to_i64(g_slice, g_conv, d_col, s, arena, budget)
        }
        TypedDistinctStream::I32(s) => {
            let Some(d) = d_col.as_contiguous_i32_slice(g_slice.len()) else {
                return Ok(None);
            };
            let hash_i32 = |v: i32| mix_u64(u64::from(v.cast_unsigned()));
            let hashes = run_all_valid_int_pair_loop(
                (g_slice, d),
                (g_conv, |v| v, hash_i32),
                s,
                arena,
                budget,
            )?;
            Ok(Some(hashes))
        }
        TypedDistinctStream::U64(s) => {
            try_run_all_valid_int_to_u64(g_slice, g_conv, d_col, s, arena, budget)
        }
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_int_key_single_prim_distinct called for Bytes stream".to_owned(),
        )),
    }
}

/// Runs nullable row-by-row single-primitive-distinct ingestion for integer
/// group keys, recording group presence for SQL `NULL` distinct values.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure or OOM.
#[inline]
fn run_nullable_int_prim<K: ScalarIntGroupKey, V: DistinctValue + Eq>(
    num_rows: usize,
    extractors: (
        impl Fn(usize) -> DataFusionResult<Option<K::Raw>>,
        impl Fn(usize) -> DataFusionResult<Option<V>>,
        impl Fn(V) -> u64,
    ),
    groups: &mut WorkerGroupTable<K>,
    stream: &mut DistinctWorkerStream<K, V>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (get_g, get_d, hash_d) = extractors;
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev_pair: Option<(Option<K::Raw>, V)> = None;
    let mut last_null_g: Option<Option<K::Raw>> = None;
    let mut last_g: Option<(Option<K::Raw>, u64)> = None;
    let mut tile_hashes = 0usize;
    let mut resolve_gh = |g: Option<K::Raw>, hashes: &mut usize| -> u64 {
        if let Some((lg, lgh)) = last_g
            && lg == g
        {
            return lgh;
        }
        let h = match g {
            Some(v) => {
                *hashes = hashes.saturating_add(1);
                K::hash_raw(v)
            }
            None => NULL_KEY_HASH,
        };
        last_g = Some((g, h));
        h
    };
    for r in 0..num_rows {
        let g = get_g(r)?;
        if let Some(val) = get_d(r)? {
            if prev_pair == Some((g, val)) {
                continue;
            }
            prev_pair = Some((g, val));
            let gh = resolve_gh(g, &mut tile_hashes);
            let vh = hash_d(val);
            tile_hashes = tile_hashes.saturating_add(1);
            stage.try_push((K::from_opt(g), gh), (val, vh), arena, stream, budget)?;
        } else if last_null_g != Some(g) {
            last_null_g = Some(g);
            let gh = resolve_gh(g, &mut tile_hashes);
            let _ = groups.try_probe_or_insert(K::from_opt(g), gh, arena, budget)?;
        }
    }
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Runs single-primitive-distinct ingestion using once-per-tile resolved
/// nullable primitive column views, returning `Ok(None)` when either column
/// cannot be resolved.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure, OOM, or `Bytes` stream.
fn try_run_resolved_nullable_int<K: ScalarIntGroupKey>(
    cols: (&TileColumn<'_>, &TileColumn<'_>, usize),
    groups: &mut WorkerGroupTable<K>,
    stream: &mut TypedDistinctStream<K>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<Option<usize>> {
    let (g_col, d_col, num_rows) = cols;
    let (Some(g_res), Some(d_res)) = (
        g_col.resolve_nullable_prim(num_rows),
        d_col.resolve_nullable_prim(num_rows),
    ) else {
        return Ok(None);
    };
    let hashes = match stream {
        TypedDistinctStream::I64(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| K::get_resolved(&g_res, r),
                |r| d_res.get_i64(r),
                |v: i64| mix_u64(v.cast_unsigned()),
            ),
            groups,
            s,
            arena,
            budget,
        )?,
        TypedDistinctStream::I32(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| K::get_resolved(&g_res, r),
                |r| d_res.get_i32(r),
                |v: i32| mix_u64(u64::from(v.cast_unsigned())),
            ),
            groups,
            s,
            arena,
            budget,
        )?,
        TypedDistinctStream::U64(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| K::get_resolved(&g_res, r),
                |r| d_res.get_u64(r),
                mix_u64,
            ),
            groups,
            s,
            arena,
            budget,
        )?,
        TypedDistinctStream::Bytes(_) => {
            return Err(DataFusionError::Internal(
                "ingest_int_key_single_prim_distinct called for Bytes stream".to_owned(),
            ));
        }
    };
    Ok(Some(hashes))
}

/// Fast-path tile ingestion for narrow 32-bit integer-keyed single-primitive-distinct
/// queries with no riders (`Int8`/`Int16`/`Int32`/`UInt8`/`UInt16`/`Date32`).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on unsupported stream/column combinations, or
/// [`DataFusionError::Execution`] on value extraction failure.
pub(super) fn ingest_int32_key_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    groups: &mut WorkerGroupTable<Int32GroupKey>,
    stream: &mut TypedDistinctStream<Int32GroupKey>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    if let Some(g_slice) = g_col.as_contiguous_i64_convertible(num_rows) {
        let fast = match g_slice {
            ContiguousIntSlice::I8(v) => {
                try_run_all_valid_int_group(v, i32::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I16(v) => {
                try_run_all_valid_int_group(v, i32::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I32(v) => {
                try_run_all_valid_int_group(v, |x| x, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::U8(v) => {
                try_run_all_valid_int_group(v, i32::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::U16(v) => {
                try_run_all_valid_int_group(v, i32::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I64(_) | ContiguousIntSlice::U32(_) => None,
        };
        if let Some(hashes) = fast {
            return Ok(hashes);
        }
    }

    if let Some(hashes) =
        try_run_resolved_nullable_int((g_col, d_col, num_rows), groups, stream, arena, budget)?
    {
        return Ok(hashes);
    }

    #[cfg(test)]
    INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(c.get().saturating_add(num_rows)));
    match stream {
        TypedDistinctStream::I64(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| g_col.extract_i32(r),
                |r| d_col.extract_i64(r),
                |v: i64| mix_u64(v.cast_unsigned()),
            ),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::I32(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| g_col.extract_i32(r),
                |r| d_col.extract_i32(r),
                |v: i32| mix_u64(u64::from(v.cast_unsigned())),
            ),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::U64(s) => run_nullable_int_prim(
            num_rows,
            (|r| g_col.extract_i32(r), |r| d_col.extract_u64(r), mix_u64),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_int32_key_single_prim_distinct called for Bytes stream".to_owned(),
        )),
    }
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
    if let Some(g_slice) = g_col.as_contiguous_i64_convertible(num_rows) {
        let fast = match g_slice {
            ContiguousIntSlice::I8(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I16(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I32(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::I64(v) => {
                try_run_all_valid_int_group(v, |x| x, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::U8(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::U16(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
            ContiguousIntSlice::U32(v) => {
                try_run_all_valid_int_group(v, i64::from, d_col, stream, arena, budget)?
            }
        };
        if let Some(hashes) = fast {
            return Ok(hashes);
        }
    }

    if let Some(hashes) =
        try_run_resolved_nullable_int((g_col, d_col, num_rows), groups, stream, arena, budget)?
    {
        return Ok(hashes);
    }

    #[cfg(test)]
    INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(c.get().saturating_add(num_rows)));
    match stream {
        TypedDistinctStream::I64(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| g_col.extract_i64(r),
                |r| d_col.extract_i64(r),
                |v: i64| mix_u64(v.cast_unsigned()),
            ),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::I32(s) => run_nullable_int_prim(
            num_rows,
            (
                |r| g_col.extract_i64(r),
                |r| d_col.extract_i32(r),
                |v: i32| mix_u64(u64::from(v.cast_unsigned())),
            ),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::U64(s) => run_nullable_int_prim(
            num_rows,
            (|r| g_col.extract_i64(r), |r| d_col.extract_u64(r), mix_u64),
            groups,
            s,
            arena,
            budget,
        ),
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
        )),
    }
}

/// Appends one non-null integer group key and its cached consecutive hash.
#[inline]
fn push_int_key<K: ScalarIntGroupKey>(
    v: K::Raw,
    prev: &mut Option<(K::Raw, u64)>,
    hashes_computed: &mut usize,
    keys_out: &mut Vec<K>,
    hashes_out: &mut Vec<u64>,
) {
    let h = if let Some((pv, ph)) = *prev
        && pv == v
    {
        ph
    } else {
        let h = K::hash_raw(v);
        *prev = Some((v, h));
        *hashes_computed = hashes_computed.saturating_add(1);
        h
    };
    keys_out.push(K::from_opt(Some(v)));
    hashes_out.push(h);
}

/// Extracts `num_rows` integer group key entries from a prepared primitive
/// integer tile, returning the number of hashes computed.
#[inline]
fn extract_prim_int_tile<K: ScalarIntGroupKey, T: Copy>(
    tile: &PrimitiveTile<'_, T>,
    num_rows: usize,
    conv: impl Fn(T) -> K::Raw,
    keys_out: &mut Vec<K>,
    hashes_out: &mut Vec<u64>,
) -> usize {
    let vals = &tile.values[..num_rows];
    let mut prev: Option<(K::Raw, u64)> = None;
    let mut hashes_computed = 0usize;
    match tile.validity {
        TileValidity::AllValid => {
            for &raw in vals {
                push_int_key(
                    conv(raw),
                    &mut prev,
                    &mut hashes_computed,
                    keys_out,
                    hashes_out,
                );
            }
        }
        TileValidity::AllNull => {
            keys_out.resize(num_rows, K::from_opt(None));
            hashes_out.resize(num_rows, NULL_KEY_HASH);
        }
        TileValidity::Mask(mask) => {
            for (r, &raw) in vals.iter().enumerate() {
                if mask[r] {
                    push_int_key(
                        conv(raw),
                        &mut prev,
                        &mut hashes_computed,
                        keys_out,
                        hashes_out,
                    );
                } else {
                    keys_out.push(K::from_opt(None));
                    hashes_out.push(NULL_KEY_HASH);
                }
            }
        }
    }
    hashes_computed
}

/// Extracts `num_rows` integer group key entries from a contiguous non-null
/// slice, returning the number of hashes computed.
#[inline]
fn extract_contiguous_int_slice<K: ScalarIntGroupKey, T: Copy>(
    vals: &[T],
    conv: impl Fn(T) -> K::Raw,
    keys_out: &mut Vec<K>,
    hashes_out: &mut Vec<u64>,
) -> usize {
    let mut prev: Option<(K::Raw, u64)> = None;
    let mut hashes_computed = 0usize;
    for &raw in vals {
        push_int_key(
            conv(raw),
            &mut prev,
            &mut hashes_computed,
            keys_out,
            hashes_out,
        );
    }
    hashes_computed
}

/// Extracts `num_rows` [`Int32GroupKey`] keys and 64-bit hashes from `col`
/// without widening narrow integer keys to 64 bits.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` cannot yield `i32` values.
pub(super) fn extract_tile_i32_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    keys_out: &mut Vec<Int32GroupKey>,
    hashes_out: &mut Vec<u64>,
) -> DataFusionResult<usize> {
    match col {
        TileColumn::I8(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i32::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::I16(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i32::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::I32(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            |v| v,
            keys_out,
            hashes_out,
        )),
        TileColumn::U8(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i32::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::U16(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i32::from,
            keys_out,
            hashes_out,
        )),
        _ => extract_tile_i32_fallback(col, num_rows, keys_out, hashes_out),
    }
}

/// Extracts `num_rows` [`Int32GroupKey`] entries from non-primitive-tile
/// columns (Arrow contiguous, Arrow nullable, or generic fallback).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` cannot yield `i32` values.
fn extract_tile_i32_fallback(
    col: &TileColumn<'_>,
    num_rows: usize,
    keys_out: &mut Vec<Int32GroupKey>,
    hashes_out: &mut Vec<u64>,
) -> DataFusionResult<usize> {
    if let Some(slice) = col.as_contiguous_i64_convertible(num_rows) {
        let hashes = match slice {
            ContiguousIntSlice::I8(v) => Some(extract_contiguous_int_slice(
                v,
                i32::from,
                keys_out,
                hashes_out,
            )),
            ContiguousIntSlice::I16(v) => Some(extract_contiguous_int_slice(
                v,
                i32::from,
                keys_out,
                hashes_out,
            )),
            ContiguousIntSlice::I32(v) => {
                Some(extract_contiguous_int_slice(v, |x| x, keys_out, hashes_out))
            }
            ContiguousIntSlice::U8(v) => Some(extract_contiguous_int_slice(
                v,
                i32::from,
                keys_out,
                hashes_out,
            )),
            ContiguousIntSlice::U16(v) => Some(extract_contiguous_int_slice(
                v,
                i32::from,
                keys_out,
                hashes_out,
            )),
            ContiguousIntSlice::I64(_) | ContiguousIntSlice::U32(_) => None,
        };
        if let Some(h) = hashes {
            return Ok(h);
        }
    }
    let mut prev: Option<(i32, u64)> = None;
    let mut hashes_computed = 0usize;
    if let Some(resolved) = col.resolve_nullable_prim(num_rows) {
        for r in 0..num_rows {
            if let Some(v) = resolved.get_i32(r)? {
                push_int_key(v, &mut prev, &mut hashes_computed, keys_out, hashes_out);
            } else {
                keys_out.push(Int32GroupKey(None));
                hashes_out.push(NULL_KEY_HASH);
            }
        }
        return Ok(hashes_computed);
    }
    for r in 0..num_rows {
        if let Some(v) = col.extract_i32(r)? {
            push_int_key(v, &mut prev, &mut hashes_computed, keys_out, hashes_out);
        } else {
            keys_out.push(Int32GroupKey(None));
            hashes_out.push(NULL_KEY_HASH);
        }
    }
    Ok(hashes_computed)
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
    match col {
        TileColumn::I8(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::I16(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::I32(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::I64(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            |v| v,
            keys_out,
            hashes_out,
        )),
        TileColumn::U8(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::U16(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        TileColumn::U32(t) => Ok(extract_prim_int_tile(
            t,
            num_rows,
            i64::from,
            keys_out,
            hashes_out,
        )),
        _ => extract_tile_i64_fallback(col, num_rows, keys_out, hashes_out),
    }
}

/// Extracts `num_rows` [`Int64GroupKey`] entries from non-primitive-tile columns
/// (Arrow contiguous, Arrow nullable, or generic fallback).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` cannot yield `i64` values.
fn extract_tile_i64_fallback(
    col: &TileColumn<'_>,
    num_rows: usize,
    keys_out: &mut Vec<Int64GroupKey>,
    hashes_out: &mut Vec<u64>,
) -> DataFusionResult<usize> {
    if let Some(slice) = col.as_contiguous_i64_convertible(num_rows) {
        let hashes = match slice {
            ContiguousIntSlice::I8(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
            ContiguousIntSlice::I16(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
            ContiguousIntSlice::I32(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
            ContiguousIntSlice::I64(v) => {
                extract_contiguous_int_slice(v, |x| x, keys_out, hashes_out)
            }
            ContiguousIntSlice::U8(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
            ContiguousIntSlice::U16(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
            ContiguousIntSlice::U32(v) => {
                extract_contiguous_int_slice(v, i64::from, keys_out, hashes_out)
            }
        };
        return Ok(hashes);
    }
    let mut prev: Option<(i64, u64)> = None;
    let mut hashes_computed = 0usize;
    if let Some(resolved) = col.resolve_nullable_prim(num_rows) {
        for r in 0..num_rows {
            if let Some(v) = resolved.get_i64(r)? {
                push_int_key(v, &mut prev, &mut hashes_computed, keys_out, hashes_out);
            } else {
                keys_out.push(Int64GroupKey(None));
                hashes_out.push(NULL_KEY_HASH);
            }
        }
        return Ok(hashes_computed);
    }
    for r in 0..num_rows {
        if let Some(v) = col.extract_i64(r)? {
            push_int_key(v, &mut prev, &mut hashes_computed, keys_out, hashes_out);
        } else {
            keys_out.push(Int64GroupKey(None));
            hashes_out.push(NULL_KEY_HASH);
        }
    }
    Ok(hashes_computed)
}

/// Extracts `num_rows` [`FusedGroupKey`]s from a [`RetainedFlatDict`] code tile
/// into `scratch.keys` and `scratch.hashes`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
fn extract_flat_dict_group_codes<C: Copy + Into<u32>>(
    dict_codes: (&RetainedFlatDict, &PrimitiveTile<'_, C>),
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (dict, codes) = dict_codes;
    dict_cache.try_bind(dict, budget)?;
    let flat = dict.flat();
    let entry_hashes = dict.entry_hashes();
    match codes.validity {
        TileValidity::AllValid => {
            for &raw_code in &codes.values[..num_rows] {
                let interned = dict_cache.resolve_or_intern(
                    flat,
                    entry_hashes,
                    raw_code.into(),
                    arena,
                    hasher,
                    budget,
                )?;
                scratch.keys.push(FusedGroupKey::Str(Some(interned)));
                scratch.hashes.push(interned.hash);
            }
        }
        TileValidity::AllNull => {
            scratch.keys.resize(num_rows, FusedGroupKey::Str(None));
            scratch.hashes.resize(num_rows, NULL_KEY_HASH);
        }
        TileValidity::Mask(mask) => {
            for (&valid, &raw_code) in mask[..num_rows].iter().zip(&codes.values[..num_rows]) {
                if valid {
                    let interned = dict_cache.resolve_or_intern(
                        flat,
                        entry_hashes,
                        raw_code.into(),
                        arena,
                        hasher,
                        budget,
                    )?;
                    scratch.keys.push(FusedGroupKey::Str(Some(interned)));
                    scratch.hashes.push(interned.hash);
                } else {
                    scratch.keys.push(FusedGroupKey::Str(None));
                    scratch.hashes.push(NULL_KEY_HASH);
                }
            }
        }
    }
    Ok(())
}

/// Extracts `num_rows` string/binary group keys from a typed Arrow array slice
/// via `str_interner`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on downcast failure or OOM.
fn extract_arrow_bytes_group_keys<A: Array + 'static>(
    array: &dyn Array,
    slice_meta: (usize, usize, usize, Option<&vortex::mask::Mask>),
    to_bytes: impl Fn(&A, usize) -> &[u8],
    interner_hasher: (&mut BoundedStringInterner, &LocalByteHasher),
    arena: &mut ByteArena,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (num_rows, offset, mask_offset, ancestor_mask) = slice_meta;
    let (str_interner, hasher) = interner_hasher;
    let typed = downcast::<A>(array)?;
    for r in 0..num_rows {
        let idx = offset + r;
        if ancestor_mask.is_some_and(|m| !m.value(mask_offset + r)) || typed.is_null(idx) {
            scratch.keys.push(FusedGroupKey::Str(None));
            scratch.hashes.push(NULL_KEY_HASH);
        } else {
            let bytes = to_bytes(typed, idx);
            let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
            scratch.keys.push(FusedGroupKey::Str(Some(interned)));
            scratch.hashes.push(interned.hash);
        }
    }
    Ok(())
}

/// Extracts `num_rows` [`FusedGroupKey`]s via per-row [`TileColumn::extract_group_key`]
/// fallback, returning the number of primitive group hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure or OOM.
fn extract_fallback_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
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
        scratch.keys.push(gk);
        scratch.hashes.push(gh);
    }
    Ok(prim_hashes)
}

/// Extracts `num_rows` [`FusedGroupKey`]s, hashes, and memoized group slots
/// from a [`RetainedFlatDict`] code tile.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
fn extract_flat_dict_codes_with_slots<C: Copy + Into<u32>>(
    dict_codes: (&RetainedFlatDict, &PrimitiveTile<'_, C>),
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    arena_hasher: (&mut ByteArena, &LocalByteHasher),
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (dict, codes) = dict_codes;
    let (arena, hasher) = arena_hasher;
    dict_cache.try_bind_with_slots(dict, true, budget)?;
    match codes.validity {
        TileValidity::AllValid => {
            for &raw_code in &codes.values[..num_rows] {
                let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                    dict,
                    raw_code.into(),
                    groups,
                    arena,
                    hasher,
                    budget,
                )?;
                scratch.keys.push(FusedGroupKey::Str(Some(interned)));
                scratch.hashes.push(interned.hash);
                scratch.slots.push(slot);
            }
        }
        TileValidity::AllNull => {
            let null_slot = groups.try_probe_or_insert(
                FusedGroupKey::Str(None),
                NULL_KEY_HASH,
                arena,
                budget,
            )?;
            scratch.keys.resize(num_rows, FusedGroupKey::Str(None));
            scratch.hashes.resize(num_rows, NULL_KEY_HASH);
            scratch.slots.resize(num_rows, null_slot);
        }
        TileValidity::Mask(mask) => {
            let mut cached_null_slot: Option<usize> = None;
            for (&valid, &raw_code) in mask[..num_rows].iter().zip(&codes.values[..num_rows]) {
                if valid {
                    let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                        dict,
                        raw_code.into(),
                        groups,
                        arena,
                        hasher,
                        budget,
                    )?;
                    scratch.keys.push(FusedGroupKey::Str(Some(interned)));
                    scratch.hashes.push(interned.hash);
                    scratch.slots.push(slot);
                } else {
                    let null_slot = if let Some(s) = cached_null_slot {
                        s
                    } else {
                        let s = groups.try_probe_or_insert(
                            FusedGroupKey::Str(None),
                            NULL_KEY_HASH,
                            arena,
                            budget,
                        )?;
                        cached_null_slot = Some(s);
                        s
                    };
                    scratch.keys.push(FusedGroupKey::Str(None));
                    scratch.hashes.push(NULL_KEY_HASH);
                    scratch.slots.push(null_slot);
                }
            }
        }
    }
    Ok(())
}

/// Pushes all-valid dictionary group codes paired with a contiguous primitive
/// distinct slice into a [`DictDistinctWorkerStream`], returning the number of
/// value hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
#[inline]
fn run_dict_key_all_valid_prim<C, D, V>(
    dict_info: (DictTileRef<'_>, u32, &[C]),
    d_slice_conv: (&[D], impl Fn(D) -> V, impl Fn(V) -> u64),
    dict_cache: &mut DictGroupCodeCache,
    stream: &mut DictDistinctWorkerStream<V>,
    stores: (&ByteArena, &DictRegistry, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    C: Copy + Into<u32>,
    D: Copy,
    V: DistinctValue + Eq,
{
    let (dict_ref, dict_id, code_vals) = dict_info;
    let (vals, d_conv, hash_d) = d_slice_conv;
    let (arena, dict_registry, hasher) = stores;
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(u32, V)> = None;
    let mut last_code: Option<(u32, u64)> = None;
    let mut last_pushed: Option<(DictCodeRef, V)> = None;
    let mut tile_hashes = 0usize;
    #[cfg(not(test))]
    let direct_hashes = (!dict_cache.has_cached_slots())
        .then(|| dict_ref.entry_hashes())
        .flatten();
    for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
        let code = raw_code.into();
        let val = d_conv(raw_val);
        if prev == Some((code, val)) {
            #[cfg(test)]
            {
                dict_cache.dedup_skips = dict_cache.dedup_skips.saturating_add(1);
            }
            continue;
        }
        let is_first = prev.is_none();
        prev = Some((code, val));
        let gh = if let Some((lc, lgh)) = last_code
            && lc == code
        {
            #[cfg(test)]
            {
                dict_cache.dedup_skips = dict_cache.dedup_skips.saturating_add(1);
            }
            lgh
        } else {
            #[cfg(not(test))]
            let h = if let Some(h) = direct_hashes.and_then(|hs| hs.get(code as usize).copied()) {
                h
            } else {
                dict_cache.resolve_hash_ref(dict_ref, code, hasher)?
            };
            #[cfg(test)]
            let h = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
            last_code = Some((code, h));
            h
        };
        let gk = DictCodeRef::new(dict_id, code);
        let vh = hash_d(val);
        tile_hashes = tile_hashes.saturating_add(1);
        if is_first {
            stage.try_push((gk, gh), (val, vh), arena, dict_registry, stream, budget)?;
        } else {
            stage.try_push_skip_last((gk, gh), (val, vh), arena, dict_registry, stream, budget)?;
        }
        last_pushed = Some((gk, val));
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Pushes nullable dictionary group codes paired with a nullable primitive
/// distinct column into a [`DictDistinctWorkerStream`], registering group
/// presence for SQL `NULL` distinct values.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure, out-of-bounds codes, or OOM.
#[inline]
fn run_dict_key_nullable_prim<C, V>(
    dict_info: (DictTileRef<'_>, u32, &PrimitiveTile<'_, C>, usize),
    extract_hash: (
        impl Fn(usize) -> DataFusionResult<Option<V>>,
        impl Fn(V) -> u64,
    ),
    dict_cache: &mut DictGroupCodeCache,
    groups: &mut DictWorkerGroupTable,
    stream: &mut DictDistinctWorkerStream<V>,
    stores: (&ByteArena, &DictRegistry, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    C: Copy + Into<u32>,
    V: DistinctValue + Eq,
{
    let (dict_ref, dict_id, codes, num_rows) = dict_info;
    let (extract_d, hash_d) = extract_hash;
    let (arena, dict_registry, hasher) = stores;
    let code_vals = &codes.values[..num_rows];
    let all_vals_valid = dict_ref.all_values_valid();
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev_pair: Option<(DictCodeRef, V)> = None;
    let mut tile_hashes = 0usize;
    for r in 0..num_rows {
        let gk = match codes.validity {
            TileValidity::AllValid => {
                let code = code_vals[r].into();
                if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                    DictCodeRef::new(dict_id, code)
                } else {
                    DictCodeRef::NULL
                }
            }
            TileValidity::Mask(mask) if mask[r] => {
                let code = code_vals[r].into();
                if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                    DictCodeRef::new(dict_id, code)
                } else {
                    DictCodeRef::NULL
                }
            }
            TileValidity::AllNull | TileValidity::Mask(_) => DictCodeRef::NULL,
        };
        if let Some(val) = extract_d(r)? {
            if prev_pair == Some((gk, val)) {
                #[cfg(test)]
                {
                    dict_cache.dedup_skips = dict_cache.dedup_skips.saturating_add(1);
                }
                continue;
            }
            prev_pair = Some((gk, val));
            let gh = if gk.is_null() {
                NULL_KEY_HASH
            } else {
                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
            };
            let vh = hash_d(val);
            tile_hashes = tile_hashes.saturating_add(1);
            stage.try_push((gk, gh), (val, vh), arena, dict_registry, stream, budget)?;
        } else {
            let gh = if gk.is_null() {
                NULL_KEY_HASH
            } else {
                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
            };
            let _ = groups.try_probe_or_insert(gk, gh, dict_registry, budget)?;
        }
    }
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Dispatches zero-copy dictionary-key `i64` distinct ingestion for one
/// concrete dictionary code width `C`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, out-of-bounds codes, or extraction failure.
fn run_dict_key_single_prim_i64<C: Copy + Into<u32>>(
    dict_info: (
        DictTileRef<'_>,
        u32,
        &PrimitiveTile<'_, C>,
        &TileColumn<'_>,
        usize,
    ),
    all_keys_valid: bool,
    dict_cache: &mut DictGroupCodeCache,
    groups: &mut DictWorkerGroupTable,
    stream: &mut DictDistinctWorkerStream<i64>,
    stores: (&ByteArena, &DictRegistry, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (dict_ref, dict_id, codes, d_col, num_rows) = dict_info;
    let code_vals = &codes.values[..num_rows];
    let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
    if all_keys_valid {
        if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
            return run_dict_key_all_valid_prim(
                (dict_ref, dict_id, code_vals),
                (vals, |v| v, hash_i64),
                dict_cache,
                stream,
                stores,
                budget,
            );
        }
        if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
            return run_dict_key_all_valid_prim(
                (dict_ref, dict_id, code_vals),
                (vals, i64::from, hash_i64),
                dict_cache,
                stream,
                stores,
                budget,
            );
        }
    }
    run_dict_key_nullable_prim(
        (dict_ref, dict_id, codes, num_rows),
        (|r| d_col.extract_i64(r), hash_i64),
        dict_cache,
        groups,
        stream,
        stores,
        budget,
    )
}

/// Dispatches zero-copy dictionary-key single-primitive-distinct ingestion for
/// one concrete dictionary code width `C`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, out-of-bounds codes, or unsupported types.
fn run_dict_key_single_prim_codes<C: Copy + Into<u32>>(
    dict_codes: (
        DictTileRef<'_>,
        &PrimitiveTile<'_, C>,
        &TileColumn<'_>,
        usize,
    ),
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    stream: &mut TypedDictDistinctStream,
    arena_hasher: (&ByteArena, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (dict_ref, codes, d_col, num_rows) = dict_codes;
    let (arena, hasher) = arena_hasher;
    let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
    let code_vals = &codes.values[..num_rows];
    let all_keys_valid =
        matches!(codes.validity, TileValidity::AllValid) && dict_ref.all_values_valid();
    let stores = (arena, &*dict_registry, hasher);
    match stream {
        TypedDictDistinctStream::I64(s) => run_dict_key_single_prim_i64(
            (dict_ref, dict_id, codes, d_col, num_rows),
            all_keys_valid,
            dict_cache,
            groups,
            s,
            stores,
            budget,
        ),
        TypedDictDistinctStream::I32(s) => {
            let hash_i32 = |v: i32| mix_u64(u64::from(v.cast_unsigned()));
            if all_keys_valid && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                return run_dict_key_all_valid_prim(
                    (dict_ref, dict_id, code_vals),
                    (vals, |v| v, hash_i32),
                    dict_cache,
                    s,
                    stores,
                    budget,
                );
            }
            run_dict_key_nullable_prim(
                (dict_ref, dict_id, codes, num_rows),
                (|r| d_col.extract_i32(r), hash_i32),
                dict_cache,
                groups,
                s,
                stores,
                budget,
            )
        }
        TypedDictDistinctStream::U64(s) => {
            if all_keys_valid && let Some(vals) = d_col.as_contiguous_u64_slice(num_rows) {
                return run_dict_key_all_valid_prim(
                    (dict_ref, dict_id, code_vals),
                    (vals, |v| v, mix_u64),
                    dict_cache,
                    s,
                    stores,
                    budget,
                );
            }
            run_dict_key_nullable_prim(
                (dict_ref, dict_id, codes, num_rows),
                (|r| d_col.extract_u64(r), mix_u64),
                dict_cache,
                groups,
                s,
                stores,
                budget,
            )
        }
        TypedDictDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_dict_key_single_prim_distinct called on Bytes stream".to_owned(),
        )),
    }
}

/// Extracts `num_rows` group keys from an Arrow fallback [`TileColumn`] into
/// `scratch`, returning the number of primitive group hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on downcast failure, extraction error, or OOM.
fn extract_arrow_or_fallback_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    interner_hasher: (&mut BoundedStringInterner, &LocalByteHasher),
    arena: &mut ByteArena,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (str_interner, hasher) = interner_hasher;
    if let TileColumn::Arrow {
        array,
        offset,
        mask_offset,
        ancestor_mask,
    } = col
    {
        let meta = (num_rows, *offset, *mask_offset, *ancestor_mask);
        let ih = (&mut *str_interner, hasher);
        match array.data_type() {
            DataType::Utf8 => {
                extract_arrow_bytes_group_keys::<StringArray>(
                    *array,
                    meta,
                    |a, i| a.value(i).as_bytes(),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            DataType::LargeUtf8 => {
                extract_arrow_bytes_group_keys::<LargeStringArray>(
                    *array,
                    meta,
                    |a, i| a.value(i).as_bytes(),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            DataType::Utf8View => {
                extract_arrow_bytes_group_keys::<StringViewArray>(
                    *array,
                    meta,
                    |a, i| a.value(i).as_bytes(),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            DataType::Binary => {
                extract_arrow_bytes_group_keys::<BinaryArray>(
                    *array,
                    meta,
                    |a, i| a.value(i),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            DataType::LargeBinary => {
                extract_arrow_bytes_group_keys::<LargeBinaryArray>(
                    *array,
                    meta,
                    |a, i| a.value(i),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            DataType::BinaryView => {
                extract_arrow_bytes_group_keys::<BinaryViewArray>(
                    *array,
                    meta,
                    |a, i| a.value(i),
                    ih,
                    arena,
                    scratch,
                    budget,
                )?;
                return Ok(0);
            }
            _ => {}
        }
    }
    extract_fallback_group_keys(col, num_rows, str_interner, arena, hasher, scratch, budget)
}

impl FusedDistinctAggregator {
    /// Extracts `num_rows` group keys and hashes from `col` into
    /// [`Self::scratch`], applying [`DictCodeCache`] for dictionary-encoded
    /// string/binary columns and [`BoundedStringInterner`] for non-dictionary
    /// `ArrowFallback` string/binary columns while strictly pre-admitting all
    /// capacity increases via `accounted`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
    /// [`DataFusionError::Execution`] for unsupported column types.
    pub(super) fn extract_tile_group_keys(
        &mut self,
        col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<usize> {
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        if let Some((dict, code_tile)) = col.as_flat_dict_tile() {
            match code_tile {
                DictCodeTile::U32(codes) => extract_flat_dict_group_codes(
                    (dict, codes),
                    num_rows,
                    &mut self.caches.group_dict_cache,
                    &mut self.arena,
                    &self.caches.hasher,
                    &mut self.scratch,
                    &mut budget,
                )?,
                DictCodeTile::U16(codes) => extract_flat_dict_group_codes(
                    (dict, codes),
                    num_rows,
                    &mut self.caches.group_dict_cache,
                    &mut self.arena,
                    &self.caches.hasher,
                    &mut self.scratch,
                    &mut budget,
                )?,
                DictCodeTile::U8(codes) => extract_flat_dict_group_codes(
                    (dict, codes),
                    num_rows,
                    &mut self.caches.group_dict_cache,
                    &mut self.arena,
                    &self.caches.hasher,
                    &mut self.scratch,
                    &mut budget,
                )?,
            }
            *accounted = budget.accounted;
            return Ok(0);
        }
        let hashes = extract_arrow_or_fallback_group_keys(
            col,
            num_rows,
            (&mut self.caches.str_interner, &self.caches.hasher),
            &mut self.arena,
            &mut self.scratch,
            &mut budget,
        )?;
        *accounted = budget.accounted;
        Ok(hashes)
    }

    /// Extracts `num_rows` dictionary-encoded group keys, hashes, and memoized
    /// [`WorkerGroupTable`] slots into [`Self::scratch`], interning each unique
    /// dictionary code and probing `groups` at most once per dictionary slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes or
    /// non-dictionary column input.
    pub(super) fn extract_tile_dict_group_keys_with_slots(
        &mut self,
        col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<()> {
        self.scratch.slots.clear();
        let Some((dict, code_tile)) = col.as_flat_dict_tile() else {
            return Err(DataFusionError::Internal(
                "extract_tile_dict_group_keys_with_slots called on non-dictionary column"
                    .to_owned(),
            ));
        };
        let DistinctStreamSet::Grouped { groups, .. } = &mut self.stream_set else {
            return Err(DataFusionError::Internal(
                "extract_tile_dict_group_keys_with_slots requires Grouped stream set".to_owned(),
            ));
        };
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        match code_tile {
            DictCodeTile::U32(codes) => extract_flat_dict_codes_with_slots(
                (dict, codes),
                num_rows,
                &mut self.caches.group_dict_cache,
                groups,
                (&mut self.arena, &self.caches.hasher),
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U16(codes) => extract_flat_dict_codes_with_slots(
                (dict, codes),
                num_rows,
                &mut self.caches.group_dict_cache,
                groups,
                (&mut self.arena, &self.caches.hasher),
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U8(codes) => extract_flat_dict_codes_with_slots(
                (dict, codes),
                num_rows,
                &mut self.caches.group_dict_cache,
                groups,
                (&mut self.arena, &self.caches.hasher),
                &mut self.scratch,
                &mut budget,
            )?,
        }
        *accounted = budget.accounted;
        Ok(())
    }

    /// Zero-copy fused ingestion for a dictionary-encoded string group column
    /// paired with a single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or
    /// `U64`) and no ordinary riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
    /// [`DataFusionError::Execution`] for unsupported column types.
    pub(super) fn ingest_dict_key_single_prim_distinct(
        &mut self,
        g_col: &TileColumn<'_>,
        d_col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<usize> {
        let Some((dict_ref, code_tile)) = g_col.as_dict_tile() else {
            return Err(DataFusionError::Internal(
                "ingest_dict_key_single_prim_distinct called on non-dictionary group column"
                    .to_owned(),
            ));
        };
        let DistinctStreamSet::GroupedDict { groups, streams } = &mut self.stream_set else {
            return Err(DataFusionError::Internal(
                "ingest_dict_key_single_prim_distinct requires GroupedDict stream set".to_owned(),
            ));
        };
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        let hashes = match code_tile {
            DictCodeTile::U32(codes) => run_dict_key_single_prim_codes(
                (dict_ref, codes, d_col, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &mut streams[0],
                (&self.arena, &self.caches.hasher),
                &mut budget,
            )?,
            DictCodeTile::U16(codes) => run_dict_key_single_prim_codes(
                (dict_ref, codes, d_col, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &mut streams[0],
                (&self.arena, &self.caches.hasher),
                &mut budget,
            )?,
            DictCodeTile::U8(codes) => run_dict_key_single_prim_codes(
                (dict_ref, codes, d_col, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &mut streams[0],
                (&self.arena, &self.caches.hasher),
                &mut budget,
            )?,
        };
        *accounted = budget.accounted;
        Ok(hashes)
    }
}
