//! Direct `Count + SumI64 + AvgF64` (`Q30`/`Q31`/`Q32` shape) carry producer
//! into `T1`.
//!
//! Reuses [`HitLayout::of`] as the single layout owner and
//! [`PrimNumTile`] / [`prepare_fixed_tile_fast`] as the span-level lane
//! binders so admitted mixed-aggregate tiles bypass generic `fold_op_range`
//! dispatch and write closed runs directly into reserved `T1` destination
//! slots through [`crate::engine::t1::T1Writer::emit_fixed`].

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::datatypes::DataType;
use datafusion::error::Result as DataFusionResult;
use vortex::array::ExecutionCtx;
use vortex::dtype::PType;

use crate::engine::probe::HitLayout;
use crate::vortex_engine::agg_state::AggKind;
use crate::vortex_scan::prepared_lanes::tile_row_valid;

use super::{
    CarryKey, EngineAggPlan, FixedKeyRow, PrimNumTile, TileCol, TileIngestBuffers, TileSink,
    is_plain_int_key_type, open_prim_num_tile, prepare_fixed_tile_fast, run_end_f64,
};

#[cfg(test)]
static TYPED_AVG_TILE_ROWS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static FOLD_OP_RANGE_CALLS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static CSA_ADMITTED_TILES: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static CSA_ADMITTED_ROWS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static CSA_REJECTED_TILES: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static CSA_CLOSED_RUNS: AtomicUsize = AtomicUsize::new(0);

/// Resets the test-only counter tracking rows folded by typed `AvgF64` tile
/// dispatch (excluding `PrimNumTile::Fallback`).
#[cfg(test)]
pub(crate) fn reset_typed_avg_tile_rows_for_test() {
    TYPED_AVG_TILE_ROWS.store(0, AtomicOrdering::Relaxed);
}

/// Returns the number of rows folded by typed `AvgF64` tile dispatch since the last reset.
#[cfg(test)]
#[must_use]
pub(crate) fn typed_avg_tile_rows_for_test() -> usize {
    TYPED_AVG_TILE_ROWS.load(AtomicOrdering::Relaxed)
}

/// Records `n` rows folded by typed `AvgF64` tile dispatch in tests.
#[cfg(test)]
#[inline]
pub(super) fn add_typed_avg_tile_rows(n: usize) {
    TYPED_AVG_TILE_ROWS.fetch_add(n, AtomicOrdering::Relaxed);
}

/// Records one generic `fold_op_range` invocation in tests.
#[cfg(test)]
#[inline]
pub(super) fn record_fold_op_range_call() {
    FOLD_OP_RANGE_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
}

/// Snapshot of mixed-aggregate direct-producer and generic-fold counters for tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CsaCounters {
    /// Generic `fold_op_range` calls executed.
    pub(crate) fold_op_range_calls: usize,
    /// Tiles admitted to [`try_push_count_sum_avg_tile`].
    pub(crate) admitted_tiles: usize,
    /// Rows processed by admitted tiles.
    pub(crate) admitted_rows: usize,
    /// Tiles rejected by `CountSumAvg` admission (falling back to general ingest).
    pub(crate) rejected_tiles: usize,
    /// Runs closed directly via `T1Writer::emit_fixed`.
    pub(crate) closed_runs: usize,
}

/// Resets all `CountSumAvg` and generic `fold_op_range` test counters.
#[cfg(test)]
pub(crate) fn reset_csa_counters_for_test() {
    FOLD_OP_RANGE_CALLS.store(0, AtomicOrdering::Relaxed);
    CSA_ADMITTED_TILES.store(0, AtomicOrdering::Relaxed);
    CSA_ADMITTED_ROWS.store(0, AtomicOrdering::Relaxed);
    CSA_REJECTED_TILES.store(0, AtomicOrdering::Relaxed);
    CSA_CLOSED_RUNS.store(0, AtomicOrdering::Relaxed);
}

/// Reads the current `CountSumAvg` and generic `fold_op_range` test counters.
#[cfg(test)]
#[must_use]
pub(crate) fn csa_counters_for_test() -> CsaCounters {
    CsaCounters {
        fold_op_range_calls: FOLD_OP_RANGE_CALLS.load(AtomicOrdering::Relaxed),
        admitted_tiles: CSA_ADMITTED_TILES.load(AtomicOrdering::Relaxed),
        admitted_rows: CSA_ADMITTED_ROWS.load(AtomicOrdering::Relaxed),
        rejected_tiles: CSA_REJECTED_TILES.load(AtomicOrdering::Relaxed),
        closed_runs: CSA_CLOSED_RUNS.load(AtomicOrdering::Relaxed),
    }
}

/// Validity bit for slot `0` (`Count`).
const COUNT_VALID: u64 = 1 << 0;
/// Validity bit for slot `1` (`SumI64`).
const SUM_VALID: u64 = 1 << 1;
/// Validity bit for slot `2` (`AvgF64`).
const AVG_VALID: u64 = 1 << 2;

/// Register-resident open run for an admitted `Count + SumI64 + AvgF64` tile.
///
/// Layout matches [`HitLayout::CountSumAvg`] word-for-word:
/// `[key; KW][Count sentinel][SumI64][AvgF64 sum, count][validity]`.
#[derive(Clone, Copy, Debug)]
struct CountSumAvgCarry<const KW: usize> {
    /// Canonical packed fixed key (`[lo]` for `KW = 1`, `[lo, hi]` for `KW = 2`).
    key: [u64; KW],
    /// Accumulated `COUNT(*)` sentinel value (slot `0`, validity bit `0`).
    count: u64,
    /// Accumulated wrapping two's-complement `SumI64` bits (slot `1`, validity bit `1`).
    sum: u64,
    /// Accumulated sequential `AvgF64` sum (slot `2` word `0`, validity bit `2`).
    avg_sum: f64,
    /// Accumulated `AvgF64` non-null sample count (slot `2` word `1`, validity bit `2`).
    avg_count: u64,
    /// Record validity word (bits `0..=2` for slot validity, bits `8..=15` for `null_seen`).
    validity: u64,
}

impl<const KW: usize> CountSumAvgCarry<KW> {
    /// Loads the open carry record any tile path left in `bufs.carry_rec`.
    ///
    /// # Panics
    /// Panics if `bufs.carry_rec` is shorter than `KW + 5` words.
    #[inline]
    fn load(bufs: &TileIngestBuffers) -> Self {
        let mut key = [0_u64; KW];
        key.copy_from_slice(&bufs.carry_rec[..KW]);
        Self {
            key,
            count: bufs.carry_rec[KW],
            sum: bufs.carry_rec[KW + 1],
            avg_sum: f64::from_bits(bufs.carry_rec[KW + 2]),
            avg_count: bufs.carry_rec[KW + 3],
            validity: bufs.carry_rec[KW + 4],
        }
    }

    /// Opens a one-row carry run for `key` with optional `sum` bits and `avg` value.
    #[inline]
    fn open(key: [u64; KW], sum: Option<u64>, avg: Option<f64>) -> Self {
        let validity = COUNT_VALID
            | if sum.is_some() { SUM_VALID } else { 0 }
            | if avg.is_some() { AVG_VALID } else { 0 };
        Self {
            key,
            count: 1,
            sum: sum.unwrap_or(0),
            avg_sum: avg.unwrap_or(0.0),
            avg_count: u64::from(avg.is_some()),
            validity,
        }
    }

    /// Folds one row's optional `sum` bits and `avg` value into this open run.
    ///
    /// Preserves exact `ValidFold` / `fold_avg_range` semantics: an unset
    /// `SumI64` or `AvgF64` slot takes the first valid sample verbatim (keeping
    /// `-0.0` sign, `NaN`, and `Inf`) and marks its validity bit; subsequent
    /// valid samples accumulate with wrapping integer add and sequential `f64`
    /// addition.
    #[inline]
    fn fold_row(&mut self, sum: Option<u64>, avg: Option<f64>) {
        self.count = self.count.wrapping_add(1);
        if let Some(v) = sum {
            if (self.validity & SUM_VALID) == 0 {
                self.sum = v;
                self.validity |= SUM_VALID;
            } else {
                self.sum = self.sum.wrapping_add(v);
            }
        }
        if let Some(f) = avg {
            if (self.validity & AVG_VALID) == 0 {
                self.avg_sum = f;
                self.avg_count = 1;
                self.validity |= AVG_VALID;
            } else {
                self.avg_sum += f;
                self.avg_count = self.avg_count.wrapping_add(1);
            }
        }
    }

    /// Writes the five aggregate tail words (`count`, `sum`, `avg_sum_bits`,
    /// `avg_count`, `validity`) as raw `u64` stores directly into `tail`.
    ///
    /// # Panics
    ///
    /// Panics if `tail` is shorter than five words.
    #[inline]
    fn write_tail(&self, avg_sum_bits: u64, tail: &mut [u64]) {
        tail[0] = self.count;
        tail[1] = self.sum;
        tail[2] = avg_sum_bits;
        tail[3] = self.avg_count;
        tail[4] = self.validity;
    }

    /// Publishes this open carry directly into `bufs.carry_rec` at the end of a
    /// tile without constructing an intermediate `[u64; RW]` record.
    ///
    /// # Panics
    ///
    /// Panics if `bufs.carry_rec` is not `RW` words wide (`RW == KW + 5`).
    #[inline]
    fn store_into<const RW: usize>(&self, bufs: &mut TileIngestBuffers) {
        debug_assert_eq!(RW, KW + 5);
        let avg_sum_bits = self.avg_sum.to_bits();
        bufs.carry_rec[..KW].copy_from_slice(&self.key);
        self.write_tail(avg_sum_bits, &mut bufs.carry_rec[KW..RW]);
        bufs.carry_key = CarryKey {
            fixed_lo: self.key[0],
            fixed_hi: if KW > 1 { self.key[1] } else { 0 },
            fixed_valid: true,
            str_fp: [0, 0],
            str_null: false,
            str_dict_src: None,
        };
        bufs.carry_open = true;
    }
}

/// Bound `PrimNumTile` inputs for an admitted `CountSumAvg` tile.
struct AdmittedCsa<'a> {
    /// Fixed-key word width (`1` or `2`).
    key_words: usize,
    /// Bound `SumI64` numeric tile (never `PrimNumTile::Fallback` or float `RunEnd`).
    sum: PrimNumTile<'a>,
    /// Bound `AvgF64` numeric tile (never `PrimNumTile::Fallback`).
    avg: PrimNumTile<'a>,
    /// Whether `avg` integer bits are interpreted as signed.
    avg_signed: bool,
}

/// Checks whether `(plan, aggs, tile_cols)` matches the admitted
/// `CountSumAvg` direct-producer contract, reusing [`HitLayout::of`] and
/// [`open_prim_num_tile`].
///
/// # Panics
/// Panics if `sum_col` or `avg_col` from `aggs` falls outside `tile_cols`.
fn admit_count_sum_avg<'a>(
    plan: &'a EngineAggPlan,
    aggs: &'a [AggKind],
    tile_cols: &[TileCol<'a>],
) -> Option<AdmittedCsa<'a>> {
    if plan.str_proj_col.is_some()
        || HitLayout::of(&plan.record) != Some(HitLayout::CountSumAvg)
        || plan.agg_slot_indices.as_slice() != [0, 1, 2]
    {
        return None;
    }
    let schema = plan.fixed_schema()?;
    let kw = plan.record.key_words;
    if schema.single_col_null_side
        || !matches!(kw, 1 | 2)
        || plan.fixed_words != kw
        || !schema
            .cols
            .iter()
            .all(|c| is_plain_int_key_type(&c.data_type))
    {
        return None;
    }
    let [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: sum_col,
            input_type: sum_in,
            output_type: DataType::Int64,
            ..
        },
        AggKind::Avg {
            proj_col: avg_col,
            input_type: avg_in,
            ..
        },
    ] = aggs
    else {
        return None;
    };
    if !sum_in.is_integer() || !avg_in.is_integer() {
        return None;
    }
    let sum = open_prim_num_tile(tile_cols[*sum_col], sum_in, &DataType::Int64);
    let avg = open_prim_num_tile(tile_cols[*avg_col], avg_in, avg_in);
    if matches!(
        sum,
        PrimNumTile::Fallback { .. }
            | PrimNumTile::RunEnd {
                ptype: PType::F16 | PType::F32 | PType::F64,
                ..
            }
    ) || matches!(
        avg,
        PrimNumTile::Fallback { .. }
            | PrimNumTile::RunEnd {
                ptype: PType::F16,
                ..
            }
    ) {
        return None;
    }
    let avg_signed = !avg_in.is_unsigned_integer();
    Some(AdmittedCsa {
        key_words: kw,
        sum,
        avg,
        avg_signed,
    })
}

/// Dispatches an admitted `Count + SumI64 + AvgF64` tile directly through
/// [`CountSumAvgCarry`], returning `None` when the tile must use the general
/// path (preserving exact overflow, `NaN`, and validity semantics).
///
/// # Errors
/// Returns [`DataFusionError`] when fixed-key packing or `T1Writer::emit_fixed`
/// fails.
///
/// # Panics
/// Panics if a projected column index falls outside `tile_cols` or if
/// `tile_len` exceeds a column's decoded row count.
pub(super) fn try_push_count_sum_avg_tile(
    plan: &EngineAggPlan,
    aggs: &[AggKind],
    tile_cols: &[TileCol<'_>],
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    ctx: &mut ExecutionCtx,
    sink: &mut TileSink<'_, '_>,
) -> Option<DataFusionResult<()>> {
    let Some(admitted) = admit_count_sum_avg(plan, aggs, tile_cols) else {
        #[cfg(test)]
        if HitLayout::of(&plan.record) == Some(HitLayout::CountSumAvg) {
            CSA_REJECTED_TILES.fetch_add(1, AtomicOrdering::Relaxed);
        }
        return None;
    };
    let schema = plan.fixed_schema()?;
    if let Err(e) = prepare_fixed_tile_fast(schema, tile_cols, tile_len, bufs, ctx) {
        return Some(Err(e));
    }
    #[cfg(test)]
    {
        CSA_ADMITTED_TILES.fetch_add(1, AtomicOrdering::Relaxed);
        CSA_ADMITTED_ROWS.fetch_add(tile_len, AtomicOrdering::Relaxed);
    }
    let res = match admitted.key_words {
        1 => push_csa_tile::<1, 6>(&admitted, tile_len, bufs, sink),
        2 => push_csa_tile::<2, 7>(&admitted, tile_len, bufs, sink),
        _ => unreachable!("admit_count_sum_avg validates key_words in 1..=2"),
    };
    Some(res)
}

/// Executes one admitted `KW`-key-word, `RW`-record-word tile using bound
/// span-level lanes and emits closed runs straight to `sink.t1.emit_fixed`.
///
/// # Errors
/// Returns [`DataFusionError`] when `sink.t1.emit_fixed` fails.
///
/// # Panics
/// Panics if `tile_len` exceeds `bufs.scratch_fixed` or either bound numeric
/// lane, or if `bufs.carry_rec` is not `RW` words wide.
fn push_csa_tile<const KW: usize, const RW: usize>(
    admitted: &AdmittedCsa<'_>,
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let wide = KW > 1;
    let open = bufs.carry_open.then(|| CountSumAvgCarry::<KW>::load(bufs));
    let keys = &bufs.scratch_fixed[..tile_len];
    let hashes = &mut bufs.hashes;
    let mut close = |run: &CountSumAvgCarry<KW>| -> DataFusionResult<()> {
        let avg_sum_bits = run.avg_sum.to_bits();
        sink.t1.emit_fixed::<RW, KW>(&run.key, sink.store, |tail| {
            run.write_tail(avg_sum_bits, tail);
        })?;
        *hashes += 1;
        #[cfg(test)]
        CSA_CLOSED_RUNS.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(())
    };
    let final_open = match (admitted.sum, admitted.avg) {
        // ClickBench Q30/Q31/Q32 schema (`IsRefresh` INTEGER, `ResolutionWidth` INTEGER):
        // zero per-row enum dispatch on either aggregate lane.
        (PrimNumTile::I32(sv, sval), PrimNumTile::I32(av, aval)) if admitted.avg_signed => {
            #[cfg(test)]
            add_typed_avg_tile_rows(tile_len);
            fold_csa_rows(
                keys,
                wide,
                open,
                |r| tile_row_valid(sval, r).then(|| i64::from(sv[r]).cast_unsigned()),
                |r| tile_row_valid(aval, r).then(|| f64::from(av[r])),
                &mut close,
            )?
        }
        (sum, avg) => {
            #[cfg(test)]
            add_typed_avg_tile_rows(tile_len);
            let avg_signed = admitted.avg_signed;
            fold_csa_rows(
                keys,
                wide,
                open,
                |r| prim_sum_i64_at(sum, r),
                |r| prim_avg_f64_at(avg, avg_signed, r),
                &mut close,
            )?
        }
    };
    if let Some(open) = final_open {
        open.store_into::<RW>(bufs);
    }
    Ok(())
}

/// Folds `keys` row-by-row into [`CountSumAvgCarry<KW>`], invoking `close`
/// directly whenever the admitted run's canonical fixed key changes.
///
/// # Errors
/// Propagates errors from `close`.
///
/// # Panics
/// Panics if `KW` is outside `1..=2` or if `sum_at`/`avg_at` panics for a row
/// index in `0..keys.len()`.
#[inline]
fn fold_csa_rows<const KW: usize>(
    keys: &[u128],
    wide: bool,
    mut run: Option<CountSumAvgCarry<KW>>,
    sum_at: impl Fn(usize) -> Option<u64>,
    avg_at: impl Fn(usize) -> Option<f64>,
    close: &mut impl FnMut(&CountSumAvgCarry<KW>) -> DataFusionResult<()>,
) -> DataFusionResult<Option<CountSumAvgCarry<KW>>> {
    for (r, &packed) in keys.iter().enumerate() {
        let fixed = FixedKeyRow::unpack(packed, wide, true);
        let key = if KW == 1 {
            let mut k = [0_u64; KW];
            k[0] = fixed.lo;
            k
        } else {
            let mut k = [0_u64; KW];
            k[0] = fixed.lo;
            k[1] = fixed.hi;
            k
        };
        let s = sum_at(r);
        let a = avg_at(r);
        if let Some(open) = run.as_mut()
            && open.key == key
        {
            open.fold_row(s, a);
            continue;
        }
        if let Some(open) = &run {
            close(open)?;
        }
        run = Some(CountSumAvgCarry::open(key, s, a));
    }
    Ok(run)
}

/// Reads row `r` of a non-fallback `PrimNumTile` as `SumI64` bits (`None` when NULL),
/// matching `PrimNumTile::visit_bits(r..r + 1, None, ...)`.
///
/// # Panics
/// Panics if `tile` is [`PrimNumTile::Fallback`] or if `r` is out of bounds.
#[inline]
fn prim_sum_i64_at(tile: PrimNumTile<'_>, r: usize) -> Option<u64> {
    match tile {
        PrimNumTile::I8(v, val) => tile_row_valid(val, r).then(|| i64::from(v[r]).cast_unsigned()),
        PrimNumTile::I16(v, val) => tile_row_valid(val, r).then(|| i64::from(v[r]).cast_unsigned()),
        PrimNumTile::I32(v, val) => tile_row_valid(val, r).then(|| i64::from(v[r]).cast_unsigned()),
        PrimNumTile::I64(v, val) => tile_row_valid(val, r).then(|| v[r].cast_unsigned()),
        PrimNumTile::U8(v, val) => tile_row_valid(val, r).then(|| u64::from(v[r])),
        PrimNumTile::U16(v, val) => tile_row_valid(val, r).then(|| u64::from(v[r])),
        PrimNumTile::U32(v, val) => tile_row_valid(val, r).then(|| u64::from(v[r])),
        PrimNumTile::U64(v, val) => {
            tile_row_valid(val, r).then(|| i64::try_from(v[r]).unwrap_or(0).cast_unsigned())
        }
        PrimNumTile::RunEnd { bits, valid, .. } => valid[r].then(|| bits[r]),
        PrimNumTile::Fallback { .. } => unreachable!("admit_count_sum_avg rejects Fallback"),
    }
}

/// Reads row `r` of a non-fallback `PrimNumTile` as `f64` (`None` when NULL),
/// matching `fold_avg_range`.
///
/// # Panics
/// Panics if `tile` is [`PrimNumTile::Fallback`] or if `r` is out of bounds.
#[inline]
fn prim_avg_f64_at(tile: PrimNumTile<'_>, signed: bool, r: usize) -> Option<f64> {
    match tile {
        PrimNumTile::I8(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::I16(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::I32(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::I64(v, val) => tile_row_valid(val, r).then(|| v[r] as f64),
        PrimNumTile::U8(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::U16(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::U32(v, val) => tile_row_valid(val, r).then(|| f64::from(v[r])),
        PrimNumTile::U64(v, val) => tile_row_valid(val, r).then(|| {
            if signed {
                v[r].cast_signed() as f64
            } else {
                v[r] as f64
            }
        }),
        PrimNumTile::RunEnd { bits, valid, ptype } => valid[r].then(|| run_end_f64(bits[r], ptype)),
        PrimNumTile::Fallback { .. } => unreachable!("admit_count_sum_avg rejects Fallback"),
    }
}
