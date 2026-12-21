//! Direct typed tile loops for single-argument `COUNT(DISTINCT)` pairs: one
//! integer group over an integer argument, emitting flagged `[g, d, flags, ..]`
//! or proven non-null identity `[g, d, ..]` records, and [`TypedPairTile`]
//! for any mix of integer and dictionary group keys without riders.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use crate::engine::MINCODE_NONE;
use crate::engine::block_store::BlockStore;
use crate::engine::distinct::{SINGLE_ARG_PAIR_MAX_WORDS, SingleArgPairLayout};
use crate::engine::key::CodeRepresentative;
use crate::engine::t1::T1Writer;
use crate::engine::t1_batch::T1FixedBatch;
use crate::vortex_scan::prepared_lanes::dict::PreparedDictLane;

#[cfg(any(test, feature = "test-support"))]
use super::super::extract::force_route_collision;
use super::super::extract::{
    ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols, ResolvedValidity, RunRiders,
    extract_resolved_rider_value, is_int_num_slice, read_int_slice_word,
};
use super::super::plan::{DistinctEngineLayout, GroupColRep};
use super::super::spec::DistinctValKind;
use super::{TileIngestSink, flush_carried_pair, fold_adjacent_riders_into_carried};

/// Stages one fixed-width record into `batch`, counting test participation
/// only on the batched path so reverting to scalar `T1Writer` pushes fails.
///
/// # Errors
///
/// Propagates [`T1FixedBatch::push`] errors.
#[inline]
fn push_batched_rec<const W: usize>(
    batch: &mut T1FixedBatch<W>,
    rec: [u64; W],
    t1: &mut T1Writer<'_, '_>,
    store: &mut BlockStore,
    #[cfg(test)] counter: &mut usize,
) -> DataFusionResult<()> {
    #[cfg(test)]
    {
        *counter += 1;
    }
    batch.push(rec, t1, store)
}

/// Reads canonical `(group, distinct, flags)` words for one integer tile row, zeroing nulls.
///
/// `row` indexes both lanes' values and validity.
///
/// # Panics
///
/// Panics if `row` is out of bounds for either lane.
#[inline]
fn read_grouped_int_keys(
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    row: usize,
    all_valid: bool,
) -> (u64, u64, u64) {
    let (g_vals, g_val) = group_lane;
    let (d_vals, d_val) = distinct_lane;
    if all_valid {
        return (
            read_int_slice_word(g_vals, row),
            read_int_slice_word(d_vals, row),
            0,
        );
    }
    let gv = g_val.is_valid(row);
    let dv = d_val.is_valid(row);
    let g = read_int_slice_word(g_vals, row) * u64::from(gv);
    let d = read_int_slice_word(d_vals, row) * u64::from(dv);
    (g, d, u64::from(!gv) | (u64::from(!dv) << 1))
}

/// Builds the no-rider pair by value: flagged `[g, d, flags, 1]` for
/// `W == 4`, identity `[g, d, 1]` for `W == 3` (whose third word, the
/// sentinel, overwrites `flags`), so [`T1Writer::push_fixed`] stores each
/// word once into its destination slot.
///
/// # Panics
///
/// Panics if `W < 3`.
#[inline]
const fn grouped_pair<const W: usize>(g: u64, d: u64, flags: u64) -> [u64; W] {
    let mut rec = [0; W];
    (rec[0], rec[1], rec[2]) = (g, d, flags);
    rec[W - 1] = 1;
    rec
}

/// Stages an all-valid `(group, distinct)` typed slice pair into a tile-local
/// [`T1FixedBatch`]`::<W>` as [`grouped_pair`]`::<W>` records with adjacent
/// duplicate collapse and zero per-row slice enum dispatch, flushing once at
/// successful tile exit.
///
/// `tile_len` rows are read from each slice, and `W` is the pair record
/// width the writer's descriptor declares.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion or flush fails.
///
/// # Panics
///
/// Panics if `tile_len` exceeds either slice or `W < 3`.
fn push_grouped_int_all_valid_slices<const W: usize, G: Copy, D: Copy>(
    (g_slice, d_slice, tile_len): (&[G], &[D], usize),
    to_g: impl Fn(G) -> u64,
    to_d: impl Fn(D) -> u64,
    t1: &mut T1Writer<'_, '_>,
    block_store: &mut BlockStore,
    #[cfg(test)] counter: &mut usize,
) -> DataFusionResult<()> {
    let mut batch = T1FixedBatch::<W>::new();
    let mut prev: Option<(u64, u64)> = None;
    for (&gr, &dr) in g_slice[..tile_len].iter().zip(&d_slice[..tile_len]) {
        let g = to_g(gr);
        let d = to_d(dr);
        if prev == Some((g, d)) {
            continue;
        }
        prev = Some((g, d));
        push_batched_rec(
            &mut batch,
            grouped_pair::<W>(g, d, 0),
            t1,
            block_store,
            #[cfg(test)]
            counter,
        )?;
    }
    batch.flush(t1, block_store)
}

/// Pushes one no-rider grouped integer tile into `t1` through a tile-local
/// [`T1FixedBatch`]`::<W>` as [`grouped_pair`]`::<W>` records with adjacent
/// duplicate collapse: typed slice loops for all-valid `I32`/`I64` groups over
/// `I64` arguments, otherwise per-row lane reads with null flags.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion or flush fails.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `W < 3`.
fn push_grouped_int_pairs<const W: usize>(
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
    #[cfg(test)] counter: &mut usize,
) -> DataFusionResult<()> {
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let s32 = |v: i32| i64::from(v).cast_unsigned();
    let s64 = i64::cast_unsigned;
    match (group_lane.0, distinct_lane.0) {
        (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
            push_grouped_int_all_valid_slices::<W, _, _>(
                (g, d, tile_len),
                s32,
                s64,
                t1,
                bs,
                #[cfg(test)]
                counter,
            )
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            push_grouped_int_all_valid_slices::<W, _, _>(
                (g, d, tile_len),
                s64,
                s64,
                t1,
                bs,
                #[cfg(test)]
                counter,
            )
        }
        _ => {
            let mut batch = T1FixedBatch::<W>::new();
            let mut prev: Option<(u64, u64, u64)> = None;
            for row in 0..tile_len {
                let k = read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
                if prev != Some(k) {
                    prev = Some(k);
                    push_batched_rec(
                        &mut batch,
                        grouped_pair::<W>(k.0, k.1, k.2),
                        t1,
                        bs,
                        #[cfg(test)]
                        counter,
                    )?;
                }
            }
            batch.flush(t1, bs)
        }
    }
}

/// One integer lane of the grouped integer distinct tile: values + validity.
/// Lanes resolved for identity (flag-free) pairs are always all-valid.
type GroupedIntLane<'a> = (ResolvedNumSlice<'a>, ResolvedValidity<'a>);

/// Resolves single-int group and single-int distinct numeric lanes if eligible.
///
/// `sink.group_v_pos[0]` and `sink.distinct_v_pos[0]` are the tile column
/// positions of the group and distinct columns inside `resolved`; the
/// layout checks run first, so a non-matching layout returns `None` before
/// either position is read.
///
/// # Panics
///
/// Panics if an eligible layout's position list is empty or a position is
/// out of bounds for `resolved`.
fn resolve_grouped_int_lanes<'a>(
    sink: &TileIngestSink<'_>,
    resolved: &'a ResolvedTileCols<'a>,
) -> Option<(GroupedIntLane<'a>, GroupedIntLane<'a>)> {
    if sink.layout.group_cols.len() != 1
        || sink.layout.group_words != 1
        || sink.layout.spec.distincts.len() != 1
    {
        return None;
    }
    let g_signed = match sink.layout.group_cols[0] {
        GroupColRep::SignedI64 { .. } => true,
        GroupColRep::UnsignedU64 { .. } => false,
        _ => return None,
    };
    let d_signed = match sink.layout.spec.distincts[0].val_kind {
        DistinctValKind::I32 | DistinctValKind::I64 => true,
        DistinctValKind::U64 => false,
        DistinctValKind::Bytes => return None,
    };
    let pair_desc = &sink.layout.fold.record;
    let distinct = sink.layout.fold.distinct.as_ref()?;
    let flagged = pair_desc.key_words == 3
        && distinct.flags_word == Some(2)
        && distinct.null_argument_bit == Some(1);
    let identity = pair_desc.key_words == 2 && distinct.flags_word.is_none();
    if !(flagged || identity) || pair_desc.words() > 16 {
        return None;
    }
    let ResolvedTileCol::Numeric {
        values: g_vals,
        validity: g_val,
    } = *resolved.get(sink.group_v_pos[0])
    else {
        return None;
    };
    let ResolvedTileCol::Numeric {
        values: d_vals,
        validity: d_val,
    } = *resolved.get(sink.distinct_v_pos[0])
    else {
        return None;
    };
    if !is_int_num_slice(g_vals, g_signed) || !is_int_num_slice(d_vals, d_signed) {
        return None;
    }
    // Identity pairs have no flags word, so only all-valid lanes run here.
    if identity
        && !(matches!(g_val, ResolvedValidity::AllValid)
            && matches!(d_val, ResolvedValidity::AllValid))
    {
        return None;
    }
    Some(((g_vals, g_val), (d_vals, d_val)))
}

/// Direct fixed-width tile loop for single integer group + single integer `COUNT(DISTINCT)`
/// with or without riders, bypassing `resolved_col_rows_equal` and `ExtractCtx` setup.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if carried-pair flush, rider folding, or `t1` insertion fails.
pub(super) fn try_ingest_grouped_int_distinct_tile(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<bool> {
    let Some((group_lane, distinct_lane)) = resolve_grouped_int_lanes(sink, resolved) else {
        flush_carried_pair(sink, t1)?;
        return Ok(false);
    };
    let pair_desc = &sink.layout.fold.record;
    let pair_rw = pair_desc.words();
    let num_riders = sink.layout.carried_riders().len();
    let key_words = pair_desc.key_words;
    if num_riders == 0 && pair_rw == key_words + 1 && pair_desc.sentinel() == key_words {
        flush_carried_pair(sink, t1)?;
        // `resolve_grouped_int_lanes` admits only 2- or 3-word keys here.
        let bs = &mut *sink.block_store;
        if pair_rw == 3 {
            push_grouped_int_pairs::<3>(
                group_lane,
                distinct_lane,
                tile_len,
                t1,
                bs,
                #[cfg(test)]
                &mut sink.fixed_batch_pushes[0],
            )?;
        } else {
            push_grouped_int_pairs::<4>(
                group_lane,
                distinct_lane,
                tile_len,
                t1,
                bs,
                #[cfg(test)]
                &mut sink.fixed_batch_pushes[0],
            )?;
        }
        *sink.input_rows += tile_len;
        *sink.qualifying_rows += tile_len;
        *sink.emitted_pairs += tile_len;
        return Ok(true);
    }

    if num_riders == 0 {
        flush_carried_pair(sink, t1)?;
        return Ok(false);
    }
    ingest_grouped_int_with_riders(sink, resolved, group_lane, distinct_lane, tile_len, t1)?;
    Ok(true)
}

/// Stages the completed carried pair in `sink` into `batch` for fixed width
/// `W`, clearing `sink.carried_key` once after staging succeeds so a refused
/// push or flush leaves the carry untouched.
///
/// # Errors
///
/// Returns [`DataFusionError`] if staging or flushing a full batch fails.
///
/// # Panics
///
/// Panics if `W` does not equal the layout's pair record width or if
/// `sink.carried_pair` is shorter than `W`.
fn stage_closed_pair<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
    batch: &mut T1FixedBatch<W>,
) -> DataFusionResult<()> {
    if sink.carried_key.is_some() {
        let pair_rw = sink.layout.fold.record.words();
        assert_eq!(W, pair_rw, "fixed rider batch width mismatch");
        let mut rec = [0_u64; W];
        rec.copy_from_slice(&sink.carried_pair[..W]);
        push_batched_rec(
            batch,
            rec,
            t1,
            sink.block_store,
            #[cfg(test)]
            &mut sink.fixed_batch_pushes[1],
        )?;
        *sink.carried_key = None;
    }
    Ok(())
}

/// Folds grouped integer distinct tiles one run of identical
/// `(group, distinct, flags)` keys at a time through tile-bound `riders`,
/// staging each closed run in a tile-local [`T1FixedBatch`]`::<W>` that
/// flushes once on successful exit while keeping the open pair carried
/// across tile boundaries.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold, `T1` insertion, or batch flush failure.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane, `W` does not equal the layout's pair
/// record width, or `sink.carried_pair` is shorter than the pair record.
fn ingest_grouped_int_runs<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let mut batch = T1FixedBatch::<W>::new();
    dispatch_grouped_int_runs(
        sink,
        riders,
        group_lane,
        distinct_lane,
        tile_len,
        t1,
        |s, w| stage_closed_pair(s, w, &mut batch),
    )?;
    batch.flush(t1, sink.block_store)
}

/// Selects the lane-specialized key reader for one tile and drives
/// [`fold_grouped_int_runs`] with `close_pair`. Keeping `close_pair` generic
/// lets variable-width layouts call [`flush_carried_pair`] without
/// instantiating a fixed-width [`T1FixedBatch`].
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold or `close_pair` failure.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `sink.carried_pair` is shorter
/// than the pair record.
fn dispatch_grouped_int_runs(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
    close_pair: impl FnMut(&mut TileIngestSink<'_>, &mut T1Writer<'_, '_>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let s64 = i64::cast_unsigned;
    match (group_lane.0, distinct_lane.0) {
        (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            let key_at = |row: usize| (s64(i64::from(g[row])), s64(d[row]), 0);
            fold_grouped_int_runs(sink, riders, key_at, tile_len, t1, close_pair)
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            let key_at = |row: usize| (s64(g[row]), s64(d[row]), 0);
            fold_grouped_int_runs(sink, riders, key_at, tile_len, t1, close_pair)
        }
        _ => {
            let key_at = |row| read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
            fold_grouped_int_runs(sink, riders, key_at, tile_len, t1, close_pair)
        }
    }
}

/// Run loop of [`dispatch_grouped_int_runs`] over one tile whose canonical
/// `(group, distinct, flags)` row keys come from `key_at`: each maximal run
/// of equal keys opens (or extends) the carried pair and folds every run row
/// into its riders, closing any prior carried pair via `close_pair`.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold or `close_pair` failure.
///
/// # Panics
///
/// Panics if `key_at` panics for a row below `tile_len` or
/// `sink.carried_pair` is shorter than the pair record.
fn fold_grouped_int_runs(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    key_at: impl Fn(usize) -> (u64, u64, u64),
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
    mut close_pair: impl FnMut(&mut TileIngestSink<'_>, &mut T1Writer<'_, '_>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let (pair_rw, sentinel) = (pair_desc.words(), pair_desc.sentinel());
    let mut row = 0;
    while row < tile_len {
        let key = key_at(row);
        let mut end = row + 1;
        while end < tile_len && key_at(end) == key {
            end += 1;
        }
        if *sink.carried_key != Some(key) {
            close_pair(sink, t1)?;
            let carried = &mut sink.carried_pair[..pair_rw];
            carried.fill(0);
            (carried[0], carried[1]) = (key.0, key.1);
            if pair_desc.key_words == 3 {
                carried[2] = key.2;
            }
            carried[sentinel] = 1;
            *sink.carried_key = Some(key);
        }
        riders.fold_run(row..end, &mut sink.carried_pair[..pair_rw])?;
        row = end;
    }
    Ok(())
}

/// Ingests a single-int group + single-int distinct tile with riders directly into `t1`,
/// folding adjacent `(group, distinct, flags)` pairs in place and carrying runs across tiles.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if rider folding, carried-pair flush, or `t1` insertion fails.
///
/// # Panics
///
/// Panics if the pair layout has no validity word; layouts with carried
/// riders always reserve one.
fn ingest_grouped_int_with_riders(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let (pair_rw, key_words) = (pair_desc.words(), pair_desc.key_words);
    let carried_riders = sink.layout.carried_riders();
    let num_riders = carried_riders.len();
    let v_off = pair_desc.validity.expect("validity when riders > 0");
    if let Some(runs) = RunRiders::bind(
        carried_riders,
        sink.rider_v_pos,
        |pos| resolved.get(pos),
        pair_desc,
    ) {
        let lanes = (group_lane, distinct_lane);
        match pair_rw {
            5 => ingest_grouped_int_runs::<5>(sink, &runs, lanes.0, lanes.1, tile_len, t1)?,
            6 => ingest_grouped_int_runs::<6>(sink, &runs, lanes.0, lanes.1, tile_len, t1)?,
            7 => ingest_grouped_int_runs::<7>(sink, &runs, lanes.0, lanes.1, tile_len, t1)?,
            8 => ingest_grouped_int_runs::<8>(sink, &runs, lanes.0, lanes.1, tile_len, t1)?,
            _ => dispatch_grouped_int_runs(
                sink,
                &runs,
                lanes.0,
                lanes.1,
                tile_len,
                t1,
                flush_carried_pair,
            )?,
        }
    } else {
        let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
            && matches!(distinct_lane.1, ResolvedValidity::AllValid);
        let sentinel = pair_desc.sentinel();
        let all_count_star = carried_riders
            .iter()
            .all(|r| matches!(r.kind, crate::fused::merge::RiderKind::CountStar));
        let mut carried = *sink.carried_pair;
        let mut prev = *sink.carried_key;
        for row in 0..tile_len {
            let (g, d, flags) = read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
            if prev == Some((g, d, flags)) {
                fold_adjacent_riders_into_carried(
                    sink,
                    resolved,
                    row,
                    all_count_star,
                    &mut carried[..pair_rw],
                )?;
                continue;
            }
            if prev.is_some() {
                t1.push(&carried[..pair_rw], sink.block_store)?;
            }
            prev = Some((g, d, flags));
            carried[..pair_rw].fill(0);
            (carried[0], carried[1]) = (g, d);
            if key_words == 3 {
                carried[2] = flags;
            }
            carried[sentinel] = 1;
            let mut rider_null_seen = false;
            for (r_idx, rider) in carried_riders.iter().enumerate() {
                let dst_off = key_words + rider.rider_word_off;
                let valid = match sink.rider_v_pos[r_idx] {
                    None => {
                        carried[dst_off] = 1;
                        true
                    }
                    Some(v_pos) => extract_resolved_rider_value(
                        &rider.kind,
                        resolved.get(v_pos),
                        row,
                        &mut carried[dst_off..dst_off + rider.word_len],
                    )?,
                };
                if valid {
                    carried[v_off + (rider.valid_bit / 64)] |= 1_u64 << (rider.valid_bit % 64);
                } else {
                    rider_null_seen = true;
                }
            }
            if rider_null_seen {
                crate::engine::set_record_null_seen(pair_desc, &mut carried[..pair_rw]);
            }
        }
        *sink.carried_pair = carried;
        *sink.carried_key = prev;
    }
    *sink.input_rows += tile_len;
    *sink.qualifying_rows += tile_len;
    *sink.emitted_pairs += tile_len;
    *sink.rider_contributions += tile_len.saturating_mul(num_riders);
    Ok(())
}

/// One group key lane of a [`TypedPairTile`].
#[derive(Clone, Copy)]
enum PairGroupLane<'a> {
    /// Integer key read as one canonical word at `key_word`.
    Int {
        key_word: usize,
        values: ResolvedNumSlice<'a>,
        validity: ResolvedValidity<'a>,
    },
    /// Dictionary key imaged as its `[fp lo, fp hi]` fingerprint at
    /// `key_word`, with representative rider `rep`.
    Dict {
        key_word: usize,
        rep: usize,
        codes: &'a [u32],
        validity: ResolvedValidity<'a>,
        lane: &'a PreparedDictLane,
        part_id: u32,
    },
}

impl PairGroupLane<'_> {
    /// Returns the raw row value (integer word or dictionary code), `None`
    /// for SQL `NULL`. Equal raw values within one tile image equal pairs;
    /// unequal codes may still image equal fingerprints.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the lane.
    #[inline]
    fn raw(self, row: usize) -> Option<u64> {
        match self {
            Self::Int {
                values, validity, ..
            } => validity
                .is_valid(row)
                .then(|| read_int_slice_word(values, row)),
            Self::Dict {
                codes, validity, ..
            } => validity.is_valid(row).then(|| u64::from(codes[row])),
        }
    }
}

/// Distinct argument lane of a [`TypedPairTile`].
#[derive(Clone, Copy)]
enum PairArg<'a> {
    /// Integer argument read as one canonical word.
    Int(ResolvedNumSlice<'a>),
    /// Dictionary argument read as its 128-bit fingerprint.
    Fingerprints(&'a [[u64; 2]]),
}

/// The single-dictionary-group, integer-argument shape of a [`TypedPairTile`]
/// (Q13's `GROUP BY dict, COUNT(DISTINCT int)`), bound once so its tile loop
/// compares fixed-width canonical scalars instead of runtime-width pair
/// slices. Binds only when the canonical image is exactly
/// `[fp lo, fp hi, arg, flags?]` with the flags word at index 3.
#[derive(Clone, Copy)]
struct DictIntPair<'a> {
    codes: &'a [u32],
    validity: ResolvedValidity<'a>,
    lane: &'a PreparedDictLane,
    part_id: u32,
    values: ResolvedNumSlice<'a>,
    /// Canonical null-flags word, absent on proven non-null identity layouts.
    flags_word: Option<usize>,
    /// Flags bit a SQL `NULL` argument sets. On a non-null identity layout
    /// it is a nonzero sentinel, so a `NULL` row never matches the retained
    /// all-valid image and reaches the layout's non-null violation error.
    null_argument_mask: u64,
}

impl<'a> DictIntPair<'a> {
    /// Binds the specialized shape from a bound tile's lanes, or returns
    /// `None` for any other group or argument shape or canonical geometry.
    fn bind(
        layout: &DistinctEngineLayout,
        groups: &[Option<PairGroupLane<'a>>; SINGLE_ARG_PAIR_MAX_WORDS],
        arg: PairArg<'a>,
    ) -> Option<Self> {
        let distinct = layout.fold.distinct.as_ref()?;
        let flags_word = distinct.flags_word;
        let (
            [
                Some(PairGroupLane::Dict {
                    key_word: 0,
                    codes,
                    validity,
                    lane,
                    part_id,
                    ..
                }),
                rest @ ..,
            ],
            PairArg::Int(values),
        ) = (groups, arg)
        else {
            return None;
        };
        let canonical = distinct.group_words == 2
            && distinct.argument_words == 1
            && layout.fold.record.key_words == 3 + usize::from(flags_word.is_some())
            && flags_word.is_none_or(|fw| fw == 3);
        (canonical && rest.iter().all(Option::is_none)).then_some(Self {
            codes,
            validity: *validity,
            lane,
            part_id: *part_id,
            values,
            flags_word,
            null_argument_mask: 1 << distinct.null_argument_bit.unwrap_or(1),
        })
    }
}

/// The `(integer group, dictionary group, integer argument)` shape of a
/// [`TypedPairTile`] (Q11's `GROUP BY int, dict, COUNT(DISTINCT int)`) over a
/// tile whose group lanes and `i64` argument are all valid and whose
/// dictionary has no null entries, bound once per tile so its loop reads
/// bare slices and compares fixed-width canonical scalars. Binds only when
/// the canonical image is exactly `[g, fp lo, fp hi, arg, flags?]` with the
/// flags word at index 4 and the representative right after the image.
#[derive(Clone, Copy)]
struct IntDictIntPair<'a> {
    groups: ResolvedNumSlice<'a>,
    codes: &'a [u32],
    /// Fingerprints of a dictionary without null entries, cut to its length.
    fps: &'a [[u64; 2]],
    part_id: u32,
    values: &'a [i64],
    /// Canonical null-flags word, absent on proven non-null identity layouts.
    flags_word: Option<usize>,
}

impl<'a> IntDictIntPair<'a> {
    /// Binds the specialized shape from a bound tile's lanes, or returns
    /// `None` for any other group or argument shape, canonical geometry,
    /// nullable lane, or dictionary with null entries.
    fn bind(
        layout: &DistinctEngineLayout,
        groups: &[Option<PairGroupLane<'a>>; SINGLE_ARG_PAIR_MAX_WORDS],
        (arg, arg_validity): (PairArg<'a>, ResolvedValidity<'a>),
    ) -> Option<Self> {
        let distinct = layout.fold.distinct.as_ref()?;
        let flags_word = distinct.flags_word;
        let (
            [
                Some(PairGroupLane::Int {
                    key_word: 0,
                    values: groups,
                    validity: ResolvedValidity::AllValid,
                }),
                Some(PairGroupLane::Dict {
                    key_word: 1,
                    codes,
                    validity: ResolvedValidity::AllValid,
                    lane,
                    part_id,
                    ..
                }),
                rest @ ..,
            ],
            PairArg::Int(ResolvedNumSlice::I64(values)),
            ResolvedValidity::AllValid,
        ) = (groups, arg, arg_validity)
        else {
            return None;
        };
        let canonical = distinct.group_words == 3
            && distinct.argument_words == 1
            && layout.fold.record.key_words == 4 + usize::from(flags_word.is_some())
            && flags_word.is_none_or(|fw| fw == 4);
        let fps = lane.binding().valid_fingerprints()?;
        (canonical && rest.iter().all(Option::is_none)).then_some(Self {
            groups: *groups,
            codes,
            fps,
            part_id: *part_id,
            values,
            flags_word,
        })
    }
}

/// One tile of the single-argument pair shape without ordinary riders whose
/// group keys are any mix of integer lanes and prepared dictionary codes,
/// with every lane and the pair layout bound once. Each pair carries the
/// complete group identity: integer words, dictionary fingerprints (the
/// image generic extraction writes), per-column null flags, and one
/// `CodeRepresentative` per dictionary key (`MINCODE_NONE` and unset
/// validity for a NULL key, so it never equals `''`). A NULL argument is
/// zeroed and flagged.
pub(super) struct TypedPairTile<'a> {
    pair: SingleArgPairLayout,
    groups: [Option<PairGroupLane<'a>>; SINGLE_ARG_PAIR_MAX_WORDS],
    group_words: usize,
    /// Canonical image words leading each pair: group words, argument
    /// words, and null flags, excluding representatives.
    key_words: usize,
    reps: usize,
    arg: PairArg<'a>,
    arg_validity: ResolvedValidity<'a>,
    /// Specialized single-dictionary, integer-argument loop, bound once.
    dict_int: Option<DictIntPair<'a>>,
    /// Specialized integer + dictionary group, integer-argument loop, bound once.
    int_dict_int: Option<IntDictIntPair<'a>>,
    /// Forced routing hash applied exactly as generic `Bytes` group extraction.
    #[cfg(any(test, feature = "test-support"))]
    forced_hash: Option<u64>,
    /// Valid dictionary group rows whose routing hash `forced_hash` overrode.
    #[cfg(any(test, feature = "test-support"))]
    forced_hits: usize,
    /// Pairs pushed.
    #[cfg(any(test, feature = "test-support"))]
    pushes: usize,
    /// Pairs pushed by [`Self::push_dict_int_pairs`].
    #[cfg(any(test, feature = "test-support"))]
    dict_int_pushes: usize,
    /// Pairs pushed by [`Self::push_int_dict_int_pairs`].
    #[cfg(any(test, feature = "test-support"))]
    int_dict_int_pushes: usize,
}

impl<'a> TypedPairTile<'a> {
    /// Binds the tile against `layout`, or returns `None` for ordinary
    /// riders, several distinct arguments, a group column that is neither an
    /// integer lane nor prepared codes with fingerprints, an argument lane
    /// needing generic extraction, or Arrow-backed (ancestor-combined) validity.
    fn bind(
        layout: &DistinctEngineLayout,
        group_cols: impl Iterator<Item = &'a ResolvedTileCol<'a>>,
        arg: &'a ResolvedTileCol<'a>,
    ) -> Option<Self> {
        if !layout.riders.is_empty()
            || layout.spec.distincts.len() != 1
            || layout.group_cols.len() > SINGLE_ARG_PAIR_MAX_WORDS
        {
            return None;
        }
        let mut groups = [None; SINGLE_ARG_PAIR_MAX_WORDS];
        let mut reps = 0;
        for ((slot, &rep), col) in groups.iter_mut().zip(&layout.group_cols).zip(group_cols) {
            *slot = Some(match (rep, col) {
                (
                    GroupColRep::SignedI64 { key_word, .. }
                    | GroupColRep::UnsignedU64 { key_word, .. },
                    &ResolvedTileCol::Numeric { values, validity },
                ) if is_int_num_slice(values, matches!(rep, GroupColRep::SignedI64 { .. }))
                    && !matches!(validity, ResolvedValidity::Arrow { .. }) =>
                {
                    PairGroupLane::Int {
                        key_word,
                        values,
                        validity,
                    }
                }
                (
                    GroupColRep::Bytes {
                        key_word,
                        rep_rider_idx,
                        ..
                    },
                    &ResolvedTileCol::DictCodes {
                        codes,
                        validity,
                        lane,
                        part_id,
                        ..
                    },
                ) if rep_rider_idx == reps && lane.binding().fingerprints_slice().is_some() => {
                    reps += 1;
                    PairGroupLane::Dict {
                        key_word,
                        rep: rep_rider_idx,
                        codes,
                        validity,
                        lane,
                        part_id,
                    }
                }
                _ => return None,
            });
        }
        let (arg, arg_validity) = match (layout.spec.distincts[0].val_kind, arg) {
            (
                kind @ (DistinctValKind::I32 | DistinctValKind::I64 | DistinctValKind::U64),
                &ResolvedTileCol::Numeric { values, validity },
            ) if is_int_num_slice(values, kind != DistinctValKind::U64)
                && !matches!(validity, ResolvedValidity::Arrow { .. }) =>
            {
                (PairArg::Int(values), validity)
            }
            (
                DistinctValKind::Bytes,
                &ResolvedTileCol::DictFingerprints {
                    fingerprints,
                    validity,
                    ..
                },
            ) => (PairArg::Fingerprints(fingerprints), validity),
            _ => return None,
        };
        Some(Self {
            pair: SingleArgPairLayout::bind(&layout.fold)?,
            dict_int: DictIntPair::bind(layout, &groups, arg),
            int_dict_int: IntDictIntPair::bind(layout, &groups, (arg, arg_validity)),
            groups,
            group_words: layout.group_words,
            key_words: layout.fold.record.key_words,
            reps,
            arg,
            arg_validity,
            #[cfg(any(test, feature = "test-support"))]
            forced_hash: None,
            #[cfg(any(test, feature = "test-support"))]
            forced_hits: 0,
            #[cfg(any(test, feature = "test-support"))]
            pushes: 0,
            #[cfg(any(test, feature = "test-support"))]
            dict_int_pushes: 0,
            #[cfg(any(test, feature = "test-support"))]
            int_dict_int_pushes: 0,
        })
    }

    /// Returns the argument words at `row`, `None` for SQL `NULL`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the argument lane.
    #[inline]
    fn arg_at(&self, row: usize) -> Option<[u64; 2]> {
        self.arg_validity.is_valid(row).then(|| match self.arg {
            PairArg::Int(values) => [read_int_slice_word(values, row), 0],
            PairArg::Fingerprints(fps) => fps[row],
        })
    }

    /// Returns `true` when rows `a` and `b` carry equal raw group values and
    /// arguments, a shortcut that implies equal canonical images and equal
    /// representatives; `false` does not imply unequal images.
    ///
    /// # Panics
    ///
    /// Panics if `a` or `b` is out of bounds for any lane.
    #[inline]
    fn same_raw(&self, a: usize, b: usize) -> bool {
        self.arg_at(a) == self.arg_at(b)
            && self.groups.iter().flatten().all(|g| g.raw(a) == g.raw(b))
    }

    /// Writes row `row`'s complete pair into `pair`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code has no bound
    /// fingerprint or a NULL reaches a proven non-null identity layout.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for any lane.
    fn write_row(
        &mut self,
        row: usize,
        pair: &mut [u64; SINGLE_ARG_PAIR_MAX_WORDS],
    ) -> DataFusionResult<()> {
        let mut group = [0_u64; SINGLE_ARG_PAIR_MAX_WORDS];
        let mut reps = [MINCODE_NONE; SINGLE_ARG_PAIR_MAX_WORDS];
        let (mut flags, mut valid) = (0_u64, 0_u64);
        for (g_idx, lane) in self.groups.iter().flatten().enumerate() {
            let Some(raw) = lane.raw(row) else {
                flags |= 1 << g_idx;
                continue;
            };
            match *lane {
                PairGroupLane::Int { key_word, .. } => group[key_word] = raw,
                PairGroupLane::Dict {
                    key_word,
                    rep,
                    codes,
                    lane,
                    part_id,
                    ..
                } => {
                    let code = codes[row];
                    let fp = lane.binding().fingerprint(code).ok_or_else(|| {
                        DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
                    })?;
                    group[key_word..key_word + 2].copy_from_slice(&fp);
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(forced) = self.forced_hash {
                        force_route_collision(&mut group[..self.group_words], key_word, forced);
                        self.forced_hits += 1;
                    }
                    reps[rep] = CodeRepresentative::new(part_id, code).word();
                    valid |= 1 << rep;
                }
            }
        }
        let arg = self.arg_at(row);
        let arg_len = 1 + usize::from(matches!(self.arg, PairArg::Fingerprints(_)));
        let arg_words = arg.as_ref().map(|w| &w[..arg_len]);
        let group = &group[..self.group_words];
        self.pair
            .write(pair, group, flags, arg_words, &reps[..self.reps], valid)
    }

    /// Writes one pair per run of rows of `0..tile_len` with equal canonical
    /// images (group words, argument words, null flags) into `push`. `last`
    /// is the pair pushed last, retained across compatible tiles: a row whose
    /// canonical image equals it extends that run, whether it repeats the
    /// same dictionary code or an equal value under another code or part, and
    /// is not pushed again. A run keeps the representatives of its first
    /// pushed row, which decode to the run's value.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code has no bound
    /// fingerprint or a SQL `NULL` reaches a non-null identity layout, and
    /// propagates errors from `push`.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any lane.
    fn push_pairs(
        &mut self,
        tile_len: usize,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        if let Some(fast) = self.dict_int {
            return self.push_dict_int_pairs(fast, tile_len, last, push);
        }
        match self.int_dict_int.map(|fast| (fast, fast.groups)) {
            Some((fast, ResolvedNumSlice::I16(g))) => {
                let to_g = |v: i16| i64::from(v).cast_unsigned();
                return self.push_int_dict_int_pairs(fast, g, to_g, tile_len, last, push);
            }
            Some((fast, ResolvedNumSlice::I32(g))) => {
                let to_g = |v: i32| i64::from(v).cast_unsigned();
                return self.push_int_dict_int_pairs(fast, g, to_g, tile_len, last, push);
            }
            Some((fast, ResolvedNumSlice::I64(g))) => {
                return self.push_int_dict_int_pairs(
                    fast,
                    g,
                    i64::cast_unsigned,
                    tile_len,
                    last,
                    push,
                );
            }
            _ => {}
        }
        let mut pair = self.pair.template();
        let (words, key) = (self.pair.words(), self.key_words);
        for row in 0..tile_len {
            if row > 0 && self.same_raw(row, row - 1) {
                continue;
            }
            self.write_row(row, &mut pair)?;
            if last.is_some_and(|l| l[..key] == pair[..key]) {
                continue;
            }
            #[cfg(any(test, feature = "test-support"))]
            {
                self.pushes += 1;
            }
            push(&pair[..words])?;
            *last = Some(pair);
        }
        Ok(())
    }

    /// [`Self::push_pairs`] for the [`DictIntPair`] shape. A tile whose codes
    /// and `i64` arguments are all valid over a dictionary without null
    /// entries runs a dense loop over the bare code, fingerprint, and value
    /// slices: the constant flags and validity words are stamped once, and
    /// each new run writes only `[fp lo, fp hi, arg]` and its representative.
    /// Any other tile takes [`Self::push_dict_int_pairs_general`]. Both
    /// collapse runs on the same canonical scalars and retain the last pushed
    /// pair in `last`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code has no bound
    /// fingerprint or a SQL `NULL` reaches a non-null identity layout, and
    /// propagates errors from `push`.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any lane.
    #[inline]
    fn push_dict_int_pairs(
        &mut self,
        fast: DictIntPair<'_>,
        tile_len: usize,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let (
            ResolvedValidity::AllValid,
            ResolvedValidity::AllValid,
            ResolvedNumSlice::I64(vals),
            Some(fps),
        ) = (
            fast.validity,
            self.arg_validity,
            fast.values,
            fast.lane.binding().valid_fingerprints(),
        )
        else {
            return self.push_dict_int_pairs_general(fast, tile_len, last, push);
        };
        let mut pair = self.pair.template();
        self.pair
            .write(&mut pair, &[0, 0], 0, Some(&[0]), &[0], 1)?;
        let (words, rep_at) = (self.pair.words(), self.key_words);
        let mut last_key = last.map(|l| (l[0], l[1], l[2], fast.flags_word.map_or(0, |fw| l[fw])));
        let (mut prev, mut pushed) = (None, false);
        for (&code, &val) in fast.codes[..tile_len].iter().zip(&vals[..tile_len]) {
            if prev == Some((code, val)) {
                continue;
            }
            prev = Some((code, val));
            let fp = *fps.get(code as usize).ok_or_else(|| {
                DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
            })?;
            #[cfg(any(test, feature = "test-support"))]
            let fp = self.force_group(fp, 0);
            let key = (fp[0], fp[1], val.cast_unsigned(), 0);
            if last_key == Some(key) {
                continue;
            }
            (pair[0], pair[1], pair[2]) = (key.0, key.1, key.2);
            pair[rep_at] = CodeRepresentative::new(fast.part_id, code).word();
            self.count_dict_int_push();
            push(&pair[..words])?;
            last_key = Some(key);
            pushed = true;
        }
        if pushed {
            *last = Some(pair);
        }
        Ok(())
    }

    /// [`Self::push_pairs`] for the [`IntDictIntPair`] shape: a dense loop
    /// over the bare group, code, fingerprint, and argument slices with the
    /// constant flags and validity words stamped once. A row whose raw
    /// `(g, code, arg)` repeats the previous row's is skipped; a new row
    /// compares its canonical `(g, fp, arg)` scalars against the last pushed
    /// image (retained in `last` across tiles) and writes only the four image
    /// words and its representative for a new run.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a code has no bound
    /// fingerprint and propagates errors from `push`.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any lane.
    fn push_int_dict_int_pairs<G: Copy>(
        &mut self,
        fast: IntDictIntPair<'_>,
        groups: &[G],
        to_g: impl Fn(G) -> u64,
        tile_len: usize,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut pair = self.pair.template();
        self.pair
            .write(&mut pair, &[0, 0, 0], 0, Some(&[0]), &[0], 1)?;
        let (words, rep_at) = (self.pair.words(), self.key_words);
        let flags_at = |l: &[u64; SINGLE_ARG_PAIR_MAX_WORDS]| fast.flags_word.map_or(0, |fw| l[fw]);
        let mut last_key = last.map(|l| ([l[0], l[1], l[2], l[3]], flags_at(&l)));
        let (mut prev, mut pushed) = (None, false);
        let rows = groups[..tile_len]
            .iter()
            .zip(&fast.codes[..tile_len])
            .zip(&fast.values[..tile_len]);
        for ((&g, &code), &val) in rows {
            let g = to_g(g);
            if prev == Some((g, code, val)) {
                continue;
            }
            prev = Some((g, code, val));
            let fp = *fast.fps.get(code as usize).ok_or_else(|| {
                DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
            })?;
            #[cfg(any(test, feature = "test-support"))]
            let [g, fp0, fp1] = self.force_group([g, fp[0], fp[1]], 1);
            #[cfg(not(any(test, feature = "test-support")))]
            let [fp0, fp1] = fp;
            let key = ([g, fp0, fp1, val.cast_unsigned()], 0);
            if last_key == Some(key) {
                continue;
            }
            pair[..4].copy_from_slice(&key.0);
            pair[rep_at] = CodeRepresentative::new(fast.part_id, code).word();
            self.count_int_dict_int_push();
            push(&pair[..words])?;
            last_key = Some(key);
            pushed = true;
        }
        if pushed {
            *last = Some(pair);
        }
        Ok(())
    }

    /// [`Self::push_dict_int_pairs`] for nullable codes or arguments, a
    /// dictionary with null entries, or a non-`i64` argument: reads the code
    /// and argument once per row, skips a row whose raw `(code, arg)` equals
    /// the previous row's, then compares the canonical `(fp, arg, flags)`
    /// scalars against the last pushed image and builds the pair only for a
    /// new run. The pair buffer always holds the last pushed pair, retained
    /// in `last`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code has no bound
    /// fingerprint or a SQL `NULL` reaches a non-null identity layout, and
    /// propagates errors from `push`.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any lane.
    fn push_dict_int_pairs_general(
        &mut self,
        fast: DictIntPair<'_>,
        tile_len: usize,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut pair = self.pair.template();
        let words = self.pair.words();
        let flags_at = |l: &[u64; SINGLE_ARG_PAIR_MAX_WORDS]| fast.flags_word.map_or(0, |fw| l[fw]);
        let mut last_key = last.map(|l| (l[0], l[1], l[2], flags_at(&l)));
        let mut pushed = false;
        let mut prev = None;
        for row in 0..tile_len {
            let code = fast.validity.is_valid(row).then(|| fast.codes[row]);
            let arg = self
                .arg_validity
                .is_valid(row)
                .then(|| read_int_slice_word(fast.values, row));
            if prev == Some((code, arg)) {
                continue;
            }
            prev = Some((code, arg));
            let (fp, rep) = match code {
                Some(code) => {
                    let fp = fast.lane.binding().fingerprint(code).ok_or_else(|| {
                        DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
                    })?;
                    #[cfg(any(test, feature = "test-support"))]
                    let fp = self.force_group(fp, 0);
                    (fp, CodeRepresentative::new(fast.part_id, code).word())
                }
                None => ([0, 0], MINCODE_NONE),
            };
            let group_null = u64::from(code.is_none());
            let flags = group_null | arg.map_or(fast.null_argument_mask, |_| 0);
            let key = (fp[0], fp[1], arg.unwrap_or(0), flags);
            if last_key == Some(key) {
                continue;
            }
            let arg_words = arg.as_ref().map(std::slice::from_ref);
            self.pair.write(
                &mut pair,
                &fp,
                group_null,
                arg_words,
                &[rep],
                group_null ^ 1,
            )?;
            self.count_dict_int_push();
            push(&pair[..words])?;
            last_key = Some(key);
            pushed = true;
        }
        if pushed {
            *last = Some(pair);
        }
        Ok(())
    }

    /// Applies the forced routing collision to the dictionary fingerprint at
    /// `key_word` of the group image `group` exactly as generic `Bytes` group
    /// extraction does.
    ///
    /// # Panics
    ///
    /// Panics if `key_word + 1` is out of bounds for `group`.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    fn force_group<const N: usize>(&mut self, mut group: [u64; N], key_word: usize) -> [u64; N] {
        if let Some(forced) = self.forced_hash {
            force_route_collision(&mut group, key_word, forced);
            self.forced_hits += 1;
        }
        group
    }

    /// Counts one [`IntDictIntPair`] pair push; compiled out of production.
    #[inline]
    fn count_int_dict_int_push(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.pushes += 1;
            self.int_dict_int_pushes += 1;
        }
    }

    /// Counts one [`DictIntPair`] pair push; compiled out of production.
    #[inline]
    fn count_dict_int_push(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.pushes += 1;
            self.dict_int_pushes += 1;
        }
    }

    /// Pushes this tile's pairs through a tile-local [`T1FixedBatch`]`::<W>`,
    /// validating each record width against `W` and flushing before returning
    /// on success.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when a record's width does not match `W`,
    /// on a missing fingerprint, on a SQL `NULL` reaching a non-null identity
    /// layout, or if `t1` insertion or flush fails.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any bound lane length.
    fn push_batched<const W: usize>(
        &mut self,
        tile_len: usize,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        t1: &mut T1Writer<'_, '_>,
        store: &mut BlockStore,
        #[cfg(test)] counter: &mut usize,
    ) -> DataFusionResult<()> {
        let mut batch = T1FixedBatch::<W>::new();
        self.push_pairs(tile_len, last, |rec| {
            let fixed = <[u64; W]>::try_from(rec).map_err(|_| {
                DataFusionError::Internal(format!(
                    "typed pair record width {} != batch width {W}",
                    rec.len()
                ))
            })?;
            push_batched_rec(
                &mut batch,
                fixed,
                t1,
                store,
                #[cfg(test)]
                counter,
            )
        })?;
        batch.flush(t1, store)
    }
}

/// Pushes a [`TypedPairTile`]-shaped tile's pairs straight into `t1` through
/// [`TypedPairTile::push_batched`] for widths `2..=8`, retaining the last pair
/// across compatible tiles. Returns `false` (nothing ingested, retained run
/// dropped) when the tile does not bind. Test builds credit the pushes of both
/// specialized loops, [`DictIntPair`] and [`IntDictIntPair`], to the sink's
/// dictionary integer-argument tally.
///
/// # Errors
///
/// Returns [`DataFusionError`] on a missing fingerprint, a SQL `NULL`
/// reaching a non-null identity layout, or `T1` insertion or flush failure.
///
/// # Panics
///
/// Panics if any `group_v_pos` or `distinct_v_pos` index is out of bounds for
/// `resolved`, or if `tile_len` exceeds any bound lane length.
pub(super) fn try_ingest_dict_group_pairs(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    need_partial_rep: bool,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<bool> {
    let tile = sink.distinct_v_pos.first().and_then(|&d| {
        let groups = sink.group_v_pos.iter().map(|&g| resolved.get(g));
        TypedPairTile::bind(sink.layout, groups, resolved.get(d))
    });
    let Some(mut tile) = tile.filter(|_| !need_partial_rep) else {
        *sink.typed_pair_run = None;
        return Ok(false);
    };
    #[cfg(any(test, feature = "test-support"))]
    {
        tile.forced_hash = sink.forced_composite_hash;
    }
    let (bs, last) = (&mut *sink.block_store, &mut *sink.typed_pair_run);
    #[cfg(test)]
    let cnt = &mut sink.fixed_batch_pushes[2];
    match sink.layout.fold.record.words() {
        2 => tile.push_batched::<2>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        3 => tile.push_batched::<3>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        4 => tile.push_batched::<4>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        5 => tile.push_batched::<5>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        6 => tile.push_batched::<6>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        7 => tile.push_batched::<7>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        8 => tile.push_batched::<8>(
            tile_len,
            last,
            t1,
            bs,
            #[cfg(test)]
            cnt,
        ),
        _ => tile.push_pairs(tile_len, last, |rec| t1.push(rec, bs)),
    }?;
    #[cfg(any(test, feature = "test-support"))]
    {
        *sink.dict_pair_rows += tile_len;
        *sink.forced_composite_hash_hits += tile.forced_hits;
        *sink.typed_pair_pushes += tile.pushes;
        *sink.dict_int_pushes += tile.dict_int_pushes + tile.int_dict_int_pushes;
    }
    *sink.input_rows += tile_len;
    *sink.qualifying_rows += tile_len;
    *sink.emitted_pairs += tile_len;
    Ok(true)
}
