//! Register-direct prepared tile ingestion and carry-folding into `T1`.
//!
//! Replaces per-row scratch record zeroing, full-record encoding, and `memcmp`
//! comparisons with hoisted primitive/dictionary slices and register-level
//! [`CarryKey`] equality checks that fold matching runs directly in place.

use std::ops::Range;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    Array, ArrayRef, BooleanArray, Date32Array, Date64Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{DataType, TimeUnit};
use datafusion::common::DataFusionError;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::MemoryPool;
use num_traits::ToPrimitive as _;
use vortex::array::{ExecutionCtx, arrays::PrimitiveArray};
use vortex::encodings::fastlanes::TileValidity;
use vortex::{dtype::PType, mask::Mask, scalar::Scalar};

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::key::CodeRepresentative;
use crate::oracle::engine::t1::T1Writer;
use crate::oracle::engine::{
    MINCODE_NONE, RecordDesc, SlotKind, float4_pl, float8_pl, record_valid, set_record_valid,
};
use crate::oracle::fused::distinct_exec::extract::{prim_tile_i64, prim_tile_u64};
use crate::oracle::fused::distinct_exec::plan::WorkerTextRegistry;
use crate::oracle::vortex_engine::FusedReservation;
use crate::oracle::vortex_engine::agg_state::AggKind;
use crate::oracle::vortex_engine::key_layout::{FixedKeyCol, FixedKeySchema};
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, DictValuesCache, PackColMode, VortexColumn, pack_fixed_col_into_u128,
    visit_run_ends,
};
use crate::oracle::vortex_scan::prepared_lanes::dict::{PreparedDictCodeTile, PreparedDictLane};
use crate::oracle::vortex_scan::prepared_lanes::{
    PreparedPrimitiveTile, TILE_ROWS, tile_row_valid,
};

use super::EngineAggPlan;
use super::ingest::recycle_vec;

/// Dispatches once on a [`PreparedPrimitiveTile`] and calls
/// `$f(values[..$len], validity, to_u64, $args..)`, `to_u64` widening the native
/// integer to raw two's-complement key bits, so typed loops never re-dispatch.
macro_rules! with_key_slice {
    ($tile:expr, $len:expr, $f:ident($($arg:expr),*)) => {
        match $tile {
            PreparedPrimitiveTile::I8(t) => {
                $f(&t.values[..$len], t.validity, |v| i64::from(v).cast_unsigned(), $($arg),*)
            }
            PreparedPrimitiveTile::I16(t) => {
                $f(&t.values[..$len], t.validity, |v| i64::from(v).cast_unsigned(), $($arg),*)
            }
            PreparedPrimitiveTile::I32(t) => {
                $f(&t.values[..$len], t.validity, |v| i64::from(v).cast_unsigned(), $($arg),*)
            }
            PreparedPrimitiveTile::I64(t) => {
                $f(&t.values[..$len], t.validity, i64::cast_unsigned, $($arg),*)
            }
            PreparedPrimitiveTile::U8(t) => $f(&t.values[..$len], t.validity, u64::from, $($arg),*),
            PreparedPrimitiveTile::U16(t) => $f(&t.values[..$len], t.validity, u64::from, $($arg),*),
            PreparedPrimitiveTile::U32(t) => $f(&t.values[..$len], t.validity, u64::from, $($arg),*),
            PreparedPrimitiveTile::U64(t) => $f(&t.values[..$len], t.validity, |v| v, $($arg),*),
        }
    };
}

#[cfg(test)]
static TYPED_AVG_TILE_ROWS: AtomicUsize = AtomicUsize::new(0);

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

/// Reusable per-column 1,024-row buffer holding only the 1 KiB validity mask
/// for nullable Arrow integer tiles, and lazily allocating the 8 KiB `bits`
/// buffer only for `RunEnd` tiles, admitted against the query memory pool.
pub(super) struct DenseTileBuf {
    pub(super) bits: Option<Box<[u64; TILE_ROWS]>>,
    pub(super) valid: Box<[bool; TILE_ROWS]>,
    res: Option<FusedReservation>,
}

impl DenseTileBuf {
    /// Allocates the 1 KiB validity mask, admitting it against `pool` when
    /// present; `bits` remains `None` until [`Self::try_ensure_bits`] is called.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses 1 KiB.
    pub(super) fn try_new_valid(pool: Option<&Arc<dyn MemoryPool>>) -> DataFusionResult<Self> {
        let mut res = pool.map(|p| FusedReservation::new("EngineExec[dense_tile]", p));
        if let Some(r) = res.as_mut() {
            r.try_grow(std::mem::size_of::<[bool; TILE_ROWS]>())?;
        }
        Ok(Self {
            bits: None,
            valid: Box::new([false; TILE_ROWS]),
            res,
        })
    }

    /// Lazily admits and allocates the 8 KiB `bits` array for `RunEnd` decoding.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses 8 KiB.
    pub(super) fn try_ensure_bits(&mut self) -> DataFusionResult<&mut [u64; TILE_ROWS]> {
        if self.bits.is_none() {
            if let Some(r) = self.res.as_mut() {
                r.try_grow(std::mem::size_of::<[u64; TILE_ROWS]>())?;
            }
            self.bits = Some(Box::new([0_u64; TILE_ROWS]));
        }
        Ok(self.bits.as_deref_mut().expect("bits initialized"))
    }
}

impl Default for DenseTileBuf {
    fn default() -> Self {
        Self::try_new_valid(None).expect("unbounded test DenseTileBuf")
    }
}

/// Per-tile decoded column view across `[0..tile_len)`.
#[derive(Clone, Copy)]
pub(super) enum TileCol<'a> {
    Primitive(PreparedPrimitiveTile<'a>),
    RunEnd {
        bits: &'a [u64],
        valid: &'a [bool],
        ptype: PType,
    },
    Constant {
        scalar: &'a Scalar,
        ancestor_valid: &'a [bool],
    },
    Dict {
        tile: PreparedDictCodeTile<'a>,
        lane: &'a PreparedDictLane,
        part_id: u32,
    },
    Arrow {
        arr: &'a dyn Array,
        offset: usize,
        ancestor_valid: &'a [bool],
    },
}

impl TileCol<'_> {
    /// Returns `true` when tile position `tile_pos` is non-null.
    #[inline]
    pub(super) fn is_valid(&self, tile_pos: usize) -> bool {
        match self {
            Self::Primitive(tile) => tile_row_valid(tile_validity_of(tile), tile_pos),
            Self::RunEnd { valid, .. } => valid[tile_pos],
            Self::Constant {
                scalar,
                ancestor_valid,
            } => ancestor_valid[tile_pos] && !scalar.is_null(),
            Self::Dict { tile, .. } => tile_row_valid(tile.validity, tile_pos),
            Self::Arrow {
                arr,
                offset,
                ancestor_valid,
            } => ancestor_valid[tile_pos] && arr.is_valid(*offset + tile_pos),
        }
    }
}

/// Register-resident key for the currently open `carry_rec` run.
#[derive(Clone, Copy, Default)]
pub(super) struct CarryKey {
    pub(super) fixed_lo: u64,
    pub(super) fixed_hi: u64,
    pub(super) fixed_valid: bool,
    pub(super) str_fp: [u64; 2],
    pub(super) str_null: bool,
    pub(super) str_dict_src: Option<(u32, u32)>,
}

/// Mutable worker tile-ingest state passed into [`push_decoded_tile_fast`].
pub(super) struct TileIngestBuffers {
    pub(super) dict_cache: DictValuesCache,
    pub(super) text_reg: WorkerTextRegistry,
    /// Admits every [`Self::text_reg`] mutation; declared after it so the
    /// registry's backing frees before this charge releases.
    pub(super) text_res: FusedReservation,
    pub(super) carry_rec: Vec<u64>,
    pub(super) carry_key: CarryKey,
    pub(super) carry_open: bool,
    pub(super) scratch_fixed: Vec<u128>,
    pub(super) scratch_valid: Vec<u8>,
    /// Reused per-tile aggregate operations (empty between tiles).
    pub(super) agg_ops: Vec<PreparedAggOp<'static>>,
    pub(super) hashes: usize,
    pub(super) fallback_rows: usize,
    /// Observed shape of the previous string-free tile: `true` when its mean
    /// consecutive-key run was shorter than two rows, selecting per-row
    /// emission over run collapse for the next tile.
    pub(super) short_runs: bool,
}

/// Tile-scoped [`T1Writer`] and block store receiving completed carry records.
pub(super) struct TileSink<'a, 'b> {
    /// Writer folding this tile's carry records into the worker's `T1`.
    pub(super) t1: T1Writer<'a, 'b>,
    /// Block store receiving records `T1` spills while the tile folds.
    pub(super) store: &'a mut BlockStore,
}

/// Plan and tile column slice bundle passed to general row ingestion.
struct TileInputs<'a> {
    plan: &'a EngineAggPlan,
    tile_cols: &'a [TileCol<'a>],
    agg_ops: &'a [PreparedAggOp<'a>],
    tile_len: usize,
}

/// Hoisted per-tile validity view for `COUNT(col)`.
#[derive(Clone, Copy)]
pub(super) enum PreparedColValidity<'a> {
    AllValid,
    AllNull,
    Mask(&'a [bool]),
    Tile(TileCol<'a>),
}

impl PreparedColValidity<'_> {
    #[inline]
    fn is_valid(&self, r: usize) -> bool {
        match self {
            Self::AllValid => true,
            Self::AllNull => false,
            Self::Mask(m) => m[r],
            Self::Tile(col) => col.is_valid(r),
        }
    }

    /// Counts valid tile rows in `rows`.
    #[inline]
    fn count(&self, rows: Range<usize>) -> u64 {
        match self {
            Self::AllValid => rows.len() as u64,
            Self::AllNull => 0,
            Self::Mask(m) => m[rows].iter().map(|&ok| u64::from(ok)).sum(),
            Self::Tile(col) => rows.map(|r| u64::from(col.is_valid(r))).sum(),
        }
    }
}

/// Lifts tile-local validity into the prepared-column validity it borrows from.
impl<'a> From<TileValidity<'a>> for PreparedColValidity<'a> {
    /// Maps each variant to its prepared-column counterpart without copying.
    fn from(v: TileValidity<'a>) -> Self {
        match v {
            TileValidity::AllValid => Self::AllValid,
            TileValidity::AllNull => Self::AllNull,
            TileValidity::Mask(m) => Self::Mask(m),
        }
    }
}

/// Hoisted per-tile numeric primitive slice for `SUM`/`MIN`/`MAX`.
#[derive(Clone, Copy)]
pub(super) enum PrimNumTile<'a> {
    I8(&'a [i8], TileValidity<'a>),
    I16(&'a [i16], TileValidity<'a>),
    I32(&'a [i32], TileValidity<'a>),
    I64(&'a [i64], TileValidity<'a>),
    U8(&'a [u8], TileValidity<'a>),
    U16(&'a [u16], TileValidity<'a>),
    U32(&'a [u32], TileValidity<'a>),
    U64(&'a [u64], TileValidity<'a>),
    RunEnd {
        bits: &'a [u64],
        valid: &'a [bool],
        ptype: PType,
    },
    Fallback {
        col: TileCol<'a>,
        in_dt: &'a DataType,
        out_dt: &'a DataType,
    },
}

/// Hoisted per-tile aggregate operation resolved once per 1,024-row tile.
#[derive(Clone, Copy)]
pub(super) enum PreparedAggOp<'a> {
    CountStar {
        off: usize,
        slot_idx: usize,
    },
    CountValid {
        validity: PreparedColValidity<'a>,
        off: usize,
        slot_idx: usize,
    },
    SumI64 {
        src: PrimNumTile<'a>,
        off: usize,
        slot_idx: usize,
    },
    SumU64 {
        src: PrimNumTile<'a>,
        mask: u64,
        off: usize,
        slot_idx: usize,
    },
    ExtremumInt {
        src: PrimNumTile<'a>,
        unsigned: bool,
        mask: u64,
        kind: SlotKind,
        off: usize,
        slot_idx: usize,
    },
    /// `AVG` into an `AvgF64` `[sum, count]` slot; `signed` selects the
    /// integer reinterpretation of primitive input bits.
    AvgF64 {
        src: PrimNumTile<'a>,
        signed: bool,
        off: usize,
        slot_idx: usize,
    },
    Fallback {
        agg: &'a AggKind,
        off: usize,
        slot_idx: usize,
    },
}

/// Hoisted per-tile view for a single-column plain-integer `Primitive` key.
struct SinglePrimIntCol<'a> {
    tile: PreparedPrimitiveTile<'a>,
    mask: u64,
    bit_offset: u8,
    null_bit: Option<u8>,
    total_bits: u16,
    single_col_null_side: bool,
}

/// Hoisted per-tile fixed-key access strategy.
enum FixedTileAccess<'a> {
    None,
    SinglePrim(SinglePrimIntCol<'a>),
    Scratch {
        total_bits: u16,
        single_col_null_side: bool,
    },
}

/// Hoisted per-tile string-key access strategy.
enum StrTileAccess<'a> {
    None,
    Dict {
        tile: PreparedDictCodeTile<'a>,
        fps: Option<&'a [[u64; 2]]>,
        part_id: u32,
        rep_slot: usize,
        rep_off: usize,
    },
    Arrow {
        arr: &'a dyn Array,
        offset: usize,
        ancestor_valid: &'a [bool],
        rep_slot: usize,
        rep_off: usize,
    },
}

/// Combined hoisted fixed and string accessors for one tile.
struct TileKeyAccess<'a> {
    fixed: FixedTileAccess<'a>,
    str_access: StrTileAccess<'a>,
}

/// Decoded per-row fixed-key registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FixedKeyRow {
    /// Low packed key word.
    lo: u64,
    /// High packed key word, `0` for a narrow (at most 64-bit) schema.
    hi: u64,
    /// Whether the row's fixed key is valid.
    valid: bool,
}

impl FixedKeyRow {
    /// Splits a packed `scratch_fixed` key, keeping its high word only for a `wide` (over 64-bit)
    /// schema, so stale bits above a narrow key never split a run.
    #[inline]
    fn unpack(packed: u128, wide: bool, valid: bool) -> Self {
        Self {
            lo: u64::try_from(packed & u128::from(u64::MAX)).unwrap_or(0),
            hi: if wide {
                u64::try_from(packed >> 64).unwrap_or(0)
            } else {
                0
            },
            valid,
        }
    }
}

/// Decoded per-row string-key state.
enum StrKeyRow<'a> {
    None,
    Null {
        rep_off: usize,
    },
    Dict {
        fp: [u64; 2],
        part_id: u32,
        code: u32,
        rep_slot: usize,
        rep_off: usize,
    },
    Arrow {
        fp: [u64; 2],
        bytes: &'a [u8],
        rep_slot: usize,
        rep_off: usize,
    },
}

/// Pushes one decoded 1,024-row tile directly into the carry buffer and `T1`
/// using register-resident key comparisons and in-place carry folding.
///
/// # Errors
/// Returns [`DataFusionError`] on type mismatch, overflow, dictionary lookup
/// failure, or `T1` flush failure.
pub(super) fn push_decoded_tile_fast(
    plan: &EngineAggPlan,
    aggs: &[AggKind],
    tile_cols: &[TileCol<'_>],
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    ctx: &mut ExecutionCtx,
    mut sink: TileSink<'_, '_>,
) -> DataFusionResult<()> {
    const DUMMY_AGG_OP: PreparedAggOp<'static> = PreparedAggOp::CountStar {
        off: 0,
        slot_idx: 0,
    };
    if tile_len == 0 {
        return Ok(());
    }
    if plan.str_proj_col.is_none()
        && let [AggKind::CountStar] = aggs
        && let Some(schema) = plan.fixed_schema()
        && schema.cols.len() == 1
        && schema.total_bits <= 64
        && is_plain_int_key_type(&schema.cols[0].data_type)
        && let TileCol::Primitive(tile) = &tile_cols[schema.cols[0].proj_col]
    {
        return push_single_int_count_star_tile(plan, schema, *tile, tile_len, bufs, &mut sink);
    }
    if let [AggKind::CountStar] = aggs
        && let Some(str_col) = plan.str_proj_col
        && let TileCol::Dict {
            tile,
            lane,
            part_id,
        } = tile_cols[str_col]
        && let Some(rep_slot) = plan.str_rep_slot_idx
        && let Some(schema) = plan.fixed_schema()
        && (1..=2).contains(&schema.cols.len())
        && schema
            .cols
            .iter()
            .all(|c| is_plain_int_key_type(&c.data_type))
        && let Some(wide) =
            dict_count_stack_layout(&plan.record, schema, plan.agg_slot_indices[0], rep_slot)
    {
        prepare_fixed_tile_fast(schema, tile_cols, tile_len, bufs, ctx)?;
        let t = DictCountTile {
            codes: tile,
            fps: lane.binding().fingerprints_slice(),
            part_id,
            wide,
        };
        return if wide {
            push_fixed_dict_count_tile(&t, tile_len, bufs, &mut sink, DictCountRun::wide)
        } else {
            push_fixed_dict_count_tile(&t, tile_len, bufs, &mut sink, DictCountRun::narrow)
        };
    }
    let keys = TileKeyAccess {
        fixed: prepare_fixed_access(plan, tile_cols, tile_len, bufs, ctx)?,
        str_access: prepare_str_access(plan, tile_cols)?,
    };
    let mut agg_ops: Vec<PreparedAggOp<'_>> = std::mem::take(&mut bufs.agg_ops);
    agg_ops.resize(aggs.len(), DUMMY_AGG_OP);
    prepare_agg_ops(plan, aggs, tile_cols, &mut agg_ops);
    let inputs = TileInputs {
        plan,
        tile_cols,
        agg_ops: &agg_ops,
        tile_len,
    };
    let res = if !matches!(keys.str_access, StrTileAccess::None) {
        push_general_tile_rows(&inputs, &keys, bufs, &mut sink)
    } else if !bufs.short_runs {
        push_tile_runs(&inputs, &keys.fixed, bufs, &mut sink)
    } else {
        let pushed_before = bufs.hashes;
        let res = push_general_tile_rows(&inputs, &keys, bufs, &mut sink);
        bufs.short_runs = (bufs.hashes - pushed_before) * 2 > tile_len;
        res
    };
    bufs.agg_ops = recycle_vec(agg_ops);
    res
}

/// Collapses consecutive equal fixed keys of a string-free tile into runs and
/// folds each run's aggregates over typed slices in one pass, recording
/// whether the runs were too short to pay for collapsing the next tile.
///
/// # Errors
/// Returns [`DataFusionError`] on aggregate extraction or `T1` push failure.
fn push_tile_runs(
    inputs: &TileInputs<'_>,
    fixed: &FixedTileAccess<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let (mut start, mut runs) = (0_usize, 0_usize);
    while start < inputs.tile_len {
        let key = read_fixed_row(fixed, bufs, start);
        let mut end = start + 1;
        while end < inputs.tile_len && read_fixed_row(fixed, bufs, end) == key {
            end += 1;
        }
        runs += 1;
        if bufs.carry_open && fixed_key_matches(fixed, &bufs.carry_key, key) {
            fold_aggs_range(inputs, start..end, &mut bufs.carry_rec)?;
        } else {
            if bufs.carry_open {
                sink.t1.push(&bufs.carry_rec, sink.store)?;
                bufs.hashes += 1;
            }
            open_carry_row(inputs, fixed, start, key, StrKeyRow::None, bufs)?;
            fold_aggs_range(inputs, start + 1..end, &mut bufs.carry_rec)?;
        }
        start = end;
    }
    bufs.short_runs = runs * 2 > inputs.tile_len;
    Ok(())
}

/// Hoisted per-tile inputs of [`push_fixed_dict_count_tile`].
struct DictCountTile<'a> {
    /// Prepared dictionary codes of the tile's string column.
    codes: PreparedDictCodeTile<'a>,
    /// Per-dictionary-entry string fingerprints, when precomputed.
    fps: Option<&'a [[u64; 2]]>,
    /// Dictionary part the codes index into.
    part_id: u32,
    /// Whether packed fixed keys span two words, selecting the eight-word record.
    wide: bool,
}

/// Returns `Some(wide)` when `desc` is the stack-built `[COUNT(*)]` dictionary record
/// `[fixed key, fp_lo, fp_hi, str_null, count, rep, validity]` over a one-word (`false`) or
/// two-word (`true`) fixed key, `COUNT(*)` slot `count` being the sentinel slot 0 and `MinCode`
/// slot `rep` slot 1, and `None` for any other layout, which takes the general row path.
fn dict_count_stack_layout(
    desc: &RecordDesc,
    schema: &FixedKeySchema,
    count: usize,
    rep: usize,
) -> Option<bool> {
    let wide = schema.total_bits > 64;
    let kw = 4 + usize::from(wide);
    let slots = desc.slots.iter().map(|s| (s.kind, s.offset, s.words));
    let stack = !schema.single_col_null_side
        && (count, rep, desc.key_words, desc.sentinel) == (0, 1, kw, kw)
        && slots.eq([(SlotKind::Count, kw, 1), (SlotKind::MinCode, kw + 1, 1)])
        && (desc.implicit_count, desc.validity, desc.words()) == (false, Some(kw + 2), kw + 3);
    stack.then_some(wide)
}

/// Register-resident open run of [`push_fixed_dict_count_tile`].
#[derive(Clone, Copy, Debug)]
struct DictCountRun {
    /// Fixed key of the open run.
    fixed: FixedKeyRow,
    /// Whether the run's string key is `NULL`.
    null: bool,
    /// String fingerprint, `[0, 0]` when `null`.
    fp: [u64; 2],
    /// Last raw `(part, code)` dictionary source folded into the run.
    src: Option<(u32, u32)>,
    /// Minimum representative word seen in the run.
    rep: u64,
    /// Rows folded into the run.
    count: u64,
}

/// Register load, opening, and stack record construction of the open dictionary count run.
impl DictCountRun {
    /// Loads the open carry record any tile path left in a stack layout ending
    /// `[count, rep, validity]`.
    ///
    /// # Panics
    /// Panics if `bufs.carry_rec` is shorter than three words.
    #[inline]
    fn load(bufs: &TileIngestBuffers) -> Self {
        let (k, n) = (&bufs.carry_key, bufs.carry_rec.len());
        Self {
            fixed: FixedKeyRow {
                lo: k.fixed_lo,
                hi: k.fixed_hi,
                valid: k.fixed_valid,
            },
            null: k.str_null,
            fp: k.str_fp,
            src: k.str_dict_src,
            rep: bufs.carry_rec[n - 2],
            count: bufs.carry_rec[n - 3],
        }
    }

    /// Opens a one-row run on `fixed` and raw source `src` (`None` is `NULL`) with fingerprint `fp`.
    #[inline]
    fn open(fixed: FixedKeyRow, src: Option<(u32, u32)>, fp: [u64; 2]) -> Self {
        Self {
            fixed,
            null: src.is_none(),
            fp,
            src,
            rep: src.map_or(MINCODE_NONE, |(p, c)| CodeRepresentative::new(p, c).word()),
            count: 1,
        }
    }

    /// Words after the fixed key of a stack record: `[fp_lo, fp_hi, str_null, count, rep,
    /// validity]`, validity marking `COUNT(*)` always and the representative unless `NULL`.
    #[inline]
    fn tail(&self) -> [u64; 6] {
        let (fp, null) = (self.fp, u64::from(self.null));
        let valid = 1 | ((null ^ 1) << 1);
        [fp[0], fp[1], null, self.count, self.rep, valid]
    }

    /// Seven-word record of the run over a one-word fixed key.
    #[inline]
    fn narrow(&self) -> [u64; 7] {
        let [fp0, fp1, null, count, rep, valid] = self.tail();
        [self.fixed.lo, fp0, fp1, null, count, rep, valid]
    }

    /// Eight-word record of the run over a two-word fixed key.
    #[inline]
    fn wide(&self) -> [u64; 8] {
        let ([fp0, fp1, null, count, rep, valid], k) = (self.tail(), self.fixed);
        [k.lo, k.hi, fp0, fp1, null, count, rep, valid]
    }
}

/// Folds the rows of `t` keyed by packed `keys` into the open `run`, passing every run a row
/// closes to `close`, and returns the run still open at the tile end.
///
/// A row continues the run when its fixed key matches and its raw `(part, code)` equals the run's
/// last source; otherwise its fingerprint is resolved and compared, so equal strings under other
/// codes or dictionaries still join the run and lower its representative.
///
/// # Errors
/// Returns [`DataFusionError`] when a code has no fingerprint or `close` fails.
///
/// # Panics
/// Panics if `keys` holds more rows than `t.codes`.
#[inline]
fn fold_dict_count_rows(
    t: &DictCountTile<'_>,
    keys: &[u128],
    mut run: Option<DictCountRun>,
    mut close: impl FnMut(&DictCountRun) -> DataFusionResult<()>,
) -> DataFusionResult<Option<DictCountRun>> {
    for (r, &packed) in keys.iter().enumerate() {
        let fixed = FixedKeyRow::unpack(packed, t.wide, true);
        let valid = tile_row_valid(t.codes.validity, r);
        let src = valid.then(|| (t.part_id, t.codes.codes[r]));
        if let Some(open) = run.as_mut()
            && open.fixed == fixed
            && ((valid && open.src == src) || (!valid && open.null))
        {
            open.count += 1;
            continue;
        }
        let fp = match src {
            Some((_, code)) => dict_fingerprint_at(t.fps, code)?,
            None => [0, 0],
        };
        if let Some(open) = run.as_mut()
            && let Some((part, code)) = src
            && open.fixed == fixed
            && !open.null
            && open.fp == fp
        {
            open.rep = open.rep.min(CodeRepresentative::new(part, code).word());
            open.src = src;
            open.count += 1;
            continue;
        }
        if let Some(open) = &run {
            close(open)?;
        }
        run = Some(DictCountRun::open(fixed, src, fp));
    }
    Ok(run)
}

/// Folds one `[COUNT(*)]` tile keyed by one or two fixed integer columns plus one prepared
/// dictionary string, pushing each closed run to `T1` as its stack `record` and publishing only
/// the run still open at the tile end as the carry. Every tile collapses, since each extra `T1`
/// record costs owner hashing, probing, and merging.
///
/// # Errors
/// Returns [`DataFusionError`] when a code has no fingerprint or `T1` push fails.
///
/// # Panics
/// Panics if `tile_len` exceeds `bufs.scratch_fixed` or `t.codes`, or `RW` is not the carry width.
fn push_fixed_dict_count_tile<const RW: usize>(
    t: &DictCountTile<'_>,
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
    record: impl Fn(&DictCountRun) -> [u64; RW],
) -> DataFusionResult<()> {
    let run = bufs.carry_open.then(|| DictCountRun::load(bufs));
    let mut closed = 0;
    let open = fold_dict_count_rows(t, &bufs.scratch_fixed[..tile_len], run, |run| {
        closed += 1;
        sink.t1.push(&record(run), sink.store)
    })?;
    bufs.hashes += closed;
    if let Some(open) = open {
        bufs.carry_rec.copy_from_slice(&record(&open));
        bufs.carry_key = CarryKey {
            fixed_lo: open.fixed.lo,
            fixed_hi: open.fixed.hi,
            fixed_valid: open.fixed.valid,
            str_fp: open.fp,
            str_null: open.null,
            str_dict_src: open.src,
        };
        bufs.carry_open = true;
    }
    Ok(())
}

/// Fast specialized loop for single-column plain-integer keys with `[COUNT(*)]`.
///
/// # Errors
/// Returns [`DataFusionError`] when a `T1` push fails.
fn push_single_int_count_star_tile(
    plan: &EngineAggPlan,
    schema: &FixedKeySchema,
    tile: PreparedPrimitiveTile<'_>,
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let col = &schema.cols[0];
    let mask = fixed_col_bit_mask(col.bit_width);
    let bit_offset = col.bit_offset;
    let nb = col.null_bit.map_or(0_u64, |b| 1_u64 << b);
    let cfg = (plan, mask, bit_offset, nb, schema.single_col_null_side);
    with_key_slice!(tile, tile_len, push_prim_count_slice(cfg, bufs, sink))
}

/// Zeroes `words` via direct register stores for `1..=8`-word carry records,
/// avoiding dynamic `memset` calls on every new group run.
#[inline]
fn zero_carry_words(words: &mut [u64]) {
    match words.len() {
        0 => {}
        1 => words.copy_from_slice(&[0; 1]),
        2 => words.copy_from_slice(&[0; 2]),
        3 => words.copy_from_slice(&[0; 3]),
        4 => words.copy_from_slice(&[0; 4]),
        5 => words.copy_from_slice(&[0; 5]),
        6 => words.copy_from_slice(&[0; 6]),
        7 => words.copy_from_slice(&[0; 7]),
        8 => words.copy_from_slice(&[0; 8]),
        _ => words.fill(0),
    }
}

/// Folds contiguous runs from a typed primitive slice directly into `carry_rec`.
///
/// # Errors
/// Returns [`DataFusionError`] when a `T1` push fails.
fn push_prim_count_slice<T: Copy>(
    values: &[T],
    validity: TileValidity<'_>,
    to_u64: impl Fn(T) -> u64,
    cfg: (&EngineAggPlan, u64, u8, u64, bool),
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let (plan, mask, bit_offset, nb, single_null) = cfg;
    let desc = &plan.record;
    let sentinel = desc.sentinel;
    for (r, &raw_val) in values.iter().enumerate() {
        let valid = tile_row_valid(validity, r);
        let lo = if valid {
            ((to_u64(raw_val) & mask) << bit_offset) | nb
        } else {
            0
        };
        let key_valid = !single_null || valid;
        if bufs.carry_open
            && bufs.carry_key.fixed_lo == lo
            && bufs.carry_key.fixed_valid == key_valid
        {
            bufs.carry_rec[sentinel] = bufs.carry_rec[sentinel].wrapping_add(1);
            continue;
        }
        if bufs.carry_open {
            sink.t1.push(&bufs.carry_rec, sink.store)?;
            bufs.hashes += 1;
        }
        zero_carry_words(&mut bufs.carry_rec);
        bufs.carry_rec[0] = lo;
        if single_null {
            bufs.carry_rec[1] = u64::from(!valid);
        }
        bufs.carry_rec[sentinel] = 1;
        set_record_valid(desc, &mut bufs.carry_rec, 0);
        bufs.carry_key.fixed_lo = lo;
        bufs.carry_key.fixed_valid = key_valid;
        bufs.carry_open = true;
    }
    Ok(())
}

/// Prepares fixed-key access for one tile (either direct single-prim or scratch).
fn prepare_fixed_access<'a>(
    plan: &EngineAggPlan,
    tile_cols: &[TileCol<'a>],
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<FixedTileAccess<'a>> {
    let Some(schema) = plan.fixed_schema() else {
        return Ok(FixedTileAccess::None);
    };
    if schema.cols.len() == 1 && is_plain_int_key_type(&schema.cols[0].data_type) {
        let col = &schema.cols[0];
        if let TileCol::Primitive(tile) = &tile_cols[col.proj_col] {
            return Ok(FixedTileAccess::SinglePrim(SinglePrimIntCol {
                tile: *tile,
                mask: fixed_col_bit_mask(col.bit_width),
                bit_offset: col.bit_offset,
                null_bit: col.null_bit,
                total_bits: schema.total_bits,
                single_col_null_side: schema.single_col_null_side,
            }));
        }
    }
    prepare_fixed_tile_fast(schema, tile_cols, tile_len, bufs, ctx)?;
    Ok(FixedTileAccess::Scratch {
        total_bits: schema.total_bits,
        single_col_null_side: schema.single_col_null_side,
    })
}

/// Hoists dictionary fingerprint slice and column metadata for one tile.
fn prepare_str_access<'a>(
    plan: &EngineAggPlan,
    tile_cols: &[TileCol<'a>],
) -> DataFusionResult<StrTileAccess<'a>> {
    let Some(str_col_idx) = plan.str_proj_col else {
        return Ok(StrTileAccess::None);
    };
    let rep_slot = plan.str_rep_slot_idx.ok_or_else(|| {
        DataFusionError::Internal("missing MinCode rep slot for string key".to_owned())
    })?;
    let rep_off = plan.record.slots[rep_slot].offset;
    match &tile_cols[str_col_idx] {
        TileCol::Dict {
            tile,
            lane,
            part_id,
        } => Ok(StrTileAccess::Dict {
            tile: *tile,
            fps: lane.binding().fingerprints_slice(),
            part_id: *part_id,
            rep_slot,
            rep_off,
        }),
        TileCol::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => Ok(StrTileAccess::Arrow {
            arr: *arr,
            offset: *offset,
            ancestor_valid,
            rep_slot,
            rep_off,
        }),
        TileCol::Primitive(_) | TileCol::RunEnd { .. } | TileCol::Constant { .. } => Err(
            DataFusionError::Execution("unexpected numeric lane for string key".to_owned()),
        ),
    }
}

/// Processes all rows of a general tile one row at a time using register-level
/// key checks; a dictionary row whose `(part_id, code)` already established
/// the open key skips fingerprint resolution.
fn push_general_tile_rows(
    inputs: &TileInputs<'_>,
    keys: &TileKeyAccess<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    for r in 0..inputs.tile_len {
        let f_row = read_fixed_row(&keys.fixed, bufs, r);
        let s_row = read_str_row(inputs.plan, &keys.str_access, r, bufs)?;
        if bufs.carry_open && carry_matches(&keys.fixed, &bufs.carry_key, f_row, &s_row) {
            if let StrKeyRow::Dict {
                part_id,
                code,
                rep_slot,
                rep_off,
                ..
            } = s_row
                && bufs.carry_key.str_dict_src != Some((part_id, code))
            {
                update_min_dict_rep(
                    &inputs.plan.record,
                    &mut bufs.carry_rec,
                    rep_slot,
                    rep_off,
                    part_id,
                    code,
                );
                bufs.carry_key.str_dict_src = Some((part_id, code));
            }
            fold_aggs_range(inputs, r..r + 1, &mut bufs.carry_rec)?;
            continue;
        }
        if bufs.carry_open {
            sink.t1.push(&bufs.carry_rec, sink.store)?;
            bufs.hashes += 1;
        }
        open_carry_row(inputs, &keys.fixed, r, f_row, s_row, bufs)?;
    }
    Ok(())
}

/// Extracts register-resident fixed key bits for tile row `r`.
#[inline]
fn read_fixed_row(fixed: &FixedTileAccess<'_>, bufs: &TileIngestBuffers, r: usize) -> FixedKeyRow {
    match fixed {
        FixedTileAccess::None => FixedKeyRow {
            lo: 0,
            hi: 0,
            valid: true,
        },
        FixedTileAccess::SinglePrim(sp) => match prim_tile_u64(&sp.tile, r) {
            Some(raw) => {
                let nb = sp.null_bit.map_or(0_u128, |b| 1_u128 << b);
                let packed = (u128::from(raw & sp.mask) << sp.bit_offset) | nb;
                FixedKeyRow {
                    lo: u64::try_from(packed & u128::from(u64::MAX)).unwrap_or(0),
                    hi: u64::try_from(packed >> 64).unwrap_or(0),
                    valid: true,
                }
            }
            None => FixedKeyRow {
                lo: 0,
                hi: 0,
                valid: !sp.single_col_null_side,
            },
        },
        FixedTileAccess::Scratch {
            total_bits,
            single_col_null_side,
        } => FixedKeyRow::unpack(
            bufs.scratch_fixed[r],
            *total_bits > 64,
            !single_col_null_side || bufs.scratch_valid[r] != 0,
        ),
    }
}

/// Extracts string key metadata/fingerprint for tile row `r`, reusing the
/// open key's fingerprint when `(part_id, code)` already resolved to it.
#[inline]
fn read_str_row<'a>(
    plan: &EngineAggPlan,
    str_access: &StrTileAccess<'a>,
    r: usize,
    bufs: &mut TileIngestBuffers,
) -> DataFusionResult<StrKeyRow<'a>> {
    match str_access {
        StrTileAccess::None => Ok(StrKeyRow::None),
        StrTileAccess::Dict {
            tile,
            fps,
            part_id,
            rep_slot,
            rep_off,
        } => {
            if !tile_row_valid(tile.validity, r) {
                return Ok(StrKeyRow::Null { rep_off: *rep_off });
            }
            let code = tile.codes[r];
            let fp = if bufs.carry_key.str_dict_src == Some((*part_id, code)) {
                bufs.carry_key.str_fp
            } else {
                dict_fingerprint_at(*fps, code)?
            };
            Ok(StrKeyRow::Dict {
                fp,
                part_id: *part_id,
                code,
                rep_slot: *rep_slot,
                rep_off: *rep_off,
            })
        }
        StrTileAccess::Arrow {
            arr,
            offset,
            ancestor_valid,
            rep_slot,
            rep_off,
        } => {
            let row = *offset + r;
            if !ancestor_valid[r] || !arr.is_valid(row) {
                return Ok(StrKeyRow::Null { rep_off: *rep_off });
            }
            bufs.fallback_rows += 1;
            let bytes = arrow_bytes_at(*arr, row)?;
            Ok(StrKeyRow::Arrow {
                fp: plan.fp_keys.fingerprint(bytes),
                bytes,
                rep_slot: *rep_slot,
                rep_off: *rep_off,
            })
        }
    }
}

/// Looks up one hoisted dictionary code fingerprint without extra binding dispatch.
#[inline]
fn dict_fingerprint_at(fps: Option<&[[u64; 2]]>, code: u32) -> DataFusionResult<[u64; 2]> {
    let idx = usize::try_from(code).unwrap_or(usize::MAX);
    fps.and_then(|slice| slice.get(idx).copied())
        .ok_or_else(|| DataFusionError::Execution(format!("dict code {code} fingerprint missing")))
}

/// Returns `true` when fixed key registers match `carry_key`.
#[inline]
const fn fixed_key_matches(
    fixed: &FixedTileAccess<'_>,
    carry_key: &CarryKey,
    row: FixedKeyRow,
) -> bool {
    match fixed {
        FixedTileAccess::None => true,
        FixedTileAccess::SinglePrim(_) | FixedTileAccess::Scratch { .. } => {
            carry_key.fixed_lo == row.lo
                && carry_key.fixed_hi == row.hi
                && carry_key.fixed_valid == row.valid
        }
    }
}

/// Returns `true` when full row key matches `carry_key` in registers.
#[inline]
fn carry_matches(
    fixed: &FixedTileAccess<'_>,
    carry_key: &CarryKey,
    f_row: FixedKeyRow,
    s_row: &StrKeyRow<'_>,
) -> bool {
    if !fixed_key_matches(fixed, carry_key, f_row) {
        return false;
    }
    match s_row {
        StrKeyRow::None => true,
        StrKeyRow::Null { .. } => carry_key.str_null,
        StrKeyRow::Dict { fp, .. } | StrKeyRow::Arrow { fp, .. } => {
            !carry_key.str_null && carry_key.str_fp == *fp
        }
    }
}

/// Updates the `MinCode` representative on a carry hit when a lower `CodeRepresentative` arrives.
#[inline]
fn update_min_dict_rep(
    desc: &RecordDesc,
    carry_rec: &mut [u64],
    rep_slot: usize,
    rep_off: usize,
    part_id: u32,
    code: u32,
) {
    let word = CodeRepresentative::new(part_id, code).word();
    if !record_valid(desc, carry_rec, rep_slot) || word < carry_rec[rep_off] {
        carry_rec[rep_off] = word;
        set_record_valid(desc, carry_rec, rep_slot);
    }
}

/// Opens a new `carry_rec` directly from registers and tile row `r`.
fn open_carry_row(
    inputs: &TileInputs<'_>,
    fixed: &FixedTileAccess<'_>,
    r: usize,
    f_row: FixedKeyRow,
    s_row: StrKeyRow<'_>,
    bufs: &mut TileIngestBuffers,
) -> DataFusionResult<()> {
    let plan = inputs.plan;
    zero_carry_words(&mut bufs.carry_rec);
    let mut kw = write_fixed_key_words(fixed, f_row, &mut bufs.carry_rec);
    write_str_key_words(plan, s_row, &mut kw, bufs)?;
    bufs.carry_key.fixed_lo = f_row.lo;
    bufs.carry_key.fixed_hi = f_row.hi;
    bufs.carry_key.fixed_valid = f_row.valid;
    if plan.record.implicit_count {
        bufs.carry_rec[plan.record.sentinel] = 1;
    }
    for op in inputs.agg_ops {
        encode_prepared_agg_op(inputs, op, r, &mut bufs.carry_rec)?;
    }
    bufs.carry_open = true;
    Ok(())
}

/// Resolves hoisted per-tile aggregate operations once per 1,024-row tile.
fn prepare_agg_ops<'a>(
    plan: &'a EngineAggPlan,
    aggs: &'a [AggKind],
    tile_cols: &[TileCol<'a>],
    out: &mut [PreparedAggOp<'a>],
) {
    let desc = &plan.record;
    for (agg_idx, agg) in aggs.iter().enumerate() {
        let slot_idx = plan.agg_slot_indices[agg_idx];
        let slot = &desc.slots[slot_idx];
        let off = slot.offset;
        out[agg_idx] = match agg {
            AggKind::CountStar => PreparedAggOp::CountStar { off, slot_idx },
            AggKind::Count { proj_col, .. } => {
                let col = tile_cols[*proj_col];
                let validity = match col {
                    TileCol::Primitive(tile) => tile_validity_of(&tile).into(),
                    TileCol::Dict { tile, .. } => tile.validity.into(),
                    TileCol::RunEnd { valid, .. } => PreparedColValidity::Mask(valid),
                    _ => PreparedColValidity::Tile(col),
                };
                PreparedAggOp::CountValid {
                    validity,
                    off,
                    slot_idx,
                }
            }
            AggKind::Sum {
                proj_col,
                input_type,
                output_type,
                ..
            } => match slot.kind {
                SlotKind::SumI64 => PreparedAggOp::SumI64 {
                    src: open_prim_num_tile(tile_cols[*proj_col], input_type, output_type),
                    off,
                    slot_idx,
                },
                SlotKind::SumU64 => PreparedAggOp::SumU64 {
                    src: open_prim_num_tile(tile_cols[*proj_col], input_type, output_type),
                    mask: unsigned_input_mask(input_type),
                    off,
                    slot_idx,
                },
                _ => PreparedAggOp::Fallback { agg, off, slot_idx },
            },
            AggKind::Min {
                proj_col,
                data_type,
                ..
            }
            | AggKind::Max {
                proj_col,
                data_type,
                ..
            } if matches!(
                slot.kind,
                SlotKind::MinI64 | SlotKind::MaxI64 | SlotKind::MinU64 | SlotKind::MaxU64
            ) =>
            {
                PreparedAggOp::ExtremumInt {
                    src: open_prim_num_tile(tile_cols[*proj_col], data_type, data_type),
                    unsigned: matches!(slot.kind, SlotKind::MinU64 | SlotKind::MaxU64),
                    mask: unsigned_input_mask(data_type),
                    kind: slot.kind,
                    off,
                    slot_idx,
                }
            }
            AggKind::Avg {
                proj_col,
                input_type,
                ..
            } if matches!(slot.kind, SlotKind::AvgF64) => PreparedAggOp::AvgF64 {
                src: open_prim_num_tile(tile_cols[*proj_col], input_type, input_type),
                signed: !matches!(
                    input_type,
                    DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
                ),
                off,
                slot_idx,
            },
            _ => PreparedAggOp::Fallback { agg, off, slot_idx },
        };
    }
}

#[inline]
fn tile_validity_of<'a>(tile: &PreparedPrimitiveTile<'a>) -> TileValidity<'a> {
    match tile {
        PreparedPrimitiveTile::I8(t) => t.validity,
        PreparedPrimitiveTile::I16(t) => t.validity,
        PreparedPrimitiveTile::I32(t) => t.validity,
        PreparedPrimitiveTile::I64(t) => t.validity,
        PreparedPrimitiveTile::U8(t) => t.validity,
        PreparedPrimitiveTile::U16(t) => t.validity,
        PreparedPrimitiveTile::U32(t) => t.validity,
        PreparedPrimitiveTile::U64(t) => t.validity,
    }
}

#[inline]
fn open_prim_num_tile<'a>(
    col: TileCol<'a>,
    in_dt: &'a DataType,
    out_dt: &'a DataType,
) -> PrimNumTile<'a> {
    if let TileCol::Primitive(tile) = col {
        return match tile {
            PreparedPrimitiveTile::I8(t) => PrimNumTile::I8(t.values, t.validity),
            PreparedPrimitiveTile::I16(t) => PrimNumTile::I16(t.values, t.validity),
            PreparedPrimitiveTile::I32(t) => PrimNumTile::I32(t.values, t.validity),
            PreparedPrimitiveTile::I64(t) => PrimNumTile::I64(t.values, t.validity),
            PreparedPrimitiveTile::U8(t) => PrimNumTile::U8(t.values, t.validity),
            PreparedPrimitiveTile::U16(t) => PrimNumTile::U16(t.values, t.validity),
            PreparedPrimitiveTile::U32(t) => PrimNumTile::U32(t.values, t.validity),
            PreparedPrimitiveTile::U64(t) => PrimNumTile::U64(t.values, t.validity),
        };
    }
    if let TileCol::RunEnd { bits, valid, ptype } = col {
        return PrimNumTile::RunEnd { bits, valid, ptype };
    }
    PrimNumTile::Fallback { col, in_dt, out_dt }
}

#[inline]
const fn unsigned_input_mask(in_dt: &DataType) -> u64 {
    match in_dt {
        DataType::UInt8 => 0xff,
        DataType::UInt16 => 0xffff,
        DataType::UInt32 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

impl PrimNumTile<'_> {
    /// Visits the engine slot bits of every valid row in `rows`, binding the typed slice once:
    /// sign-extended when `unsigned_mask` is `None`, otherwise masked to the unsigned input width.
    ///
    /// # Errors
    /// Returns [`DataFusionError`] when a fallback column's array type does
    /// not match its declared input type.
    #[inline]
    fn visit_bits(
        &self,
        rows: Range<usize>,
        unsigned_mask: Option<u64>,
        mut f: impl FnMut(u64),
    ) -> DataFusionResult<()> {
        let mask = unsigned_mask.unwrap_or(u64::MAX);
        let signed = |x: i64| x.cast_unsigned() & mask;
        match *self {
            Self::I8(v, val) => visit_valid(v, val, rows, |x| signed(x.into()), f),
            Self::I16(v, val) => visit_valid(v, val, rows, |x| signed(x.into()), f),
            Self::I32(v, val) => visit_valid(v, val, rows, |x| signed(x.into()), f),
            Self::I64(v, val) => visit_valid(v, val, rows, signed, f),
            Self::U8(v, val) => visit_valid(v, val, rows, |x| u64::from(x) & mask, f),
            Self::U16(v, val) => visit_valid(v, val, rows, |x| u64::from(x) & mask, f),
            Self::U32(v, val) => visit_valid(v, val, rows, |x| u64::from(x) & mask, f),
            Self::U64(v, val) => visit_valid(
                v,
                val,
                rows,
                |x| {
                    unsigned_mask
                        .map_or_else(|| i64::try_from(x).unwrap_or(0).cast_unsigned(), |m| x & m)
                },
                f,
            ),
            Self::RunEnd { bits, valid, .. } => {
                for r in rows.filter(|&r| valid[r]) {
                    f(bits[r] & mask);
                }
            }
            Self::Fallback { col, in_dt, out_dt } => {
                for r in rows {
                    if let Some(b) = extract_numeric_slot_bits(&col, r, in_dt, out_dt)? {
                        f(b);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Calls `f(conv(v))` for every valid value of `vals[rows]` without per-row type dispatch.
#[inline]
fn visit_valid<T: Copy>(
    vals: &[T],
    validity: TileValidity<'_>,
    rows: Range<usize>,
    conv: impl Fn(T) -> u64,
    mut f: impl FnMut(u64),
) {
    match validity {
        TileValidity::AllValid => vals[rows].iter().for_each(|&v| f(conv(v))),
        TileValidity::AllNull => {}
        TileValidity::Mask(m) => {
            for (&v, &ok) in vals[rows.clone()].iter().zip(&m[rows]) {
                if ok {
                    f(conv(v));
                }
            }
        }
    }
}

/// Encodes tile row `r` into the freshly zeroed carry record; value aggregates fold their single
/// row onto the zeroed slot, whose unset validity bit makes the fold take the row's value.
///
/// # Errors
/// Returns [`DataFusionError`] on aggregate extraction failure.
#[inline]
fn encode_prepared_agg_op(
    inputs: &TileInputs<'_>,
    op: &PreparedAggOp<'_>,
    r: usize,
    rec: &mut [u64],
) -> DataFusionResult<()> {
    let desc = &inputs.plan.record;
    match *op {
        PreparedAggOp::CountStar { off, slot_idx } => {
            rec[off] = 1;
            set_record_valid(desc, rec, slot_idx);
        }
        PreparedAggOp::CountValid {
            validity,
            off,
            slot_idx,
        } => {
            rec[off] = u64::from(validity.is_valid(r));
            set_record_valid(desc, rec, slot_idx);
        }
        _ => return fold_op_range(inputs, op, r..r + 1, rec),
    }
    Ok(())
}

/// Writes fixed-key words into `rec` and returns the ending word offset.
#[inline]
fn write_fixed_key_words(
    fixed: &FixedTileAccess<'_>,
    f_row: FixedKeyRow,
    rec: &mut [u64],
) -> usize {
    let (total_bits, single_col_null_side) = match fixed {
        FixedTileAccess::None => return 0,
        FixedTileAccess::SinglePrim(sp) => (sp.total_bits, sp.single_col_null_side),
        FixedTileAccess::Scratch {
            total_bits,
            single_col_null_side,
        } => (*total_bits, *single_col_null_side),
    };
    rec[0] = f_row.lo;
    let mut kw = if total_bits <= 64 {
        1
    } else {
        rec[1] = f_row.hi;
        2
    };
    if single_col_null_side {
        rec[kw] = u64::from(!f_row.valid);
        kw += 1;
    }
    kw
}

/// Writes string key words and updates `carry_key` string fields.
fn write_str_key_words(
    plan: &EngineAggPlan,
    s_row: StrKeyRow<'_>,
    kw: &mut usize,
    bufs: &mut TileIngestBuffers,
) -> DataFusionResult<()> {
    match s_row {
        StrKeyRow::None => {
            bufs.carry_key.str_null = false;
            bufs.carry_key.str_dict_src = None;
        }
        StrKeyRow::Null { rep_off } => {
            bufs.carry_rec[*kw] = 0;
            bufs.carry_rec[*kw + 1] = 0;
            bufs.carry_rec[*kw + 2] = 1;
            bufs.carry_rec[rep_off] = MINCODE_NONE;
            *kw += 3;
            bufs.carry_key.str_fp = [0, 0];
            bufs.carry_key.str_null = true;
            bufs.carry_key.str_dict_src = None;
        }
        StrKeyRow::Dict {
            fp,
            part_id,
            code,
            rep_slot,
            rep_off,
        } => {
            bufs.carry_rec[*kw] = fp[0];
            bufs.carry_rec[*kw + 1] = fp[1];
            bufs.carry_rec[*kw + 2] = 0;
            bufs.carry_rec[rep_off] = CodeRepresentative::new(part_id, code).word();
            set_record_valid(&plan.record, &mut bufs.carry_rec, rep_slot);
            *kw += 3;
            bufs.carry_key.str_fp = fp;
            bufs.carry_key.str_null = false;
            bufs.carry_key.str_dict_src = Some((part_id, code));
        }
        StrKeyRow::Arrow {
            fp,
            bytes,
            rep_slot,
            rep_off,
        } => {
            bufs.carry_rec[*kw] = fp[0];
            bufs.carry_rec[*kw + 1] = fp[1];
            bufs.carry_rec[*kw + 2] = 0;
            bufs.carry_rec[rep_off] = bufs
                .text_reg
                .intern_raw_bytes_admitted(bytes, &mut bufs.text_res)?;
            set_record_valid(&plan.record, &mut bufs.carry_rec, rep_slot);
            *kw += 3;
            bufs.carry_key.str_fp = fp;
            bufs.carry_key.str_null = false;
            bufs.carry_key.str_dict_src = None;
        }
    }
    Ok(())
}

/// Folds tile rows `rows` of every prepared aggregate into the open carry record.
///
/// # Errors
/// Returns [`DataFusionError`] on aggregate extraction failure.
fn fold_aggs_range(
    inputs: &TileInputs<'_>,
    rows: Range<usize>,
    carry_rec: &mut [u64],
) -> DataFusionResult<()> {
    if !rows.is_empty() {
        for op in inputs.agg_ops {
            fold_op_range(inputs, op, rows.clone(), carry_rec)?;
        }
    }
    Ok(())
}

/// Folds tile rows `rows` of one prepared aggregate into `rec`, binding typed
/// slices once and accumulating in local registers before one slot write.
///
/// # Errors
/// Returns [`DataFusionError`] on aggregate extraction failure.
fn fold_op_range(
    inputs: &TileInputs<'_>,
    op: &PreparedAggOp<'_>,
    rows: Range<usize>,
    rec: &mut [u64],
) -> DataFusionResult<()> {
    let desc = &inputs.plan.record;
    match *op {
        PreparedAggOp::CountStar { off, .. } => {
            rec[off] = rec[off].wrapping_add(rows.len() as u64);
        }
        PreparedAggOp::CountValid { validity, off, .. } => {
            rec[off] = rec[off].wrapping_add(validity.count(rows));
        }
        PreparedAggOp::SumI64 { src, off, slot_idx }
        | PreparedAggOp::SumU64 {
            src, off, slot_idx, ..
        } => {
            let mask = match *op {
                PreparedAggOp::SumU64 { mask, .. } => Some(mask),
                _ => None,
            };
            let (mut acc, mut any) = (rec[off], false);
            src.visit_bits(rows, mask, |v| {
                acc = acc.wrapping_add(v);
                any = true;
            })?;
            rec[off] = acc;
            if any {
                set_record_valid(desc, rec, slot_idx);
            }
        }
        PreparedAggOp::ExtremumInt {
            src,
            unsigned,
            mask,
            kind,
            off,
            slot_idx,
        } => {
            let (mut cur, mut valid) = (rec[off], record_valid(desc, rec, slot_idx));
            src.visit_bits(rows, unsigned.then_some(mask), |v| {
                let better = match kind {
                    SlotKind::MinI64 => v.cast_signed() < cur.cast_signed(),
                    SlotKind::MaxI64 => v.cast_signed() > cur.cast_signed(),
                    SlotKind::MinU64 => v < cur,
                    SlotKind::MaxU64 => v > cur,
                    _ => false,
                };
                if !valid || better {
                    cur = v;
                }
                valid = true;
            })?;
            rec[off] = cur;
            if valid {
                set_record_valid(desc, rec, slot_idx);
            }
        }
        PreparedAggOp::AvgF64 {
            src,
            signed,
            off,
            slot_idx,
        } => fold_avg_range(desc, src, signed, (off, slot_idx), rows, rec)?,
        PreparedAggOp::Fallback { agg, slot_idx, off } => {
            for r in rows {
                fold_fallback_agg_into_carry(inputs, agg, slot_idx, off, r, rec)?;
            }
        }
    }
    Ok(())
}

/// Folds `rows` of `src` into one `AvgF64` `[sum, count]` slot at `(off, slot_idx)` in local
/// `f64`/`u64` registers, preserving the per-row sequential `f64` addition order.
///
/// # Errors
/// Returns [`DataFusionError`] on fallback extraction failure.
#[inline]
fn fold_avg_range(
    desc: &RecordDesc,
    src: PrimNumTile<'_>,
    signed: bool,
    (off, slot_idx): (usize, usize),
    rows: Range<usize>,
    rec: &mut [u64],
) -> DataFusionResult<()> {
    let mut seen = record_valid(desc, rec, slot_idx);
    let (mut sum, mut n) = (f64::from_bits(rec[off]), rec[off + 1]);
    let mut add = |f: f64| {
        sum = if seen { sum + f } else { f };
        n = n.wrapping_add(1);
        seen = true;
    };
    match src {
        PrimNumTile::RunEnd { bits, valid, ptype } => {
            #[cfg(test)]
            TYPED_AVG_TILE_ROWS.fetch_add(rows.len(), AtomicOrdering::Relaxed);
            for r in rows.filter(|&r| valid[r]) {
                add(run_end_f64(bits[r], ptype));
            }
        }
        PrimNumTile::Fallback { col, in_dt, .. } => {
            for r in rows {
                if let Some(f) = extract_f64_value(&col, r, in_dt)? {
                    add(f);
                }
            }
        }
        typed if signed => {
            #[cfg(test)]
            TYPED_AVG_TILE_ROWS.fetch_add(rows.len(), AtomicOrdering::Relaxed);
            typed.visit_bits(rows, None, |v| add(v.cast_signed() as f64))?;
        }
        typed => {
            #[cfg(test)]
            TYPED_AVG_TILE_ROWS.fetch_add(rows.len(), AtomicOrdering::Relaxed);
            typed.visit_bits(rows, Some(u64::MAX), |v| add(v as f64))?;
        }
    }
    if seen {
        rec[off] = sum.to_bits();
        rec[off + 1] = n;
        set_record_valid(desc, rec, slot_idx);
    }
    Ok(())
}

/// Fallback per-row fold for float `SUM`/`AVG`/`MIN`/`MAX` aggregates.
fn fold_fallback_agg_into_carry(
    inputs: &TileInputs<'_>,
    agg: &AggKind,
    slot_idx: usize,
    off: usize,
    r: usize,
    carry_rec: &mut [u64],
) -> DataFusionResult<()> {
    let desc = &inputs.plan.record;
    match agg {
        AggKind::Sum {
            proj_col,
            input_type,
            output_type,
            ..
        } => {
            if let Some(val) =
                extract_numeric_slot_bits(&inputs.tile_cols[*proj_col], r, input_type, output_type)?
            {
                fold_sum_slot(desc, slot_idx, off, val, carry_rec)?;
            }
        }
        AggKind::Avg {
            proj_col,
            input_type,
            ..
        } => {
            if let Some(f) = extract_f64_value(&inputs.tile_cols[*proj_col], r, input_type)? {
                if record_valid(desc, carry_rec, slot_idx) {
                    carry_rec[off] = (f64::from_bits(carry_rec[off]) + f).to_bits();
                    carry_rec[off + 1] = carry_rec[off + 1].wrapping_add(1);
                } else {
                    carry_rec[off] = f.to_bits();
                    carry_rec[off + 1] = 1;
                    set_record_valid(desc, carry_rec, slot_idx);
                }
            }
        }
        AggKind::Min {
            proj_col,
            data_type,
            ..
        }
        | AggKind::Max {
            proj_col,
            data_type,
            ..
        } => {
            if let Some(val) =
                extract_numeric_slot_bits(&inputs.tile_cols[*proj_col], r, data_type, data_type)?
            {
                fold_extremum_slot(desc, slot_idx, off, val, carry_rec);
            }
        }
        AggKind::CountStar | AggKind::Count { .. } => {}
        AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
            return Err(DataFusionError::Internal(
                "MinBytes/MaxBytes not admitted on engine_exec".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Folds one `SUM` scalar value into `carry_rec[off]`.
#[inline]
fn fold_sum_slot(
    desc: &RecordDesc,
    slot_idx: usize,
    off: usize,
    val: u64,
    carry_rec: &mut [u64],
) -> DataFusionResult<()> {
    if desc.validity.is_some() && !record_valid(desc, carry_rec, slot_idx) {
        carry_rec[off] = val;
        set_record_valid(desc, carry_rec, slot_idx);
        return Ok(());
    }
    match desc.slots[slot_idx].kind {
        SlotKind::SumI64 => {
            let cur = carry_rec[off].cast_signed();
            let inc = val.cast_signed();
            carry_rec[off] = cur.wrapping_add(inc).cast_unsigned();
        }
        SlotKind::SumU64 => {
            carry_rec[off] = carry_rec[off].wrapping_add(val);
        }
        SlotKind::SumF64 => {
            let sum = float8_pl(f64::from_bits(carry_rec[off]), f64::from_bits(val))?;
            carry_rec[off] = sum.to_bits();
        }
        SlotKind::SumF32 => {
            let dv = f64_to_f32_checked(f64::from_bits(carry_rec[off]));
            let sv = f64_to_f32_checked(f64::from_bits(val));
            carry_rec[off] = f64::from(float4_pl(dv, sv)?).to_bits();
        }
        _ => {}
    }
    set_record_valid(desc, carry_rec, slot_idx);
    Ok(())
}

/// Folds one `MIN`/`MAX` scalar value into `carry_rec[off]`.
#[inline]
fn fold_extremum_slot(
    desc: &RecordDesc,
    slot_idx: usize,
    off: usize,
    val: u64,
    carry_rec: &mut [u64],
) {
    let d_valid = record_valid(desc, carry_rec, slot_idx);
    let take = if d_valid {
        match desc.slots[slot_idx].kind {
            SlotKind::MinI64 => val.cast_signed() < carry_rec[off].cast_signed(),
            SlotKind::MaxI64 => val.cast_signed() > carry_rec[off].cast_signed(),
            SlotKind::MinU64 | SlotKind::MinCode => val < carry_rec[off],
            SlotKind::MaxU64 | SlotKind::MaxCode => val > carry_rec[off],
            SlotKind::MinF64 => f64::from_bits(val)
                .total_cmp(&f64::from_bits(carry_rec[off]))
                .is_lt(),
            SlotKind::MaxF64 => f64::from_bits(val)
                .total_cmp(&f64::from_bits(carry_rec[off]))
                .is_gt(),
            _ => false,
        }
    } else {
        true
    };
    if take {
        carry_rec[off] = val;
    }
    set_record_valid(desc, carry_rec, slot_idx);
}

/// Narrows `f64` to `f32` preserving infinity and NaN without lossy casts.
#[inline]
fn f64_to_f32_checked(v: f64) -> f32 {
    v.to_f32().unwrap_or(if v.is_sign_negative() {
        f32::NEG_INFINITY
    } else {
        f32::INFINITY
    })
}

/// Packs one `FixedKeySchema` tile into `scratch_fixed`/`scratch_valid` using hoisted slices.
///
/// # Errors
/// Returns [`DataFusionError`] when an Arrow fallback key column fails to pack.
fn prepare_fixed_tile_fast(
    schema: &FixedKeySchema,
    tile_cols: &[TileCol<'_>],
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    bufs.scratch_fixed.clear();
    bufs.scratch_fixed.resize(tile_len, 0_u128);
    bufs.scratch_valid.clear();
    bufs.scratch_valid.resize(tile_len, 1_u8);
    for (col_idx, col) in schema.cols.iter().enumerate() {
        match &tile_cols[col.proj_col] {
            TileCol::Primitive(tile) if is_plain_int_key_type(&col.data_type) => {
                pack_prim_fixed_col(
                    *tile,
                    col,
                    schema.single_col_null_side,
                    tile_len,
                    &mut bufs.scratch_fixed,
                    &mut bufs.scratch_valid,
                );
            }
            TileCol::RunEnd { bits, valid, .. } if is_plain_int_key_type(&col.data_type) => {
                let mask = fixed_col_bit_mask(col.bit_width);
                let nb = col.null_bit.map_or(0_u128, |b| 1_u128 << b);
                for r in 0..tile_len {
                    if valid[r] {
                        bufs.scratch_fixed[r] |=
                            (u128::from(bits[r] & mask) << col.bit_offset) | nb;
                    } else if schema.single_col_null_side {
                        bufs.scratch_valid[r] = 0;
                    }
                }
            }
            TileCol::Constant {
                scalar,
                ancestor_valid,
            } if is_plain_int_key_type(&col.data_type) => {
                let mask = fixed_col_bit_mask(col.bit_width);
                let nb = col.null_bit.map_or(0_u128, |b| 1_u128 << b);
                let packed = constant_scalar_u64_opt(scalar, &col.data_type)
                    .map(|raw| (u128::from(raw & mask) << col.bit_offset) | nb);
                for (r, &av) in ancestor_valid[..tile_len].iter().enumerate() {
                    if !av || packed.is_none() {
                        if schema.single_col_null_side {
                            bufs.scratch_valid[r] = 0;
                        }
                    } else if let Some(word) = packed {
                        bufs.scratch_fixed[r] |= word;
                    }
                }
            }
            other => {
                let arr = tile_col_to_arrow(tile_cols, col.proj_col, tile_len);
                let null_side = schema.single_col_null_side;
                pack_arrow_fallback_col(arr, col, col_idx == 0, null_side, bufs, ctx)?;
                if let TileCol::Arrow { ancestor_valid, .. } = other {
                    apply_arrow_ancestor_valid(col, &ancestor_valid[..tile_len], null_side, bufs);
                }
            }
        }
    }
    Ok(())
}

/// Applies `ancestor_valid` masking after packing an Arrow fallback fixed column.
fn apply_arrow_ancestor_valid(
    col: &FixedKeyCol,
    ancestor_valid: &[bool],
    single_col_null_side: bool,
    bufs: &mut TileIngestBuffers,
) {
    let val_clear = !(u128::from(fixed_col_bit_mask(col.bit_width)) << col.bit_offset);
    for (r, &av) in ancestor_valid.iter().enumerate() {
        if !av {
            if single_col_null_side {
                bufs.scratch_valid[r] = 0;
                bufs.scratch_fixed[r] &= val_clear;
            } else if let Some(nb) = col.null_bit {
                bufs.scratch_fixed[r] &= !(1_u128 << nb) & val_clear;
            }
        }
    }
}

/// Dispatches once on `PreparedPrimitiveTile` and packs into `scratch_fixed`.
fn pack_prim_fixed_col(
    tile: PreparedPrimitiveTile<'_>,
    col: &FixedKeyCol,
    single_null: bool,
    tile_len: usize,
    scratch_fixed: &mut [u128],
    scratch_valid: &mut [u8],
) {
    let out = (scratch_fixed, scratch_valid);
    with_key_slice!(tile, tile_len, pack_prim_slice(col, single_null, out));
}

/// Packs one typed primitive slice into `scratch_fixed` without per-row match dispatch.
fn pack_prim_slice<T: Copy>(
    values: &[T],
    validity: TileValidity<'_>,
    to_u64: impl Fn(T) -> u64,
    col: &FixedKeyCol,
    single_null: bool,
    (scratch_fixed, scratch_valid): (&mut [u128], &mut [u8]),
) {
    let mask = fixed_col_bit_mask(col.bit_width);
    let nb = col.null_bit.map_or(0_u128, |b| 1_u128 << b);
    let bit_off = col.bit_offset;
    let n = values.len();
    match validity {
        TileValidity::AllValid => {
            for (dst, &raw) in scratch_fixed[..n].iter_mut().zip(values) {
                *dst |= (u128::from(to_u64(raw) & mask) << bit_off) | nb;
            }
        }
        TileValidity::AllNull => {
            if single_null {
                scratch_valid[..n].fill(0);
            }
        }
        TileValidity::Mask(m) => {
            for ((dst, v_dst), (&raw, &ok)) in scratch_fixed[..n]
                .iter_mut()
                .zip(&mut scratch_valid[..n])
                .zip(values.iter().zip(&m[..n]))
            {
                if ok {
                    *dst |= (u128::from(to_u64(raw) & mask) << bit_off) | nb;
                } else if single_null {
                    *v_dst = 0;
                }
            }
        }
    }
}

/// Packs one Arrow fallback fixed-key column slice into `scratch_fixed`/`scratch_valid`.
fn pack_arrow_fallback_col(
    arr: ArrayRef,
    col: &FixedKeyCol,
    is_first: bool,
    single_col_null_side: bool,
    bufs: &mut TileIngestBuffers,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    let tile_len = arr.len();
    let mut local_col = col.clone();
    local_col.proj_col = 0;
    let seg = DecodedSegment {
        len: tile_len,
        columns: vec![VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len: tile_len,
        }],
    };
    let valid_opt = single_col_null_side.then_some(&mut bufs.scratch_valid);
    let any_null = pack_fixed_col_into_u128(
        &seg,
        &local_col,
        PackColMode {
            is_first,
            canonicalize_floats: true,
        },
        &mut bufs.dict_cache,
        ctx,
        &mut bufs.scratch_fixed,
        valid_opt,
    )?;
    if single_col_null_side && !any_null {
        bufs.scratch_valid.resize(tile_len, 1_u8);
    }
    Ok(())
}

/// Decodes one `[rows.start..rows.end)` tile directly from cached `RunEnd`
/// `ends`/`values` into `buf`, intersecting `values_validity` and `ancestor_valid`.
pub(super) fn decode_run_end_tile(
    src: (&PrimitiveArray, &PrimitiveArray, &Mask, usize),
    rows: std::ops::Range<usize>,
    ancestor_valid: &[bool],
    buf: &mut DenseTileBuf,
) -> DataFusionResult<()> {
    let (ends, values, values_validity, span_offset) = src;
    let ptype = values.ptype();
    if ptype == PType::F16 {
        return Err(DataFusionError::Execution(
            "F16 RunEnd column unsupported".to_owned(),
        ));
    }
    let tile_len = rows.len();
    buf.try_ensure_bits()?;
    let bits_out = buf.bits.as_deref_mut().expect("bits initialized");
    buf.valid[..tile_len].fill(false);
    let mut pos = 0_usize;
    let mut err: Option<DataFusionError> = None;
    visit_run_ends(
        ends,
        span_offset + rows.start,
        tile_len,
        |run_idx, _row_start, run_len| {
            if err.is_some() {
                return;
            }
            let end = pos + run_len;
            if values_validity.value(run_idx) {
                match read_run_end_bits(values, run_idx) {
                    Ok(bits) => {
                        buf.valid[pos..end].fill(true);
                        bits_out[pos..end].fill(bits);
                    }
                    Err(e) => err = Some(e),
                }
            }
            pos = end;
        },
    );
    if let Some(e) = err {
        return Err(e);
    }
    for (v, &av) in buf.valid[..tile_len].iter_mut().zip(ancestor_valid) {
        *v &= av;
    }
    Ok(())
}

/// Reads one run's raw 64-bit value representation from `values`.
fn read_run_end_bits(values: &PrimitiveArray, run_idx: usize) -> DataFusionResult<u64> {
    Ok(match values.ptype() {
        PType::I8 => i64::from(values.as_slice::<i8>()[run_idx]).cast_unsigned(),
        PType::I16 => i64::from(values.as_slice::<i16>()[run_idx]).cast_unsigned(),
        PType::I32 => i64::from(values.as_slice::<i32>()[run_idx]).cast_unsigned(),
        PType::I64 => values.as_slice::<i64>()[run_idx].cast_unsigned(),
        PType::U8 => u64::from(values.as_slice::<u8>()[run_idx]),
        PType::U16 => u64::from(values.as_slice::<u16>()[run_idx]),
        PType::U32 => u64::from(values.as_slice::<u32>()[run_idx]),
        PType::U64 => values.as_slice::<u64>()[run_idx],
        PType::F32 => u64::from(values.as_slice::<f32>()[run_idx].to_bits()),
        PType::F64 => values.as_slice::<f64>()[run_idx].to_bits(),
        PType::F16 => {
            return Err(DataFusionError::Execution(
                "F16 RunEnd column unsupported".to_owned(),
            ));
        }
    })
}

/// Bitmask preserving `bit_width` low bits of a fixed key column.
const fn fixed_col_bit_mask(bit_width: u8) -> u64 {
    if bit_width >= 64 {
        u64::MAX
    } else {
        (1_u64 << bit_width) - 1
    }
}

/// Returns `true` when `dt` stores raw two's-complement/unsigned integer bits directly.
const fn is_plain_int_key_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Materializes projected tile column `proj_col` as a `tile_len`-row Arrow array.
fn tile_col_to_arrow(tile_cols: &[TileCol<'_>], proj_col: usize, tile_len: usize) -> ArrayRef {
    match &tile_cols[proj_col] {
        TileCol::Arrow { arr, offset, .. } => arr.slice(*offset, tile_len),
        TileCol::Primitive(tile) => Arc::new(UInt64Array::from_iter(
            (0..tile_len).map(|r| prim_tile_u64(tile, r)),
        )),
        TileCol::RunEnd { bits, valid, ptype } => {
            run_end_tile_to_arrow(bits, valid, *ptype, tile_len)
        }
        TileCol::Constant {
            scalar,
            ancestor_valid,
        } => constant_tile_to_arrow(scalar, ancestor_valid, tile_len),
        TileCol::Dict { tile, .. } => {
            Arc::new(UInt32Array::from_iter((0..tile_len).map(|r| {
                tile_row_valid(tile.validity, r).then(|| tile.codes[r])
            })))
        }
    }
}

/// Rebuilds one decoded `RunEnd` tile as an Arrow array typed by `ptype`.
fn run_end_tile_to_arrow(bits: &[u64], valid: &[bool], ptype: PType, tile_len: usize) -> ArrayRef {
    let rows = (0..tile_len).map(|r| valid[r].then_some(bits[r]));
    match ptype {
        PType::F32 => Arc::new(Float32Array::from_iter(rows.map(|b| {
            b.map(|b| f32::from_bits(u32::try_from(b & 0xffff_ffff).unwrap_or(0)))
        }))),
        PType::F64 => Arc::new(Float64Array::from_iter(rows.map(|b| b.map(f64::from_bits)))),
        PType::I8 | PType::I16 | PType::I32 | PType::I64 => {
            Arc::new(Int64Array::from_iter(rows.map(|b| b.map(u64::cast_signed))))
        }
        _ => Arc::new(UInt64Array::from_iter(rows)),
    }
}

/// Rebuilds one constant tile as an Arrow array, NULL where `ancestor_valid`
/// is unset or the scalar is NULL or non-primitive.
fn constant_tile_to_arrow(scalar: &Scalar, ancestor_valid: &[bool], tile_len: usize) -> ArrayRef {
    /// Yields `v` for each ancestor-valid row and NULL elsewhere.
    fn fill<'a, T: Copy + 'a>(
        anc: &'a [bool],
        v: Option<T>,
    ) -> impl Iterator<Item = Option<T>> + 'a {
        anc.iter().map(move |&av| v.filter(|_| av))
    }
    let anc = &ancestor_valid[..tile_len];
    let prim = (!scalar.is_null())
        .then(|| scalar.as_primitive_opt())
        .flatten();
    match prim.map(|p| (p.ptype(), p)) {
        Some((PType::F32, p)) => Arc::new(Float32Array::from_iter(fill(
            anc,
            p.as_::<f32>().or(Some(0.0)),
        ))),
        Some((PType::F64, p)) => Arc::new(Float64Array::from_iter(fill(
            anc,
            p.as_::<f64>().or(Some(0.0)),
        ))),
        Some((PType::I8 | PType::I16 | PType::I32 | PType::I64, p)) => {
            Arc::new(Int64Array::from_iter(fill(anc, p.as_::<i64>().or(Some(0)))))
        }
        p => Arc::new(UInt64Array::from_iter(fill(
            anc,
            p.and_then(|(_, p)| p.as_::<u64>()),
        ))),
    }
}

fn constant_scalar_u64_opt(scalar: &Scalar, in_dt: &DataType) -> Option<u64> {
    if scalar.is_null() {
        return None;
    }
    let p = scalar.as_primitive_opt()?;
    match in_dt {
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => p.as_::<u64>(),
        _ => p
            .as_::<i64>()
            .map(i64::cast_unsigned)
            .or_else(|| p.as_::<u64>()),
    }
}

fn constant_scalar_i64(scalar: &Scalar) -> DataFusionResult<i64> {
    scalar
        .as_primitive_opt()
        .and_then(|p| {
            p.as_::<i64>()
                .or_else(|| p.as_::<u64>().map(u64::cast_signed))
        })
        .ok_or_else(|| type_err("constant integer"))
}

fn constant_scalar_f64(scalar: &Scalar) -> DataFusionResult<f64> {
    let p = scalar
        .as_primitive_opt()
        .ok_or_else(|| type_err("constant float"))?;
    p.as_::<f64>()
        .or_else(|| p.as_::<u64>().map(|v| v as f64))
        .or_else(|| p.as_::<i64>().map(|v| v as f64))
        .ok_or_else(|| type_err("constant float"))
}

/// Extracts one numeric value encoded as engine slot `u64` bits (`None` when NULL).
///
/// # Errors
/// Returns [`DataFusionError`] if the underlying array type does not match `in_dt`.
pub(super) fn extract_numeric_slot_bits(
    col: &TileCol<'_>,
    r: usize,
    in_dt: &DataType,
    out_dt: &DataType,
) -> DataFusionResult<Option<u64>> {
    if !col.is_valid(r) {
        return Ok(None);
    }
    match out_dt {
        DataType::Float64 | DataType::Float32 => {
            Ok(extract_f64_value(col, r, in_dt)?.map(f64::to_bits))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let raw = match col {
                TileCol::Primitive(tile) => prim_tile_u64(tile, r).unwrap_or(0),
                TileCol::RunEnd { bits, .. } => bits[r],
                TileCol::Constant { scalar, .. } => constant_scalar_u64_opt(scalar, in_dt)
                    .ok_or_else(|| type_err("constant unsigned"))?,
                TileCol::Arrow { arr, offset, .. } => extract_arrow_u64(*arr, *offset + r, in_dt)?,
                TileCol::Dict { .. } => {
                    return Err(DataFusionError::Execution(
                        "unexpected Dict numeric agg".to_owned(),
                    ));
                }
            };
            let masked = match in_dt {
                DataType::UInt8 => raw & 0xff,
                DataType::UInt16 => raw & 0xffff,
                DataType::UInt32 => raw & 0xffff_ffff,
                _ => raw,
            };
            Ok(Some(masked))
        }
        _ => {
            let signed = match col {
                TileCol::Primitive(tile) => prim_tile_i64(tile, r).unwrap_or(0),
                TileCol::RunEnd { bits, .. } => bits[r].cast_signed(),
                TileCol::Constant { scalar, .. } => constant_scalar_i64(scalar)?,
                TileCol::Arrow { arr, offset, .. } => extract_arrow_i64(*arr, *offset + r, in_dt)?,
                TileCol::Dict { .. } => {
                    return Err(DataFusionError::Execution(
                        "unexpected Dict numeric agg".to_owned(),
                    ));
                }
            };
            Ok(Some(u64::from_ne_bytes(signed.to_ne_bytes())))
        }
    }
}

/// Extracts `f64` value for `AVG` / `SUM(Float)` / `MIN/MAX(Float)` (`None` when NULL).
///
/// # Errors
/// Returns [`DataFusionError`] if the underlying array type does not match `in_dt`.
pub(super) fn extract_f64_value(
    col: &TileCol<'_>,
    r: usize,
    in_dt: &DataType,
) -> DataFusionResult<Option<f64>> {
    if !col.is_valid(r) {
        return Ok(None);
    }
    let val = match col {
        TileCol::Primitive(tile) => match in_dt {
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                prim_tile_u64(tile, r).unwrap_or(0) as f64
            }
            _ => prim_tile_i64(tile, r).unwrap_or(0) as f64,
        },
        TileCol::RunEnd { bits, ptype, .. } => run_end_f64(bits[r], *ptype),
        TileCol::Constant { scalar, .. } => constant_scalar_f64(scalar)?,
        TileCol::Arrow { arr, offset, .. } => extract_arrow_f64(*arr, *offset + r, in_dt)?,
        TileCol::Dict { .. } => {
            return Err(DataFusionError::Execution(
                "unexpected Dict float agg".to_owned(),
            ));
        }
    };
    Ok(Some(val))
}

/// Converts one [`TileCol::RunEnd`] value's bits to `f64` according to `ptype`.
#[inline]
fn run_end_f64(bits: u64, ptype: PType) -> f64 {
    match ptype {
        PType::F32 => f64::from(f32::from_bits(
            u32::try_from(bits & 0xffff_ffff).unwrap_or(0),
        )),
        PType::F64 => f64::from_bits(bits),
        PType::U8 | PType::U16 | PType::U32 | PType::U64 => bits as f64,
        _ => bits.cast_signed() as f64,
    }
}

/// Downcasts `$arr` to `$ty` and reads `$row`, or returns a type error naming `$name`.
macro_rules! arrow_value {
    ($arr:expr, $ty:ty, $name:literal, $row:expr) => {
        $arr.as_any()
            .downcast_ref::<$ty>()
            .ok_or_else(|| type_err($name))?
            .value($row)
    };
}

/// Reads one signed (or widened unsigned/boolean/temporal) integer from `arr`.
///
/// # Errors
/// Returns [`DataFusionError`] when `dt` is unsupported or `arr` does not match it.
fn extract_arrow_i64(arr: &dyn Array, row: usize, dt: &DataType) -> DataFusionResult<i64> {
    Ok(match dt {
        DataType::Int8 => i64::from(arrow_value!(arr, Int8Array, "Int8", row)),
        DataType::Int16 => i64::from(arrow_value!(arr, Int16Array, "Int16", row)),
        DataType::Int32 => i64::from(arrow_value!(arr, Int32Array, "Int32", row)),
        DataType::Int64 => arrow_value!(arr, Int64Array, "Int64", row),
        DataType::UInt8 => i64::from(arrow_value!(arr, UInt8Array, "UInt8", row)),
        DataType::UInt16 => i64::from(arrow_value!(arr, UInt16Array, "UInt16", row)),
        DataType::UInt32 => i64::from(arrow_value!(arr, UInt32Array, "UInt32", row)),
        DataType::Date32 => i64::from(arrow_value!(arr, Date32Array, "Date32", row)),
        DataType::Date64 => arrow_value!(arr, Date64Array, "Date64", row),
        DataType::Timestamp(TimeUnit::Second, _) => {
            arrow_value!(arr, TimestampSecondArray, "TsSec", row)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            arrow_value!(arr, TimestampMillisecondArray, "TsMs", row)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            arrow_value!(arr, TimestampMicrosecondArray, "TsUs", row)
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            arrow_value!(arr, TimestampNanosecondArray, "TsNs", row)
        }
        DataType::Boolean => i64::from(arrow_value!(arr, BooleanArray, "Boolean", row)),
        _ => return Err(type_err("signed numeric")),
    })
}

/// Reads one unsigned integer from `arr`.
///
/// # Errors
/// Returns [`DataFusionError`] when `dt` is unsupported or `arr` does not match it.
fn extract_arrow_u64(arr: &dyn Array, row: usize, dt: &DataType) -> DataFusionResult<u64> {
    Ok(match dt {
        DataType::UInt8 => u64::from(arrow_value!(arr, UInt8Array, "UInt8", row)),
        DataType::UInt16 => u64::from(arrow_value!(arr, UInt16Array, "UInt16", row)),
        DataType::UInt32 => u64::from(arrow_value!(arr, UInt32Array, "UInt32", row)),
        DataType::UInt64 => arrow_value!(arr, UInt64Array, "UInt64", row),
        _ => return Err(type_err("unsigned numeric")),
    })
}

/// Reads one numeric value from `arr` widened to `f64`.
///
/// # Errors
/// Returns [`DataFusionError`] when `dt` is unsupported or `arr` does not match it.
fn extract_arrow_f64(arr: &dyn Array, row: usize, dt: &DataType) -> DataFusionResult<f64> {
    Ok(match dt {
        DataType::Float32 => f64::from(arrow_value!(arr, Float32Array, "Float32", row)),
        DataType::Float64 => arrow_value!(arr, Float64Array, "Float64", row),
        DataType::UInt64 => arrow_value!(arr, UInt64Array, "UInt64", row) as f64,
        _ => extract_arrow_i64(arr, row, dt)? as f64,
    })
}

fn arrow_bytes_at(arr: &dyn Array, row: usize) -> DataFusionResult<&[u8]> {
    let a = arr.as_any();
    if let Some(s) = a.downcast_ref::<arrow::array::StringArray>() {
        return Ok(s.value(row).as_bytes());
    }
    if let Some(s) = a.downcast_ref::<arrow::array::LargeStringArray>() {
        return Ok(s.value(row).as_bytes());
    }
    if let Some(s) = a.downcast_ref::<arrow::array::StringViewArray>() {
        return Ok(s.value(row).as_bytes());
    }
    if let Some(s) = a.downcast_ref::<arrow::array::BinaryArray>() {
        return Ok(s.value(row));
    }
    if let Some(s) = a.downcast_ref::<arrow::array::LargeBinaryArray>() {
        return Ok(s.value(row));
    }
    if let Some(s) = a.downcast_ref::<arrow::array::BinaryViewArray>() {
        return Ok(s.value(row));
    }
    Err(type_err("string/binary"))
}

fn type_err(expected: &str) -> DataFusionError {
    DataFusionError::Execution(format!("unexpected Arrow array for {expected}"))
}

/// Differential tests of the fixed-plus-dictionary `COUNT(*)` kernel.
#[cfg(test)]
mod tests {
    use super::super::ingest::t1_phase_tests::{
        DictTile, dict_count_differential, dict_count_plan,
    };
    use super::*;
    use arrow::array::{Int16Array, Int64Array};
    use std::collections::BTreeMap;

    /// Builds one tile keyed by one `dt` column from `(key, code)` rows.
    ///
    /// # Panics
    /// Panics if the keys do not cast to `dt`.
    fn single_key_tile(
        rows: &[(Option<i64>, Option<u32>)],
        dict: Vec<&'static str>,
        dt: &DataType,
    ) -> DictTile {
        let keys = Int64Array::from_iter(rows.iter().map(|r| r.0));
        let fixed = vec![arrow::compute::cast(&keys, dt).expect("cast")];
        let codes = rows.iter().map(|r| r.1).collect();
        DictTile { fixed, dict, codes }
    }
    /// The differential plans take the seven- or eight-word kernel, other layouts the general
    /// row path, and a code without a fingerprint fails the kernel.
    #[test]
    fn dict_count_kernel_takes_only_stack_layouts_and_rejects_unknown_codes() {
        let layout = |fixed: &[(usize, DataType, bool)], count| {
            let plan = dict_count_plan(fixed);
            let schema = plan.fixed_schema().expect("fixed");
            dict_count_stack_layout(&plan.record, schema, count, 1)
        };
        let (int64, int16) = ((0, DataType::Int64, false), (1, DataType::Int16, false));
        assert_eq!(layout(&[(0, DataType::Int32, true)], 0), Some(false));
        assert_eq!(layout(&[(0, DataType::Int64, true)], 0), Some(true));
        assert_eq!(layout(&[int64.clone(), int16], 0), Some(true));
        assert_eq!(layout(&[(0, DataType::Int32, true)], 1), None); // COUNT(*) is slot 0.
        let plan = dict_count_plan(&[int64]);
        let slots = [SlotKind::Count, SlotKind::MinCode];
        let implicit = RecordDesc::try_new(4, 4, &slots, None, true).expect("desc");
        let schema = plan.fixed_schema().expect("fixed");
        assert_eq!(dict_count_stack_layout(&implicit, schema, 0, 1), None);
        let t = DictCountTile {
            codes: PreparedDictCodeTile {
                codes: &[0, 1],
                validity: TileValidity::AllValid,
            },
            fps: Some(&[[1, 2]]),
            part_id: 0,
            wide: false,
        };
        let err = fold_dict_count_rows(&t, &[7, 7], None, |_| Ok(())).expect_err("unknown code");
        let msg = err.to_string();
        assert!(msg.contains("code 1 fingerprint missing"), "{msg}");
    }

    /// Seven- and eight-word kernel folds match general rows over singletons, NULL keys, NULL and
    /// "" strings, a run across codes, tiles, and parts, and one unbroken 1,024 + 1,024 + 300 run.
    #[test]
    fn dict_count_kernel_matches_general_rows_across_nulls_runs_and_dictionaries() {
        // Part 0: a 600-row "a" run resumed under a lower duplicate code, singletons, NULL keys
        // over alternating NULL and "" strings, then "a"; part 1's 300-row tail continues the run.
        let part0: Vec<_> = (0..1024_i64)
            .map(|r| match r {
                600..700 => (Some(7), Some(1)),
                700..900 => (Some(r), Some(u32::try_from(r % 3).expect("code"))),
                900..1000 => (None, (r % 2 == 1).then_some(0)),
                _ => (Some(7), Some(3)),
            })
            .collect();
        let part1: Vec<_> = (0..300_i64)
            .map(|r| match r {
                0..100 => (Some(7), Some(0)),
                100..200 => (Some(9), None),
                _ => (Some(r / 10), Some(u32::try_from(r % 2).expect("code"))),
            })
            .collect();
        for (dt, words) in [(DataType::Int32, 7), (DataType::Int64, 8)] {
            let plan = dict_count_plan(&[(0, dt.clone(), true)]);
            assert_eq!(plan.record.words(), words);
            let tiles = [
                single_key_tile(&part0, vec!["", "a", "b", "a"], &dt),
                single_key_tile(&part1, vec!["a", ""], &dt),
            ];
            let (groups, _) = dict_count_differential(&plan, &tiles);
            let has = |g: (u64, u64)| groups.values().any(|&v| v == g);
            let a = CodeRepresentative::new(0, 1).word();
            assert!(has((824, a)), "one \"a\" run spans codes, tiles, and parts");
            // NULL strings keep no representative; "" under a NULL key keeps code 0.
            assert!(has((100, MINCODE_NONE)) && has((50, MINCODE_NONE)));
            assert!(has((50, CodeRepresentative::new(0, 0).word())));
            assert_eq!(groups.values().filter(|g| g.0 == 1).count(), 200);
            assert_eq!(groups.values().map(|g| g.0).sum::<u64>(), 1324);
            let full = single_key_tile(&vec![(Some(7), Some(0)); 1024], vec!["a"], &dt);
            let tail = single_key_tile(&vec![(Some(7), Some(0)); 300], vec!["a"], &dt);
            let (groups, pushes) = dict_count_differential(&plan, &[full.clone(), full, tail]);
            let one = (2348, CodeRepresentative::new(0, 0).word());
            let run = (groups.into_values().collect::<Vec<_>>(), pushes);
            assert_eq!(run, (vec![one], 0), "the run never closes");
        }
    }

    /// Kernel folds on 5x8 composite keys match a row-at-a-time count model.
    #[test]
    fn dict_count_kernel_matches_general_rows_on_composite_minute_keys() {
        let plan = dict_count_plan(&[(0, DataType::Int64, false), (1, DataType::Int16, false)]);
        assert_eq!((plan.record.key_words, plan.record.words()), (5, 8));
        let narrow = |v: i64| i16::try_from(v).expect("minute");
        let code = |v: i64| u32::try_from(v).expect("code");
        // 16-row runs, a singleton tile, long runs, and a run crossing into the other part.
        let shapes: [&dyn Fn(i64) -> (i64, i16, u32); 4] = [
            &|r| (r / 256, narrow((r / 64) % 60), code((r / 16) % 3)),
            &|r| (r, narrow(r % 60), code(r % 2)),
            &|r| (5, narrow(r / 128), 0),
            &|r| (5, 7, code(r / 200)),
        ];
        let (values, mut model) = (["x", "y", "x"], BTreeMap::new());
        let tiles: Vec<DictTile> = (shapes.iter().zip([1024, 1024, 1024, 400]))
            .map(|(shape, n)| {
                let rows: Vec<_> = (0..n).map(shape).collect();
                for &(u, m, c) in &rows {
                    let value = values[usize::try_from(c).expect("c")];
                    *model.entry((u, m, value)).or_insert(0_u64) += 1;
                }
                let users = Int64Array::from_iter_values(rows.iter().map(|r| r.0));
                let minutes = Int16Array::from_iter_values(rows.iter().map(|r| r.1));
                let fixed = vec![Arc::new(users) as ArrayRef, Arc::new(minutes)];
                let (dict, codes) = (values.to_vec(), rows.iter().map(|r| Some(r.2)).collect());
                DictTile { fixed, dict, codes }
            })
            .collect();
        let (groups, _) = dict_count_differential(&plan, &tiles);
        let mut got: Vec<_> = groups.values().map(|g| g.0).collect();
        let mut want: Vec<_> = model.into_values().collect();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "group counts match a row-at-a-time model");
    }
}
