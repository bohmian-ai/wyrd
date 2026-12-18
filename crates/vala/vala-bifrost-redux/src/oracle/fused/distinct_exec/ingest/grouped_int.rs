//! Direct fixed-width tile loops for one integer group and one integer
//! `COUNT(DISTINCT)` argument, emitting flagged `[g, d, flags, ..]` or
//! proven non-null identity `[g, d, ..]` pair records.

use datafusion::error::Result as DataFusionResult;

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::t1::T1Writer;

use super::super::extract::{
    ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols, ResolvedValidity, RunRiders,
    extract_resolved_rider_value, is_int_num_slice, read_int_slice_word,
};
use super::super::plan::GroupColRep;
use super::super::spec::DistinctValKind;
use super::{TileIngestSink, flush_carried_pair, fold_adjacent_riders_into_carried};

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

/// Pushes an all-valid `(group, distinct)` typed slice pair into `t1` with
/// adjacent duplicate collapse and zero per-row slice enum dispatch, emitting
/// `[g, d, 0, 1]` for flagged pairs (`pair_rw == 4`) or identity `[g, d, 1]`
/// pairs (`pair_rw == 3`).
///
/// `tile_len` rows are read from each slice, and `pair_rw` is the pair
/// record width the writer's descriptor declares.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion fails.
///
/// # Panics
///
/// Panics if `tile_len` exceeds either slice or `pair_rw` exceeds `4`.
fn push_grouped_int_all_valid_slices<G: Copy, D: Copy>(
    (g_slice, d_slice, tile_len): (&[G], &[D], usize),
    to_g: impl Fn(G) -> u64,
    to_d: impl Fn(D) -> u64,
    pair_rw: usize,
    t1: &mut T1Writer<'_, '_>,
    block_store: &mut BlockStore,
) -> DataFusionResult<()> {
    let third = u64::from(pair_rw == 3);
    let mut prev: Option<(u64, u64)> = None;
    for (&gr, &dr) in g_slice[..tile_len].iter().zip(&d_slice[..tile_len]) {
        let g = to_g(gr);
        let d = to_d(dr);
        if prev == Some((g, d)) {
            continue;
        }
        prev = Some((g, d));
        t1.push(&[g, d, third, 1][..pair_rw], block_store)?;
    }
    Ok(())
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
    let (g_vals, g_val) = group_lane;
    let (d_vals, d_val) = distinct_lane;
    let pair_desc = &sink.layout.fold.record;
    let pair_rw = pair_desc.words();
    let num_riders = sink.layout.carried_riders().len();
    let key_words = pair_desc.key_words;
    if num_riders == 0 && pair_rw == key_words + 1 && pair_desc.sentinel() == key_words {
        flush_carried_pair(sink, t1)?;
        let all_valid = matches!(g_val, ResolvedValidity::AllValid)
            && matches!(d_val, ResolvedValidity::AllValid);
        let s32 = |v: i32| i64::from(v).cast_unsigned();
        let s64 = i64::cast_unsigned;
        let bs = &mut *sink.block_store;
        match (g_vals, d_vals) {
            (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
                push_grouped_int_all_valid_slices((g, d, tile_len), s32, s64, pair_rw, t1, bs)?;
            }
            (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
                push_grouped_int_all_valid_slices((g, d, tile_len), s64, s64, pair_rw, t1, bs)?;
            }
            _ => {
                let mut prev: Option<(u64, u64, u64)> = None;
                for row in 0..tile_len {
                    let k = read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
                    if prev != Some(k) {
                        prev = Some(k);
                        let third = if pair_rw == 3 { 1 } else { k.2 };
                        t1.push(&[k.0, k.1, third, 1][..pair_rw], bs)?;
                    }
                }
            }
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
/// `tile_len` rows are read from both lanes and `riders`, and
/// `sink.carried_pair` holds at least one pair record of the layout's width.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold failure or `T1` insertion failure.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `sink.carried_pair` is shorter
/// than the pair record.
fn ingest_grouped_int_runs(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    group_lane: GroupedIntLane<'_>,
    distinct_lane: GroupedIntLane<'_>,
    tile_len: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let (pair_rw, sentinel) = (pair_desc.words(), pair_desc.sentinel());
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let key_at = |row| read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
    let mut row = 0;
    while row < tile_len {
        let key = key_at(row);
        let mut end = row + 1;
        while end < tile_len && key_at(end) == key {
            end += 1;
        }
        if *sink.carried_key != Some(key) {
            flush_carried_pair(sink, t1)?;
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
        ingest_grouped_int_runs(sink, &runs, group_lane, distinct_lane, tile_len, t1)?;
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
