//! Direct fixed-width tile loops for one integer group and one integer
//! `COUNT(DISTINCT)` argument, emitting flagged `[g, d, flags, ..]` or
//! proven non-null identity `[g, d, ..]` pair records.

use datafusion::error::Result as DataFusionResult;

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::t1::T1Writer;
use crate::oracle::engine::t1_batch::UNLIFTED;

use super::super::extract::{
    ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols, ResolvedValidity, RunRiders,
    extract_resolved_rider_value, is_int_num_slice, read_int_slice_word,
};
use super::super::plan::GroupColRep;
use super::super::spec::DistinctValKind;
use super::{
    TileIngestSink, flush_carried_pair, flush_carried_pair_as, fold_adjacent_riders_into_carried,
};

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

/// Pushes an all-valid `(group, distinct)` typed slice pair into `t1` as
/// [`grouped_pair`]`::<W>` records with adjacent duplicate collapse and zero
/// per-row slice enum dispatch.
///
/// `tile_len` rows are read from each slice, and `W` is the pair record
/// width the writer's descriptor declares.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion fails.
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
) -> DataFusionResult<()> {
    let mut prev: Option<(u64, u64)> = None;
    for (&gr, &dr) in g_slice[..tile_len].iter().zip(&d_slice[..tile_len]) {
        let g = to_g(gr);
        let d = to_d(dr);
        if prev == Some((g, d)) {
            continue;
        }
        prev = Some((g, d));
        t1.push_fixed(grouped_pair::<W>(g, d, 0), block_store)?;
    }
    Ok(())
}

/// Pushes one no-rider grouped integer tile into `t1` as
/// [`grouped_pair`]`::<W>` records with adjacent duplicate collapse: typed
/// slice loops for all-valid `I32`/`I64` groups over `I64` arguments,
/// otherwise per-row lane reads with null flags.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion fails.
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
) -> DataFusionResult<()> {
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let s32 = |v: i32| i64::from(v).cast_unsigned();
    let s64 = i64::cast_unsigned;
    match (group_lane.0, distinct_lane.0) {
        (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
            push_grouped_int_all_valid_slices::<W, _, _>((g, d, tile_len), s32, s64, t1, bs)
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            push_grouped_int_all_valid_slices::<W, _, _>((g, d, tile_len), s64, s64, t1, bs)
        }
        _ => {
            let mut prev: Option<(u64, u64, u64)> = None;
            for row in 0..tile_len {
                let k = read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
                if prev != Some(k) {
                    prev = Some(k);
                    t1.push_fixed(grouped_pair::<W>(k.0, k.1, k.2), bs)?;
                }
            }
            Ok(())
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
            push_grouped_int_pairs::<3>(group_lane, distinct_lane, tile_len, t1, bs)?;
        } else {
            push_grouped_int_pairs::<4>(group_lane, distinct_lane, tile_len, t1, bs)?;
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

/// Folds grouped integer distinct tiles one run of identical
/// `(group, distinct, flags)` keys at a time through tile-bound `riders`,
/// carrying the open pair across tile boundaries.
///
/// Lane width and validity are resolved once per tile: all-valid `I32`/`I64`
/// groups over `I64` arguments read typed slices with zero flags, and any
/// other lane pair reads per row through [`read_grouped_int_keys`].
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold failure or `T1` insertion failure.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `sink.carried_pair` is shorter
/// than the pair record.
fn ingest_grouped_int_runs<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let s64 = i64::cast_unsigned;
    match (group_lane.0, distinct_lane.0) {
        (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            let key_at = |row: usize| (s64(i64::from(g[row])), s64(d[row]), 0);
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, t1)
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            let key_at = |row: usize| (s64(g[row]), s64(d[row]), 0);
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, t1)
        }
        _ => {
            let key_at = |row| read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, t1)
        }
    }
}

/// Run loop of [`ingest_grouped_int_runs`] over one tile whose canonical
/// `(group, distinct, flags)` row keys come from the lane-specialized
/// `key_at`: each maximal run of equal keys opens (or extends) the carried
/// pair and folds every run row into its riders, so repeated pairs keep each
/// row's rider contribution. Each closed run's pair goes through
/// [`T1Writer::push_lifted`]`::<W>`.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold failure or `T1` insertion failure.
///
/// # Panics
///
/// Panics if `key_at` panics for a row below `tile_len` or
/// `sink.carried_pair` is shorter than the pair record.
fn fold_grouped_int_runs<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    key_at: impl Fn(usize) -> (u64, u64, u64),
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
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
            flush_carried_pair_as::<W>(sink, t1)?;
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
            _ => ingest_grouped_int_runs::<UNLIFTED>(sink, &runs, lanes.0, lanes.1, tile_len, t1)?,
        }
    } else {
        let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
            && matches!(distinct_lane.1, ResolvedValidity::AllValid);
        let sentinel = pair_desc.sentinel();
        let all_count_star = carried_riders
            .iter()
            .all(|r| matches!(r.kind, crate::oracle::fused::merge::RiderKind::CountStar));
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
                crate::oracle::engine::set_record_null_seen(pair_desc, &mut carried[..pair_rw]);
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
