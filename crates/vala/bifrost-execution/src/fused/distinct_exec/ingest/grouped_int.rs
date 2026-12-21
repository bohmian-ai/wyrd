//! Direct typed tile loops for single-argument `COUNT(DISTINCT)` pairs: one
//! integer group over an integer argument, emitting flagged `[g, d, flags, ..]`
//! or proven non-null identity `[g, d, ..]` records, and [`TypedPairTile`]
//! for any mix of integer and dictionary group keys without riders.

use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::ArrayRef as VortexArrayRef;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Constant, Dict};
use vortex::array::validity::Validity;

use crate::engine::MINCODE_NONE;
use crate::engine::block_store::BlockStore;
use crate::engine::distinct::{SINGLE_ARG_PAIR_MAX_WORDS, SingleArgPairLayout};
use crate::engine::key::CodeRepresentative;
use crate::engine::t1::T1Writer;
use crate::engine::t1_batch::UNLIFTED;
use crate::vortex_engine::vector::peel_chunked_and_slice;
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

/// State of the carried grouped-`DISTINCT` run inside [`TileIngestSink`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RunState {
    /// No run is currently open.
    #[default]
    Closed,
    /// An open run resides in `carried_pair` and steps matching rows.
    Open,
}

/// Real per-window run-carry admission decision evaluated once before entering
/// the source window's row loop from execution capabilities.
///
/// Source-only loops qualify unconditionally for end rate (`END_RATE_NONE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CarryAdmission {
    /// Strategy, record layout, and frame permit carried run collapse.
    Admitted,
    /// Strategy forbids run carry (identity domain, partial bytes, or multi-distinct).
    StrategyIneligible,
    /// Record or rider layout exceeds carried storage or single-validity-word limits.
    CarryIneligible,
    /// Not yet evaluated for a window.
    #[default]
    Pending,
}

impl CarryAdmission {
    /// Evaluates run-carry admission once per source window from real layout
    /// and worker execution capabilities (zero cardinality or length proxies).
    pub(super) fn evaluate(
        layout: &DistinctEngineLayout,
        identity_domains: bool,
        need_partial_rep: bool,
    ) -> Self {
        if identity_domains || need_partial_rep || layout.spec.distincts.len() != 1 {
            return Self::StrategyIneligible;
        }
        let record = &layout.fold.record;
        let riders = layout.carried_riders();
        let carry_ok = record.words() <= 16
            && (riders.is_empty()
                || (riders.len() <= 8
                    && record
                        .validity
                        .is_some_and(|v_off| record.words() == v_off + 1)));
        if !carry_ok {
            return Self::CarryIneligible;
        }
        Self::Admitted
    }

    /// Returns `true` when execution capabilities permit carried execution.
    #[inline]
    pub(super) const fn admits_carry(self) -> bool {
        matches!(self, Self::Admitted)
    }
}

/// Pre-loop route decision for one window of grouped-`DISTINCT` rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowRunRoute {
    /// Emit every row straight into [`T1Writer::push_fixed`] without
    /// run-carry comparison.
    Direct,
    /// Carry the open run in [`TileIngestSink`]'s carried-pair storage and
    /// close on key change and at window end.
    Carried {
        /// Proven by exact window metadata to hold one canonical key image
        /// across every row of the window.
        const_key: bool,
    },
}

/// Observed grouped-pair emission counters for one worker (test builds only).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PairEmitCounters {
    /// Direct `T1Writer::push_fixed` calls: `[grouped_int, rider_closed_runs, dict_group_pairs]`.
    pub(crate) direct_pair_pushes: [usize; 3],
    /// Total successful physical `T1` push calls (fixed pushes observed via
    /// `T1::fixed_push_calls()`, plus runtime-width pushes).
    pub(crate) physical_t1_pushes: usize,
    /// Total `T1::appender` openings observed across worker spans.
    pub(crate) appender_opens: usize,
    /// Total records settled through [`T1Appender`] across worker spans.
    pub(crate) appender_records: u64,
}

/// Records one successful direct fixed-width push in test builds.
#[inline]
const fn count_direct_push(#[cfg(test)] counter: &mut PairEmitCounters, #[cfg(test)] slot: usize) {
    #[cfg(test)]
    {
        counter.direct_pair_pushes[slot] += 1;
    }
}

/// Records one successful runtime-width physical push in test builds.
#[inline]
const fn count_physical_push(#[cfg(test)] counter: &mut PairEmitCounters) {
    #[cfg(test)]
    {
        counter.physical_t1_pushes += 1;
    }
}

/// Pushes one lifted carried-run record of width `W` (or runtime width for
/// [`UNLIFTED`]) into `t1` and records the matching test counter.
///
/// # Errors
///
/// Propagates errors from [`T1Writer::push_lifted`].
#[inline]
fn emit_lifted_carried_pair<const W: usize>(
    t1: &mut T1Writer<'_, '_>,
    rec: &[u64],
    bs: &mut BlockStore,
    #[cfg(test)] emit_counters: &mut PairEmitCounters,
) -> DataFusionResult<()> {
    t1.push_lifted::<W>(rec, bs)?;
    if W == UNLIFTED {
        count_physical_push(
            #[cfg(test)]
            emit_counters,
        );
    } else {
        count_direct_push(
            #[cfg(test)]
            emit_counters,
            #[cfg(test)]
            1,
        );
    }
    Ok(())
}

/// Returns whether column position `pos` is set in `const_col_mask`.
#[inline]
const fn is_const_col(const_col_mask: u64, pos: usize) -> bool {
    pos < 64 && (const_col_mask & (1_u64 << pos)) != 0
}

/// Returns `true` when O(1) Vortex metadata proves `field_arr` holds one
/// canonical value (or all SQL `NULL`s) across all rows with no partial
/// ancestor nulls.
pub(super) fn span_col_is_constant(field_arr: &VortexArrayRef, ancestors: &[Validity]) -> bool {
    if field_arr.len() <= 1 || ancestors.iter().any(|v| matches!(v, Validity::AllInvalid)) {
        return true;
    }
    if !ancestors
        .iter()
        .all(|v| matches!(v, Validity::NonNullable | Validity::AllValid))
    {
        return false;
    }
    if field_arr.as_opt::<Constant>().is_some() {
        return true;
    }
    let unwrapped = crate::vortex_engine::vector::unwrap_prim_extension(
        crate::vortex_engine::vector::unwrap_shared(field_arr.clone()),
    );
    if unwrapped.as_opt::<Constant>().is_some() {
        return true;
    }
    unwrapped
        .as_opt::<Dict>()
        .is_some_and(|dict| dict.codes().as_opt::<Constant>().is_some())
}

/// Computes the O(1) constant-column bitmask for an Arrow `batch` over
/// `needed_cols` (only rows `<= 1` or cached all-null columns).
pub(super) fn arrow_const_col_mask(batch: &RecordBatch, needed_cols: &[usize]) -> u64 {
    let n = batch.num_rows();
    let mut mask = 0_u64;
    for (pos, &col_idx) in needed_cols.iter().enumerate().take(64) {
        if n <= 1 || batch.column(col_idx).null_count() == n {
            mask |= 1_u64 << pos;
        }
    }
    mask
}

/// Selects [`WindowRunRoute`] once before entering a window's row loop from
/// the real per-window [`CarryAdmission`] decision and tile `const_key` proof.
#[inline]
const fn select_window_route(admission: CarryAdmission, const_key: bool) -> WindowRunRoute {
    if !admission.admits_carry() {
        return WindowRunRoute::Direct;
    }
    WindowRunRoute::Carried { const_key }
}

/// Single shared owner for closing an open carried record: slices
/// `carried[..pair_rw]` only inside the `Open && key.is_some()` guard (so
/// valid `> 16`-word layouts never panic when closed or empty), and clears
/// `(key, state)` only after `emit` succeeds so a refused push retries cleanly.
///
/// # Errors
///
/// Propagates errors returned by `emit`, or [`DataFusionError::Internal`] if
/// an open carry's `pair_rw` exceeds `carried.len()`.
pub(super) fn close_carry_record(
    carried: &[u64; 16],
    pair_rw: usize,
    key: &mut Option<(u64, u64, u64)>,
    state: &mut RunState,
    mut emit: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    if *state == RunState::Open && key.is_some() {
        let rec = carried.get(..pair_rw).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "open carried pair width {pair_rw} exceeds {} words",
                carried.len()
            ))
        })?;
        emit(rec)?;
    }
    (*key, *state) = (None, RunState::Closed);
    Ok(())
}

/// Flushes any open carried run in `sink` at fixed width `W` (or runtime
/// width for [`UNLIFTED`]), clearing carry state only after acceptance.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails or an open carry
/// exceeds the fixed carry buffer.
pub(super) fn flush_carried_pair_w<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let pair_rw = sink.layout.fold.record.words();
    let bs = &mut *sink.block_store;
    #[cfg(test)]
    let emit_counters = &mut *sink.pair_emit;
    close_carry_record(
        sink.carried_pair,
        pair_rw,
        sink.carried_key,
        sink.carried_state,
        |rec| {
            emit_lifted_carried_pair::<W>(
                t1,
                rec,
                bs,
                #[cfg(test)]
                emit_counters,
            )
        },
    )
}

/// Dispatches [`flush_carried_pair_w`] at the layout's fixed width for
/// `3..=8`, or [`UNLIFTED`] for wider records.
///
/// # Errors
///
/// Returns [`DataFusionError`] if `t1` insertion fails.
pub(super) fn flush_carried_pair_dispatch(
    sink: &mut TileIngestSink<'_>,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    match sink.layout.fold.record.words() {
        3 => flush_carried_pair_w::<3>(sink, t1),
        4 => flush_carried_pair_w::<4>(sink, t1),
        5 => flush_carried_pair_w::<5>(sink, t1),
        6 => flush_carried_pair_w::<6>(sink, t1),
        7 => flush_carried_pair_w::<7>(sink, t1),
        8 => flush_carried_pair_w::<8>(sink, t1),
        _ => flush_carried_pair_w::<UNLIFTED>(sink, t1),
    }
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

/// Emits no-rider grouped integer pairs straight into `t1` via
/// [`T1Writer::push_fixed`] with cross-tile run identity retained in `last`
/// and updated only after `push_fixed` succeeds.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion fails.
///
/// # Panics
///
/// Panics if `W < 3`.
fn emit_no_rider_int_pairs<const W: usize>(
    tile_len: usize,
    route: WindowRunRoute,
    key_at: impl Fn(usize) -> (u64, u64, u64),
    last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
    #[cfg(test)] emit_counters: &mut PairEmitCounters,
) -> DataFusionResult<()> {
    let mut prev = last.map(|r| (r[0], r[1], if W == 4 { r[2] } else { 0 }));
    let (direct, const_key) = match route {
        WindowRunRoute::Direct => (true, false),
        WindowRunRoute::Carried { const_key } => (false, const_key),
    };
    let len = if const_key { tile_len.min(1) } else { tile_len };
    let mut pushed = false;
    let mut last_rec = [0_u64; SINGLE_ARG_PAIR_MAX_WORDS];
    for row in 0..len {
        let k = key_at(row);
        if !direct && prev == Some(k) {
            continue;
        }
        let rec = grouped_pair::<W>(k.0, k.1, k.2);
        t1.push_fixed(rec, bs)?;
        prev = Some(k);
        last_rec[..W].copy_from_slice(&rec);
        pushed = true;
        count_direct_push(
            #[cfg(test)]
            emit_counters,
            #[cfg(test)]
            0,
        );
    }
    if pushed {
        *last = Some(last_rec);
    }
    Ok(())
}

/// Pushes one no-rider grouped integer tile straight into `t1` via
/// [`emit_no_rider_int_pairs`]: typed slice loops for all-valid `I32`/`I64`
/// groups over `I64` arguments, otherwise per-row lane reads with null flags.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) if `t1` insertion fails.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `W < 3`.
fn push_grouped_int_pairs<const W: usize>(
    (group_lane, distinct_lane): (GroupedIntLane<'_>, GroupedIntLane<'_>),
    tile_len: usize,
    route: WindowRunRoute,
    last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
    t1: &mut T1Writer<'_, '_>,
    bs: &mut BlockStore,
    #[cfg(test)] emit_counters: &mut PairEmitCounters,
) -> DataFusionResult<()> {
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let s64 = i64::cast_unsigned;
    match (group_lane.0, distinct_lane.0) {
        (ResolvedNumSlice::I32(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            emit_no_rider_int_pairs::<W>(
                tile_len,
                route,
                |r| (s64(i64::from(g[r])), s64(d[r]), 0),
                last,
                t1,
                bs,
                #[cfg(test)]
                emit_counters,
            )
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            emit_no_rider_int_pairs::<W>(
                tile_len,
                route,
                |r| (s64(g[r]), s64(d[r]), 0),
                last,
                t1,
                bs,
                #[cfg(test)]
                emit_counters,
            )
        }
        _ => emit_no_rider_int_pairs::<W>(
            tile_len,
            route,
            |r| read_grouped_int_keys(group_lane, distinct_lane, r, all_valid),
            last,
            t1,
            bs,
            #[cfg(test)]
            emit_counters,
        ),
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
    let g_const = is_const_col(sink.const_col_mask, sink.group_v_pos[0])
        || matches!(group_lane.1, ResolvedValidity::AllNull);
    let d_const = is_const_col(sink.const_col_mask, sink.distinct_v_pos[0])
        || matches!(distinct_lane.1, ResolvedValidity::AllNull);
    let route = select_window_route(sink.carry_admission, tile_len <= 1 || (g_const && d_const));
    if num_riders == 0 && pair_rw == key_words + 1 && pair_desc.sentinel() == key_words {
        flush_carried_pair(sink, t1)?;
        // `resolve_grouped_int_lanes` admits only 2- or 3-word keys here.
        let (bs, last) = (&mut *sink.block_store, &mut *sink.typed_pair_run);
        #[cfg(test)]
        let cnt = &mut *sink.pair_emit;
        if pair_rw == 3 {
            push_grouped_int_pairs::<3>(
                (group_lane, distinct_lane),
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            )?;
        } else {
            push_grouped_int_pairs::<4>(
                (group_lane, distinct_lane),
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            )?;
        }
        *sink.input_rows += tile_len;
        *sink.qualifying_rows += tile_len;
        *sink.emitted_pairs += tile_len;
        return Ok(true);
    }

    *sink.typed_pair_run = None;
    if num_riders == 0 {
        flush_carried_pair(sink, t1)?;
        return Ok(false);
    }
    ingest_grouped_int_with_riders(
        sink,
        resolved,
        group_lane,
        distinct_lane,
        tile_len,
        route,
        t1,
    )?;
    Ok(true)
}

/// Selects the lane-specialized key reader for one tile and drives the
/// single-pass [`fold_grouped_int_runs`] state machine with fixed width `W`
/// (or [`UNLIFTED`] for wider records), closing accepted carries via
/// `close_pair`.
///
/// # Errors
///
/// Returns [`DataFusionError`](datafusion::error::DataFusionError) on rider fold or `close_pair` failure.
///
/// # Panics
///
/// Panics if `tile_len` exceeds a lane or `sink.carried_pair` is shorter
/// than the pair record.
fn dispatch_grouped_int_runs<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    (group_lane, distinct_lane): (GroupedIntLane<'_>, GroupedIntLane<'_>),
    tile_len: usize,
    route: WindowRunRoute,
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
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, route, t1, close_pair)
        }
        (ResolvedNumSlice::I64(g), ResolvedNumSlice::I64(d)) if all_valid => {
            let (g, d) = (&g[..tile_len], &d[..tile_len]);
            let key_at = |row: usize| (s64(g[row]), s64(d[row]), 0);
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, route, t1, close_pair)
        }
        _ => {
            let key_at = |row| read_grouped_int_keys(group_lane, distinct_lane, row, all_valid);
            fold_grouped_int_runs::<W>(sink, riders, key_at, tile_len, route, t1, close_pair)
        }
    }
}

/// Initializes `carried[..pair_rw]` for canonical `key`.
#[inline]
fn init_carried_pair(carried: &mut [u64], key: (u64, u64, u64), key_words: usize, sentinel: usize) {
    carried.fill(0);
    (carried[0], carried[1]) = (key.0, key.1);
    if key_words == 3 {
        carried[2] = key.2;
    }
    carried[sentinel] = 1;
}

/// Single shared carry-transition owner for both typed [`RunRiders`] and
/// fallback riders: selects [`WindowRunRoute::Direct`] vs
/// [`WindowRunRoute::Carried`], closes open carries on key change via
/// `close_pair`, skips key reads/compares on rows `1..tile_len` when
/// `const_key` is true, and folds every row exactly once.
///
/// # Errors
///
/// Propagates errors from `open_row`, `step_row`, `close_pair`, or `emit_row`.
fn run_carry_loop(
    sink: &mut TileIngestSink<'_>,
    (tile_len, route): (usize, WindowRunRoute),
    t1: &mut T1Writer<'_, '_>,
    key_at: impl Fn(usize) -> (u64, u64, u64),
    (mut open_row, mut step_row): (
        impl FnMut(&mut TileIngestSink<'_>, usize, (u64, u64, u64)) -> DataFusionResult<()>,
        impl FnMut(&mut TileIngestSink<'_>, usize) -> DataFusionResult<()>,
    ),
    (mut close_pair, mut emit_row): (
        impl FnMut(&mut TileIngestSink<'_>, &mut T1Writer<'_, '_>) -> DataFusionResult<()>,
        impl FnMut(&mut TileIngestSink<'_>, &mut T1Writer<'_, '_>) -> DataFusionResult<()>,
    ),
) -> DataFusionResult<()> {
    if matches!(route, WindowRunRoute::Direct) {
        close_pair(sink, t1)?;
        for row in 0..tile_len {
            let key = key_at(row);
            open_row(sink, row, key)?;
            emit_row(sink, t1)?;
        }
        return Ok(());
    }
    let const_key = matches!(route, WindowRunRoute::Carried { const_key: true });
    for row in 0..tile_len {
        if const_key && row > 0 && *sink.carried_state == RunState::Open {
            step_row(sink, row)?;
            continue;
        }
        let key = key_at(row);
        if *sink.carried_key == Some(key) && *sink.carried_state == RunState::Open {
            step_row(sink, row)?;
            continue;
        }
        close_pair(sink, t1)?;
        open_row(sink, row, key)?;
        *sink.carried_key = Some(key);
        *sink.carried_state = RunState::Open;
    }
    Ok(())
}

/// Drives [`run_carry_loop`] over typed [`RunRiders`] at fixed width `W` (or
/// [`UNLIFTED`] for wider records).
///
/// # Errors
///
/// Propagates rider fold, `close_pair`, or `t1` push errors.
fn fold_grouped_int_runs<const W: usize>(
    sink: &mut TileIngestSink<'_>,
    riders: &RunRiders<'_>,
    key_at: impl Fn(usize) -> (u64, u64, u64),
    tile_len: usize,
    route: WindowRunRoute,
    t1: &mut T1Writer<'_, '_>,
    close_pair: impl FnMut(&mut TileIngestSink<'_>, &mut T1Writer<'_, '_>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let (pair_rw, key_words, sentinel) =
        (pair_desc.words(), pair_desc.key_words, pair_desc.sentinel());
    run_carry_loop(
        sink,
        (tile_len, route),
        t1,
        key_at,
        (
            |s, row, key| {
                init_carried_pair(&mut s.carried_pair[..pair_rw], key, key_words, sentinel);
                riders.fold_row(row, &mut s.carried_pair[..pair_rw])
            },
            |s, row| riders.fold_row(row, &mut s.carried_pair[..pair_rw]),
        ),
        (close_pair, |s, w| {
            emit_lifted_carried_pair::<W>(
                w,
                &s.carried_pair[..pair_rw],
                s.block_store,
                #[cfg(test)]
                s.pair_emit,
            )
        }),
    )
}

/// Initializes `carried[..pair_rw]` and folds `row`'s riders for the
/// non-[`RunRiders`] fallback path of [`ingest_grouped_int_with_riders`].
///
/// # Errors
///
/// Propagates rider extraction errors.
fn init_and_fold_fallback_row(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    row: usize,
    key: (u64, u64, u64),
    v_off: usize,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let (pair_rw, key_words, sentinel) =
        (pair_desc.words(), pair_desc.key_words, pair_desc.sentinel());
    let carried_riders = sink.layout.carried_riders();
    let carried = &mut sink.carried_pair[..pair_rw];
    init_carried_pair(carried, key, key_words, sentinel);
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
        crate::engine::set_record_null_seen(pair_desc, carried);
    }
    Ok(())
}

/// Fallback single-pass run-carry loop for riders that [`RunRiders::bind`]
/// does not lift into typed lanes.
///
/// # Errors
///
/// Propagates rider extraction, fold, or carried-pair flush errors.
fn ingest_grouped_int_fallback_riders(
    sink: &mut TileIngestSink<'_>,
    resolved: &ResolvedTileCols<'_>,
    (group_lane, distinct_lane): (GroupedIntLane<'_>, GroupedIntLane<'_>),
    tile_len: usize,
    route: WindowRunRoute,
    v_off: usize,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let pair_rw = sink.layout.fold.record.words();
    let all_valid = matches!(group_lane.1, ResolvedValidity::AllValid)
        && matches!(distinct_lane.1, ResolvedValidity::AllValid);
    let all_count_star = sink
        .layout
        .carried_riders()
        .iter()
        .all(|r| matches!(r.kind, crate::fused::merge::RiderKind::CountStar));
    run_carry_loop(
        sink,
        (tile_len, route),
        t1,
        |row| read_grouped_int_keys(group_lane, distinct_lane, row, all_valid),
        (
            |s, row, key| init_and_fold_fallback_row(s, resolved, row, key, v_off),
            |s, row| {
                fold_adjacent_riders_into_carried(
                    s.layout,
                    s.rider_v_pos,
                    resolved,
                    row,
                    all_count_star,
                    &mut s.carried_pair[..pair_rw],
                )
            },
        ),
        (flush_carried_pair, |s, w| {
            w.push(&s.carried_pair[..pair_rw], s.block_store)?;
            count_physical_push(
                #[cfg(test)]
                s.pair_emit,
            );
            Ok(())
        }),
    )
}

/// Ingests a single-int group + single-int distinct tile with riders directly
/// into `t1`, reusing `sink.carried_pair` under [`RunState`] and folding
/// adjacent `(group, distinct, flags)` pairs in one pass.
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
    route: WindowRunRoute,
    t1: &mut T1Writer<'_, '_>,
) -> DataFusionResult<()> {
    let pair_desc = &sink.layout.fold.record;
    let pair_rw = pair_desc.words();
    let carried_riders = sink.layout.carried_riders();
    let num_riders = carried_riders.len();
    let v_off = pair_desc.validity.expect("validity when riders > 0");
    let lanes = (group_lane, distinct_lane);
    if let Some(runs) = RunRiders::bind(
        carried_riders,
        sink.rider_v_pos,
        |pos| resolved.get(pos),
        pair_desc,
    ) {
        match pair_rw {
            5 => dispatch_grouped_int_runs::<5>(
                sink,
                &runs,
                lanes,
                tile_len,
                route,
                t1,
                flush_carried_pair_w::<5>,
            )?,
            6 => dispatch_grouped_int_runs::<6>(
                sink,
                &runs,
                lanes,
                tile_len,
                route,
                t1,
                flush_carried_pair_w::<6>,
            )?,
            7 => dispatch_grouped_int_runs::<7>(
                sink,
                &runs,
                lanes,
                tile_len,
                route,
                t1,
                flush_carried_pair_w::<7>,
            )?,
            8 => dispatch_grouped_int_runs::<8>(
                sink,
                &runs,
                lanes,
                tile_len,
                route,
                t1,
                flush_carried_pair_w::<8>,
            )?,
            _ => dispatch_grouped_int_runs::<UNLIFTED>(
                sink,
                &runs,
                lanes,
                tile_len,
                route,
                t1,
                flush_carried_pair_w::<UNLIFTED>,
            )?,
        }
    } else {
        ingest_grouped_int_fallback_riders(sink, resolved, lanes, tile_len, route, v_off, t1)?;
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
        route: WindowRunRoute,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let len = if matches!(route, WindowRunRoute::Carried { const_key: true }) {
            tile_len.min(1)
        } else {
            tile_len
        };
        let direct = matches!(route, WindowRunRoute::Direct);
        if let Some(fast) = self.dict_int {
            return self.push_dict_int_pairs(fast, len, direct, last, push);
        }
        match self.int_dict_int.map(|fast| (fast, fast.groups)) {
            Some((fast, ResolvedNumSlice::I16(g))) => {
                let to_g = |v: i16| i64::from(v).cast_unsigned();
                return self.push_int_dict_int_pairs(fast, g, to_g, (len, direct), last, push);
            }
            Some((fast, ResolvedNumSlice::I32(g))) => {
                let to_g = |v: i32| i64::from(v).cast_unsigned();
                return self.push_int_dict_int_pairs(fast, g, to_g, (len, direct), last, push);
            }
            Some((fast, ResolvedNumSlice::I64(g))) => {
                return self.push_int_dict_int_pairs(
                    fast,
                    g,
                    i64::cast_unsigned,
                    (len, direct),
                    last,
                    push,
                );
            }
            _ => {}
        }
        let mut pair = self.pair.template();
        let (words, key) = (self.pair.words(), self.key_words);
        for row in 0..len {
            if !direct && row > 0 && self.same_raw(row, row - 1) {
                continue;
            }
            self.write_row(row, &mut pair)?;
            if !direct && last.is_some_and(|l| l[..key] == pair[..key]) {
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
        direct: bool,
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
            return self.push_dict_int_pairs_general(fast, tile_len, direct, last, push);
        };
        let mut pair = self.pair.template();
        self.pair
            .write(&mut pair, &[0, 0], 0, Some(&[0]), &[0], 1)?;
        let (words, rep_at) = (self.pair.words(), self.key_words);
        let mut last_key = (!direct)
            .then_some(*last)
            .flatten()
            .map(|l| (l[0], l[1], l[2], fast.flags_word.map_or(0, |fw| l[fw])));
        let (mut prev, mut pushed) = (None, false);
        for (&code, &val) in fast.codes[..tile_len].iter().zip(&vals[..tile_len]) {
            if !direct && prev == Some((code, val)) {
                continue;
            }
            prev = Some((code, val));
            let fp = *fps.get(code as usize).ok_or_else(|| {
                DataFusionError::Execution(format!("dict code {code} missing fingerprint"))
            })?;
            #[cfg(any(test, feature = "test-support"))]
            let fp = self.force_group(fp, 0);
            let key = (fp[0], fp[1], val.cast_unsigned(), 0);
            if !direct && last_key == Some(key) {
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
        (tile_len, direct): (usize, bool),
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut pair = self.pair.template();
        self.pair
            .write(&mut pair, &[0, 0, 0], 0, Some(&[0]), &[0], 1)?;
        let (words, rep_at) = (self.pair.words(), self.key_words);
        let flags_at = |l: &[u64; SINGLE_ARG_PAIR_MAX_WORDS]| fast.flags_word.map_or(0, |fw| l[fw]);
        let mut last_key = (!direct)
            .then_some(*last)
            .flatten()
            .map(|l| ([l[0], l[1], l[2], l[3]], flags_at(&l)));
        let (mut prev, mut pushed) = (None, false);
        let rows = groups[..tile_len]
            .iter()
            .zip(&fast.codes[..tile_len])
            .zip(&fast.values[..tile_len]);
        for ((&g, &code), &val) in rows {
            let g = to_g(g);
            if !direct && prev == Some((g, code, val)) {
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
            if !direct && last_key == Some(key) {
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
        direct: bool,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        mut push: impl FnMut(&[u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut pair = self.pair.template();
        let words = self.pair.words();
        let flags_at = |l: &[u64; SINGLE_ARG_PAIR_MAX_WORDS]| fast.flags_word.map_or(0, |fw| l[fw]);
        let mut last_key = (!direct)
            .then_some(*last)
            .flatten()
            .map(|l| (l[0], l[1], l[2], flags_at(&l)));
        let mut pushed = false;
        let mut prev = None;
        for row in 0..tile_len {
            let code = fast.validity.is_valid(row).then(|| fast.codes[row]);
            let arg = self
                .arg_validity
                .is_valid(row)
                .then(|| read_int_slice_word(fast.values, row));
            if !direct && prev == Some((code, arg)) {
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
            if !direct && last_key == Some(key) {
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

    /// Pushes this tile's pairs straight into `t1` via [`T1Writer::push_fixed`]
    /// with zero intermediate staging, validating each record width against `W`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when a record's width does not match `W`,
    /// on a missing fingerprint, on a SQL `NULL` reaching a non-null identity
    /// layout, or if `t1` insertion fails.
    ///
    /// # Panics
    ///
    /// Panics if `tile_len` exceeds any bound lane length.
    fn push_direct<const W: usize>(
        &mut self,
        tile_len: usize,
        route: WindowRunRoute,
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        t1: &mut T1Writer<'_, '_>,
        store: &mut BlockStore,
        #[cfg(test)] emit_counters: &mut PairEmitCounters,
    ) -> DataFusionResult<()> {
        self.push_pairs(tile_len, route, last, |rec| {
            let fixed = <[u64; W]>::try_from(rec).map_err(|_| {
                DataFusionError::Internal(format!(
                    "typed pair record width {} != fixed width {W}",
                    rec.len()
                ))
            })?;
            t1.push_fixed(fixed, store)?;
            count_direct_push(
                #[cfg(test)]
                emit_counters,
                #[cfg(test)]
                2,
            );
            Ok(())
        })
    }

    /// Pushes this tile's pairs straight into `t1`, selecting fixed-width
    /// [`T1Writer::push_fixed`] for widths `2..=8` and runtime `push` above.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::push_direct`] and [`Self::push_pairs`] errors.
    fn push_for_width(
        &mut self,
        (width, tile_len, route): (usize, usize, WindowRunRoute),
        last: &mut Option<[u64; SINGLE_ARG_PAIR_MAX_WORDS]>,
        t1: &mut T1Writer<'_, '_>,
        bs: &mut BlockStore,
        #[cfg(test)] cnt: &mut PairEmitCounters,
    ) -> DataFusionResult<()> {
        match width {
            2 => self.push_direct::<2>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            3 => self.push_direct::<3>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            4 => self.push_direct::<4>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            5 => self.push_direct::<5>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            6 => self.push_direct::<6>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            7 => self.push_direct::<7>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            8 => self.push_direct::<8>(
                tile_len,
                route,
                last,
                t1,
                bs,
                #[cfg(test)]
                cnt,
            ),
            _ => self.push_pairs(tile_len, route, last, |rec| {
                t1.push(rec, bs)?;
                count_physical_push(
                    #[cfg(test)]
                    cnt,
                );
                Ok(())
            }),
        }
    }
}

/// Precomputed tile view column positions for an ingest worker.
pub(super) struct ResolvedColPositions {
    pub(super) groups: Vec<usize>,
    pub(super) riders: Vec<Option<usize>>,
    pub(super) distincts: Vec<usize>,
}

/// Precomputes tile view column positions once for an ingest worker.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a required column is absent from `needed_cols`.
pub(super) fn resolve_col_positions(
    layout: &DistinctEngineLayout,
    needed_cols: &[usize],
) -> DataFusionResult<ResolvedColPositions> {
    let groups = layout
        .group_cols
        .iter()
        .map(|g| find_col_pos(needed_cols, g.col_idx()))
        .collect::<DataFusionResult<Vec<_>>>()?;
    let riders = layout
        .effective_riders()
        .iter()
        .map(|r| r.col_idx.map(|c| find_col_pos(needed_cols, c)).transpose())
        .collect::<DataFusionResult<Vec<_>>>()?;
    let distincts = layout
        .spec
        .distincts
        .iter()
        .map(|d| find_col_pos(needed_cols, d.col_idx))
        .collect::<DataFusionResult<Vec<_>>>()?;
    Ok(ResolvedColPositions {
        groups,
        riders,
        distincts,
    })
}

/// Collects deduplicated input column indices needed by `layout`.
pub(super) fn collect_needed_cols(layout: &DistinctEngineLayout) -> Vec<usize> {
    let mut cols = Vec::new();
    let mut push_uniq = |c| {
        if !cols.contains(&c) {
            cols.push(c);
        }
    };
    for g in &layout.group_cols {
        push_uniq(g.col_idx());
    }
    for d in &layout.spec.distincts {
        push_uniq(d.col_idx);
    }
    for r in layout.effective_riders() {
        if let Some(c) = r.col_idx {
            push_uniq(c);
        }
    }
    cols
}

/// Finds the position of `col_idx` inside `needed_cols`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `col_idx` is absent from `needed_cols`.
#[inline]
fn find_col_pos(needed_cols: &[usize], col_idx: usize) -> DataFusionResult<usize> {
    needed_cols
        .iter()
        .position(|&c| c == col_idx)
        .ok_or_else(|| DataFusionError::Internal(format!("missing column {col_idx} in tile")))
}

/// Splits `0..base_len` along any multi-chunk field boundaries inside
/// `struct_arr` so every sub-span aligns to single-leaf primitive or dict arrays.
pub(super) fn collect_leaf_sub_spans(
    struct_arr: &vortex::array::arrays::StructArray,
    needed_cols: &[usize],
    base_len: usize,
) -> Vec<(usize, usize)> {
    let mut bounds = Vec::new();
    for &col_idx in needed_cols {
        let mut peeled = Vec::new();
        peel_chunked_and_slice(
            struct_arr.unmasked_field(col_idx),
            0,
            base_len,
            0,
            &mut peeled,
        );
        if peeled.len() > 1 {
            if bounds.is_empty() {
                bounds.push(0);
                bounds.push(base_len);
            }
            for (_, _, slen, local_start) in peeled {
                if slen > 0 {
                    bounds.push(local_start);
                    bounds.push(local_start.saturating_add(slen).min(base_len));
                }
            }
        }
    }
    if bounds.is_empty() {
        return vec![(0, base_len)];
    }
    bounds.sort_unstable();
    bounds.dedup();
    bounds
        .windows(2)
        .filter_map(|w| {
            let len = w[1].saturating_sub(w[0]);
            (len > 0).then_some((w[0], len))
        })
        .collect()
}

/// Pushes a [`TypedPairTile`]-shaped tile's pairs straight into `t1` through
/// [`TypedPairTile::push_direct`] for widths `2..=8`, retaining the last pair
/// across compatible tiles. Returns `false` (nothing ingested, retained run
/// dropped) when the tile does not bind. Test builds credit the pushes of both
/// specialized loops, [`DictIntPair`] and [`IntDictIntPair`], to the sink's
/// dictionary integer-argument tally.
///
/// # Errors
///
/// Returns [`DataFusionError`] on a missing fingerprint, a SQL `NULL`
/// reaching a non-null identity layout, or `T1` insertion failure.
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
    let const_key = tile_len <= 1
        || (sink
            .group_v_pos
            .iter()
            .all(|&p| is_const_col(sink.const_col_mask, p))
            && sink
                .distinct_v_pos
                .first()
                .is_some_and(|&p| is_const_col(sink.const_col_mask, p)));
    let route = select_window_route(sink.carry_admission, const_key);
    #[cfg(any(test, feature = "test-support"))]
    {
        tile.forced_hash = sink.forced_composite_hash;
    }
    let width = sink.layout.fold.record.words();
    let (bs, last) = (&mut *sink.block_store, &mut *sink.typed_pair_run);
    tile.push_for_width(
        (width, tile_len, route),
        last,
        t1,
        bs,
        #[cfg(test)]
        &mut *sink.pair_emit,
    )?;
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
