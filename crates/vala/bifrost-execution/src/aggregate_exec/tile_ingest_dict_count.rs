//! Specialized fixed-plus-dictionary `COUNT(*)` tile producer for `T1`.
//!
//! Resolves layout, prepared integer fixed-key lanes, dictionary mode, and
//! routing prefix once per tile, then runs scalar run collapse with checked
//! 16-row fingerprint prefetch and direct [`FixedLayoutEmitter`] slot stores.

#[cfg(test)]
#[path = "tile_ingest_dict_count_obs.rs"]
mod obs;

#[cfg(test)]
pub(crate) use obs::mixed_count_counters_for_test;
#[cfg(test)]
pub(super) use obs::{
    mixed_count_local_counters_for_test, push_dict_count_with_fps_for_test,
    verify_structural_record_desc_validation, verify_t16_single_pass_work_budget,
};

use arrow::array::{Array, AsArray as _};
use arrow::datatypes::{
    DataType, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type,
    UInt64Type,
};
use datafusion::common::DataFusionError;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;
use vortex::encodings::fastlanes::TileValidity;

use crate::aggregate_exec::key_layout::{FixedKeyCol, FixedKeySchema};
use crate::aggregate_exec::state::AggKind;
use crate::engine::block_store::BlockStore;
use crate::engine::key::CodeRepresentative;
use crate::engine::t1_batch::FixedLayoutEmitter;
use crate::engine::{MINCODE_NONE, RecordDesc, SlotKind};
use crate::vortex_scan::prepared_lanes::dict::PreparedDictCodeTile;
use crate::vortex_scan::prepared_lanes::{PreparedPrimitiveTile, TILE_ROWS};

use super::{
    CarryKey, EngineAggPlan, TileCol, TileIngestBuffers, TileSink, constant_scalar_u64_opt,
    dict_fingerprint_at, fixed_col_bit_mask,
};

/// Prepared tile rows between a fingerprint prefetch hint and its demand load.
const FP_PREFETCH_ROWS: usize = 16;

/// Admitted fixed-plus-dictionary `COUNT(*)` layout selected once per tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DictCountLayout {
    /// Narrow fixed key (1 word) with packed string-null tag bit: `KW = 3, RW = 5`.
    NarrowPacked(u8),
    /// Narrow fixed key (1 word) with separate string-null word: `KW = 4, RW = 6`.
    NarrowSeparate,
    /// Wide fixed key (2 words) with packed string-null tag bit: `KW = 4, RW = 6`.
    WidePacked(u8),
    /// Wide fixed key (2 words) with separate string-null word: `KW = 5, RW = 7`.
    WideSeparate,
}

/// Classification result separating unsupported shapes from admitted layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DictCountAdmission {
    /// Valid descriptor not owned by the specialized mixed-key count producer.
    Unsupported,
    /// Admitted layout ready for specialized execution.
    Admitted(DictCountLayout),
}

/// Builds a malformed-descriptor [`DataFusionError::Internal`].
fn bad_desc(msg: impl Into<String>) -> DataFusionError {
    DataFusionError::Internal(msg.into())
}

/// Returns the canonical bit width of a plain Arrow integer key type.
const fn plain_int_bit_width(dt: &DataType) -> Option<u8> {
    match dt {
        DataType::Int8 | DataType::UInt8 => Some(8),
        DataType::Int16 | DataType::UInt16 => Some(16),
        DataType::Int32 | DataType::UInt32 => Some(32),
        DataType::Int64 | DataType::UInt64 => Some(64),
        _ => None,
    }
}

/// Validates fixed column bit ranges, widths, and null bits against `fixed_words * 64`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on invalid widths, offsets, null bits, or overlaps.
fn validate_fixed_schema_bits(
    schema: &FixedKeySchema,
    fixed_words: usize,
) -> DataFusionResult<u128> {
    let max_bits = u16::try_from(fixed_words * 64).unwrap_or(128);
    let mut used = 0_u128;
    for col in &schema.cols {
        let expected = plain_int_bit_width(&col.data_type)
            .ok_or_else(|| bad_desc(format!("non-integer fixed key type {:?}", col.data_type)))?;
        let end = u16::from(col.bit_offset) + u16::from(col.bit_width);
        if col.bit_width != expected
            || end > max_bits
            || end > schema.total_bits
            || col.nullable != col.null_bit.is_some()
        {
            return Err(bad_desc("invalid fixed column bit range or width"));
        }
        let val_bits = u128::from(fixed_col_bit_mask(col.bit_width)) << col.bit_offset;
        if (used & val_bits) != 0 {
            return Err(bad_desc("fixed key columns overlap in value bits"));
        }
        used |= val_bits;
        if let Some(nb) = col.null_bit {
            if u16::from(nb) >= max_bits || u16::from(nb) >= schema.total_bits {
                return Err(bad_desc(format!("null_bit {nb} exceeds {max_bits}")));
            }
            if (used & (1_u128 << nb)) != 0 {
                return Err(bad_desc(format!("null_bit {nb} overlaps key bits")));
            }
            used |= 1_u128 << nb;
        }
    }
    Ok(used)
}

/// Allocation-free [`RecordDesc`] structural validator matching [`RecordDesc::try_new`],
/// run before any [`DictCountAdmission::Unsupported`] return.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on any malformed [`RecordDesc`] or slot index.
fn validate_record_desc_structure(
    desc: &RecordDesc,
    count_slot: usize,
    rep_slot: usize,
) -> DataFusionResult<()> {
    if desc.route_words > desc.key_words {
        return Err(bad_desc("record route_words exceeds key_words"));
    }
    let (mut cursor, mut sentinel_idx) = (desc.key_words, None);
    for (idx, slot) in desc.slots.iter().enumerate() {
        if slot.offset != cursor
            || slot.words != slot.kind.words()
            || (desc.validity.is_none() && slot.kind.requires_validity())
        {
            return Err(bad_desc(format!("slot {idx} layout/validity invalid")));
        }
        if slot.offset == desc.sentinel && slot.kind == SlotKind::Count {
            sentinel_idx = Some(idx);
        }
        cursor = cursor
            .checked_add(slot.words)
            .ok_or_else(|| bad_desc("record slot cursor overflow"))?;
    }
    let Some(s_idx) = sentinel_idx else {
        return Err(bad_desc("sentinel does not target a Count slot"));
    };
    if desc.implicit_count
        && (desc.slots.is_empty() || s_idx != desc.slots.len() - 1 || desc.slots[s_idx].words != 1)
    {
        return Err(bad_desc("implicit_count requires final 1-word Count"));
    }
    if desc.group_sentinel && (desc.implicit_count || s_idx != 0 || desc.slots[0].words != 1) {
        return Err(bad_desc("group_sentinel requires slot-0 Count"));
    }
    if let Some(v) = desc.validity {
        if v != cursor {
            return Err(bad_desc(format!("validity offset {v} != {cursor}")));
        }
        let v_words = desc
            .slots
            .len()
            .div_ceil(8)
            .checked_add(1)
            .map(|b| b.div_ceil(8))
            .ok_or_else(|| bad_desc("validity bitmap overflow"))?;
        cursor = cursor
            .checked_add(v_words)
            .ok_or_else(|| bad_desc("validity cursor overflow"))?;
    }
    if cursor != desc.words() || cursor.checked_mul(8).is_none() {
        return Err(bad_desc(format!(
            "record stride {} != {cursor}",
            desc.words()
        )));
    }
    let explicit_len = desc.slots.len() - usize::from(desc.implicit_count);
    if count_slot == rep_slot
        || count_slot >= explicit_len
        || rep_slot >= explicit_len
        || desc.slots[count_slot].kind != SlotKind::Count
        || desc.slots[rep_slot].kind != SlotKind::MinCode
    {
        return Err(bad_desc(format!(
            "invalid slots ({count_slot}, {rep_slot})"
        )));
    }
    Ok(())
}

/// Validates descriptor structure, fixed-key columns, string packing, and slot
/// ownership once per tile, returning [`DictCountAdmission::Admitted`],
/// [`DictCountAdmission::Unsupported`], or an error before mutation.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on malformed record/schema invariants.
pub(super) fn classify_dict_count_layout(
    plan: &EngineAggPlan,
    schema: &FixedKeySchema,
    count_slot: usize,
    rep_slot: usize,
) -> DataFusionResult<DictCountAdmission> {
    let desc = &plan.record;
    validate_record_desc_structure(desc, count_slot, rep_slot)?;
    if schema.single_col_null_side
        || !(1..=2).contains(&schema.cols.len())
        || !schema
            .cols
            .iter()
            .all(|c| plain_int_bit_width(&c.data_type).is_some())
    {
        return Ok(DictCountAdmission::Unsupported);
    }
    if !(1..=128).contains(&schema.total_bits) {
        return Err(bad_desc("invalid total_bits"));
    }
    let wide = schema.total_bits > 64;
    let fixed_words = 1 + usize::from(wide);
    let used = validate_fixed_schema_bits(schema, fixed_words)?;
    if plan.fixed_words != fixed_words {
        return Err(bad_desc("fixed_words mismatch"));
    }
    let str_words = desc
        .key_words
        .checked_sub(fixed_words)
        .ok_or_else(|| bad_desc("key_words < fixed_words"))?;
    let packed_bit = plan.packed_str_null_bit();
    match packed_bit {
        Some(b) if b >= 64 || str_words != 2 => {
            return Err(bad_desc("invalid packed bit/str_words"));
        }
        Some(b) if (used & (1_u128 << ((fixed_words - 1) * 64 + usize::from(b)))) != 0 => {
            return Err(bad_desc("packed bit overlaps fixed key bits"));
        }
        None if str_words != 3 => return Err(bad_desc("separate layout needs 3 str words")),
        _ => {}
    }
    if desc.implicit_count
        || desc.group_sentinel
        || desc.validity.is_some()
        || desc.slots.len() != 2
        || (count_slot, rep_slot) != (0, 1)
    {
        return Ok(DictCountAdmission::Unsupported);
    }
    let kw = fixed_words + str_words;
    if desc.sentinel != kw || desc.words() != kw + 2 {
        return Err(bad_desc("descriptor stride/sentinel mismatch"));
    }
    Ok(DictCountAdmission::Admitted(match (wide, packed_bit) {
        (false, Some(bit)) => DictCountLayout::NarrowPacked(bit),
        (false, None) => DictCountLayout::NarrowSeparate,
        (true, Some(bit)) => DictCountLayout::WidePacked(bit),
        (true, None) => DictCountLayout::WideSeparate,
    }))
}

/// Unvalidated dictionary tuple `(tile, fps, part_id)`.
type RawDict<'a> = (PreparedDictCodeTile<'a>, Option<&'a [[u64; 2]]>, u32);

/// Attempts to ingest one tile through the specialized fixed-plus-dictionary
/// `COUNT(*)` producer, returning `None` when the tile belongs on general ingest.
pub(super) fn try_push_dict_count_tile(
    plan: &EngineAggPlan,
    aggs: &[AggKind],
    tile_cols: &[TileCol<'_>],
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> Option<DataFusionResult<()>> {
    let [AggKind::CountStar] = aggs else {
        return None;
    };
    let str_col_idx = plan.str_proj_col?;
    let Some(str_col) = tile_cols.get(str_col_idx) else {
        return Some(Err(bad_desc("str_proj_col out of bounds")));
    };
    let TileCol::Dict {
        tile,
        lane,
        part_id,
        ..
    } = *str_col
    else {
        return None;
    };
    push_dict_count_with_fps(
        plan,
        tile_cols,
        (tile, lane.binding().fingerprints_slice(), part_id),
        tile_len,
        bufs,
        sink,
    )
}

/// Shared production entry validating descriptor, tile bounds, and column slices.
fn push_dict_count_with_fps(
    plan: &EngineAggPlan,
    tile_cols: &[TileCol<'_>],
    (tile, fps, part_id): RawDict<'_>,
    tile_len: usize,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> Option<DataFusionResult<()>> {
    use DictCountLayout as L;
    let schema = plan.fixed_schema()?;
    let Some(&count_slot) = plan.agg_slot_indices.first() else {
        return Some(Err(bad_desc("missing agg_slot_indices[0]")));
    };
    let Some(rep_slot) = plan.str_rep_slot_idx else {
        return Some(Err(bad_desc("missing str_rep_slot_idx")));
    };
    let layout = match classify_dict_count_layout(plan, schema, count_slot, rep_slot) {
        Ok(DictCountAdmission::Unsupported) => return None,
        Ok(DictCountAdmission::Admitted(layout)) => layout,
        Err(e) => return Some(Err(e)),
    };
    if tile_len == 0 {
        return Some(Ok(()));
    }
    if tile_len > TILE_ROWS {
        return Some(Err(bad_desc(format!("tile_len {tile_len} > {TILE_ROWS}"))));
    }
    let rw = match layout {
        DictCountLayout::NarrowPacked(_) => 5,
        DictCountLayout::NarrowSeparate | DictCountLayout::WidePacked(_) => 6,
        DictCountLayout::WideSeparate => 7,
    };
    if bufs.carry_rec.len() != rw {
        return Some(Err(bad_desc("carry_rec length mismatch")));
    }
    if tile.codes.len() < tile_len
        || matches!(tile.validity, TileValidity::Mask(m) if m.len() < tile_len)
    {
        return Some(Err(bad_desc("dict coverage shorter than tile_len")));
    }
    let fixed = match bind_fixed_inputs(schema, tile_cols, tile_len) {
        Ok(Some(inputs)) => inputs,
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    let dict = DictInput {
        codes: &tile.codes[..tile_len],
        validity: tile.validity,
        fps,
        part_id,
    };
    #[cfg(test)]
    obs::record_admitted_tile(layout, tile_len);
    Some(match layout {
        L::NarrowPacked(b) => {
            dispatch_route::<5, 3, _>(NarrowPackedSpec(b), fixed, dict, bufs, sink)
        }
        L::NarrowSeparate => dispatch_route::<6, 4, _>(NarrowSeparateSpec, fixed, dict, bufs, sink),
        L::WidePacked(b) => dispatch_route::<6, 4, _>(WidePackedSpec(b), fixed, dict, bufs, sink),
        L::WideSeparate => dispatch_route::<7, 5, _>(WideSeparateSpec, fixed, dict, bufs, sink),
    })
}

/// Safe bit-placement parameters for one fixed key column (every shift `< 64`;
/// both `null_lo` and `null_hi` preserved on every variant).
#[derive(Clone, Copy)]
enum ColPlacement {
    /// `(mask, shift, null_lo, null_hi)` inside the low 64-bit word.
    Low(u64, u8, u64, u64),
    /// `(mask, hi_shift, null_lo, null_hi)` inside the high 64-bit word.
    High(u64, u8, u64, u64),
    /// `(mask, lo_shift, hi_rshift, null_lo, null_hi)` straddling bit 64.
    Straddle(u64, u8, u8, u64, u64),
}

impl ColPlacement {
    /// Precomputes bit placement from a validated [`FixedKeyCol`].
    const fn from_col(col: &FixedKeyCol) -> Self {
        let mask = fixed_col_bit_mask(col.bit_width);
        let (n_lo, n_hi) = match col.null_bit {
            None => (0, 0),
            Some(nb) if nb < 64 => (1_u64 << nb, 0),
            Some(nb) => (0, 1_u64 << (nb - 64)),
        };
        let end = (col.bit_offset as u16) + (col.bit_width as u16);
        if end <= 64 {
            Self::Low(mask, col.bit_offset, n_lo, n_hi)
        } else if col.bit_offset >= 64 {
            Self::High(mask, col.bit_offset - 64, n_lo, n_hi)
        } else {
            Self::Straddle(mask, col.bit_offset, 64 - col.bit_offset, n_lo, n_hi)
        }
    }

    /// Places one valid raw integer into `(lo, hi)` key words.
    #[inline]
    const fn place(self, raw: u64) -> (u64, u64) {
        match self {
            Self::Low(mask, shift, n_lo, n_hi) => (((raw & mask) << shift) | n_lo, n_hi),
            Self::High(mask, hi_sh, n_lo, n_hi) => (n_lo, ((raw & mask) << hi_sh) | n_hi),
            Self::Straddle(mask, lo_sh, hi_rsh, n_lo, n_hi) => {
                let v = raw & mask;
                ((v << lo_sh) | n_lo, (v >> hi_rsh) | n_hi)
            }
        }
    }
}

/// Borrowed prepared integer source for one fixed key column over `0..tile_len`.
/// `None` mask means all-valid; `AllNull` captures all-null/null constants.
#[derive(Clone, Copy)]
enum FixedColSlice<'a> {
    I8(&'a [i8], Option<&'a [bool]>),
    I16(&'a [i16], Option<&'a [bool]>),
    I32(&'a [i32], Option<&'a [bool]>),
    I64(&'a [i64], Option<&'a [bool]>),
    U8(&'a [u8], Option<&'a [bool]>),
    U16(&'a [u16], Option<&'a [bool]>),
    U32(&'a [u32], Option<&'a [bool]>),
    U64(&'a [u64], Option<&'a [bool]>),
    Const((u64, u64), &'a [bool]),
    AllNull,
}

/// Plain integer element convertible to raw 64-bit key bits.
trait PlainInt: Copy {
    /// Converts `self` to its canonical 64-bit key representation.
    fn to_raw_u64(self) -> u64;
}
macro_rules! impl_plain_int {
    ($($t:ty => |$x:ident| $e:expr),* $(,)?) => {
        $(impl PlainInt for $t { #[inline] fn to_raw_u64(self) -> u64 { let $x = self; $e } })*
    };
}
impl_plain_int!(
    i8 => |x| i64::from(x).cast_unsigned(),
    i16 => |x| i64::from(x).cast_unsigned(),
    i32 => |x| i64::from(x).cast_unsigned(),
    i64 => |x| x.cast_unsigned(),
    u8 => |x| u64::from(x),
    u16 => |x| u64::from(x),
    u32 => |x| u64::from(x),
    u64 => |x| x,
);

/// Compile-time specialized per-row fixed-key reader with validity hoisted.
trait FixedColInput: Copy {
    /// Reads and bit-places row `r` into `(lo, hi)` fixed-key words.
    fn read_row(self, r: usize) -> (u64, u64);
}
/// All-valid primitive integer column reader with precomputed bit placement.
#[derive(Clone, Copy)]
struct PrimAllValid<'a, T>(&'a [T], ColPlacement);
/// Masked-validity primitive integer column reader with precomputed bit placement.
#[derive(Clone, Copy)]
struct PrimMasked<'a, T>(&'a [T], &'a [bool], ColPlacement);
/// All-null fixed-key column reader returning `(0, 0)` on every row.
#[derive(Clone, Copy)]
struct FixedAllNull;
/// Pre-placed constant fixed-key column reader gated by ancestor validity.
#[derive(Clone, Copy)]
struct FixedConst<'a>((u64, u64), &'a [bool]);
/// Single-pass 2-column fixed-key reader bitwise-ORing `C0` and `C1`.
#[derive(Clone, Copy)]
struct TwoCol<C0, C1>(C0, C1);

macro_rules! impl_fixed_input {
    ($([$($g:tt)*] $t:ty => |$s:ident, $r:ident| $body:expr),+ $(,)?) => {
        $(impl<$($g)*> FixedColInput for $t {
            #[inline]
            fn read_row(self, $r: usize) -> (u64, u64) { let $s = self; $body }
        })+
    };
}
impl_fixed_input!(
    [T: PlainInt] PrimAllValid<'_, T> => |s, r| s.1.place(s.0[r].to_raw_u64()),
    [T: PlainInt] PrimMasked<'_, T> => |s, r| if s.1[r] { s.2.place(s.0[r].to_raw_u64()) } else { (0, 0) },
    [] FixedAllNull => |_s, _r| (0, 0),
    [] FixedConst<'_> => |s, r| if s.1[r] { s.0 } else { (0, 0) },
    [C0: FixedColInput, C1: FixedColInput] TwoCol<C0, C1> => |s, r| {
        let (l0, h0) = s.0.read_row(r);
        #[cfg(test)]
        obs::record_traversal(obs::TraversalEvent::Fixed0(r));
        let (l1, h1) = s.1.read_row(r);
        #[cfg(test)]
        obs::record_traversal(obs::TraversalEvent::Fixed1(r));
        (l0 | l1, h0 | h1)
    },
);

macro_rules! define_bound_column {
    ($($v:ident, $vm:ident, $t:ty);* $(;)?) => {
        /// Bound single-column reader used inside [`TwoCol`] for remaining
        /// supported 2-column combinations in one zero-scratch forward pass.
        #[derive(Clone, Copy)]
        enum BoundColumn<'a> {
            $($v(PrimAllValid<'a, $t>), $vm(PrimMasked<'a, $t>),)*
            Const(FixedConst<'a>),
            AllNull(FixedAllNull),
        }
        impl<'a> BoundColumn<'a> {
            /// Binds one [`FixedColSlice`] and [`ColPlacement`] once per tile.
            const fn bind(slice: FixedColSlice<'a>, place: ColPlacement) -> Self {
                match slice {
                    $(
                        FixedColSlice::$v(s, None) => Self::$v(PrimAllValid(s, place)),
                        FixedColSlice::$v(s, Some(m)) => Self::$vm(PrimMasked(s, m, place)),
                    )*
                    FixedColSlice::Const(p, a) => Self::Const(FixedConst(p, a)),
                    FixedColSlice::AllNull => Self::AllNull(FixedAllNull),
                }
            }
        }
        impl FixedColInput for BoundColumn<'_> {
            #[inline]
            fn read_row(self, r: usize) -> (u64, u64) {
                match self {
                    $(Self::$v(c) => c.read_row(r), Self::$vm(c) => c.read_row(r),)*
                    Self::Const(c) => c.read_row(r),
                    Self::AllNull(c) => c.read_row(r),
                }
            }
        }
    };
}
define_bound_column!(
    I8, I8Masked, i8; I16, I16Masked, i16; I32, I32Masked, i32; I64, I64Masked, i64;
    U8, U8Masked, u8; U16, U16Masked, u16; U32, U32Masked, u32; U64, U64Masked, u64;
);

/// Dispatches one [`FixedColSlice`] into its concrete [`FixedColInput`] type
/// with validity hoisted completely outside the per-row loop.
macro_rules! with_fixed_col {
    ($slice:expr, $place:expr, |$col:ident| $body:expr) => {{
        use FixedColSlice as F;
        macro_rules! go {
            ($e:expr) => {{
                let $col = $e;
                $body
            }};
        }
        macro_rules! prim {
            ($v:expr, $m:expr) => {
                match $m {
                    None => go!(PrimAllValid($v, $place)),
                    Some(m) => go!(PrimMasked($v, m, $place)),
                }
            };
        }
        match $slice {
            F::I8(v, m) => prim!(v, m),
            F::I16(v, m) => prim!(v, m),
            F::I32(v, m) => prim!(v, m),
            F::I64(v, m) => prim!(v, m),
            F::U8(v, m) => prim!(v, m),
            F::U16(v, m) => prim!(v, m),
            F::U32(v, m) => prim!(v, m),
            F::U64(v, m) => prim!(v, m),
            F::Const(p, a) => go!(FixedConst(p, a)),
            F::AllNull => go!(FixedAllNull),
        }
    }};
}

/// Validated primitive slice paired with an optional per-row validity mask.
type PrimSlice<'a, T> = (&'a [T], Option<&'a [bool]>);

/// Bound fixed-key column inputs for a 1-column or 2-column tile.
#[derive(Clone, Copy)]
enum BoundFixedInputs<'a> {
    One(FixedColSlice<'a>, ColPlacement),
    Two(
        (FixedColSlice<'a>, ColPlacement),
        (FixedColSlice<'a>, ColPlacement),
    ),
}

/// Validates and binds all fixed key columns of `schema` directly from `tile_cols`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on out-of-bounds indices or short slices.
fn bind_fixed_inputs<'a>(
    schema: &FixedKeySchema,
    tile_cols: &[TileCol<'a>],
    tile_len: usize,
) -> DataFusionResult<Option<BoundFixedInputs<'a>>> {
    match schema.cols.as_slice() {
        [c0] => {
            let p0 = ColPlacement::from_col(c0);
            Ok(bind_one_fixed_col(c0, p0, tile_cols, tile_len)?
                .map(|s0| BoundFixedInputs::One(s0, p0)))
        }
        [c0, c1] => {
            let (p0, p1) = (ColPlacement::from_col(c0), ColPlacement::from_col(c1));
            let Some(s0) = bind_one_fixed_col(c0, p0, tile_cols, tile_len)? else {
                return Ok(None);
            };
            Ok(bind_one_fixed_col(c1, p1, tile_cols, tile_len)?
                .map(|s1| BoundFixedInputs::Two((s0, p0), (s1, p1))))
        }
        _ => Ok(None),
    }
}

/// Validates primitive slice and validity lengths; `Ok(None)` means `AllNull`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] when values or mask are shorter than `tile_len`.
fn check_prim<'a, T>(
    values: &'a [T],
    validity: TileValidity<'a>,
    tile_len: usize,
) -> DataFusionResult<Option<PrimSlice<'a, T>>> {
    if values.len() < tile_len {
        return Err(bad_desc("primitive slice shorter than tile_len"));
    }
    let mask = match validity {
        TileValidity::AllValid => None,
        TileValidity::AllNull => return Ok(None),
        TileValidity::Mask(m) if m.len() >= tile_len => Some(&m[..tile_len]),
        TileValidity::Mask(_) => return Err(bad_desc("primitive mask shorter than tile_len")),
    };
    Ok(Some((&values[..tile_len], mask)))
}

/// Binds one plain-integer [`TileCol`] into a [`FixedColSlice`], returning
/// `Ok(None)` for unsupported Arrow encodings that belong on general ingest.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on out-of-bounds indices or short slices.
fn bind_one_fixed_col<'a>(
    col: &FixedKeyCol,
    place: ColPlacement,
    tile_cols: &[TileCol<'a>],
    tile_len: usize,
) -> DataFusionResult<Option<FixedColSlice<'a>>> {
    use PreparedPrimitiveTile as P;
    let tc = *tile_cols
        .get(col.proj_col)
        .ok_or_else(|| bad_desc(format!("proj_col {} out of bounds", col.proj_col)))?;
    macro_rules! prim {
        ($v:ident, $t:expr) => {
            Ok(Some(match check_prim($t.values, $t.validity, tile_len)? {
                Some((s, m)) => FixedColSlice::$v(s, m),
                None => FixedColSlice::AllNull,
            }))
        };
    }
    match tc {
        TileCol::Primitive(P::I8(t)) => prim!(I8, t),
        TileCol::Primitive(P::I16(t)) => prim!(I16, t),
        TileCol::Primitive(P::I32(t)) => prim!(I32, t),
        TileCol::Primitive(P::I64(t)) => prim!(I64, t),
        TileCol::Primitive(P::U8(t)) => prim!(U8, t),
        TileCol::Primitive(P::U16(t)) => prim!(U16, t),
        TileCol::Primitive(P::U32(t)) => prim!(U32, t),
        TileCol::Primitive(P::U64(t)) => prim!(U64, t),
        TileCol::RunEnd { bits, valid, .. } => {
            if bits.len() < tile_len || valid.len() < tile_len {
                return Err(bad_desc("RunEnd coverage shorter than tile_len"));
            }
            Ok(Some(FixedColSlice::U64(
                &bits[..tile_len],
                Some(&valid[..tile_len]),
            )))
        }
        TileCol::Constant {
            scalar,
            ancestor_valid,
        } => {
            if ancestor_valid.len() < tile_len {
                return Err(bad_desc("Constant ancestor_valid shorter than tile_len"));
            }
            let placed = constant_scalar_u64_opt(scalar, &col.data_type);
            Ok(Some(placed.map_or(FixedColSlice::AllNull, |v| {
                FixedColSlice::Const(place.place(v), &ancestor_valid[..tile_len])
            })))
        }
        TileCol::Arrow {
            arr,
            offset,
            ancestor_valid,
        } => bind_arrow_non_null_fixed(arr, offset, ancestor_valid, tile_len),
        TileCol::Dict { .. } => Ok(None),
    }
}

/// Zero-copy binds a non-null Arrow integer slice; returns `Ok(None)` otherwise.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] when the slice or ancestor mask is short.
fn bind_arrow_non_null_fixed<'a>(
    arr: &'a dyn Array,
    offset: usize,
    ancestor_valid: &'a [bool],
    tile_len: usize,
) -> DataFusionResult<Option<FixedColSlice<'a>>> {
    if offset.saturating_add(tile_len) > arr.len() || ancestor_valid.len() < tile_len {
        return Err(bad_desc("Arrow slice out of bounds"));
    }
    if arr
        .nulls()
        .is_some_and(|n| n.slice(offset, tile_len).null_count() > 0)
    {
        return Ok(None);
    }
    let anc = &ancestor_valid[..tile_len];
    let mask = (!anc.iter().all(|&v| v)).then_some(anc);
    let end = offset + tile_len;
    macro_rules! bind_arr {
        ($ty:ty, $v:ident) => {
            arr.as_primitive_opt::<$ty>()
                .map(|p| FixedColSlice::$v(&p.values()[offset..end], mask))
        };
    }
    Ok(match arr.data_type() {
        DataType::Int8 => bind_arr!(Int8Type, I8),
        DataType::Int16 => bind_arr!(Int16Type, I16),
        DataType::Int32 => bind_arr!(Int32Type, I32),
        DataType::Int64 => bind_arr!(Int64Type, I64),
        DataType::UInt8 => bind_arr!(UInt8Type, U8),
        DataType::UInt16 => bind_arr!(UInt16Type, U16),
        DataType::UInt32 => bind_arr!(UInt32Type, U32),
        DataType::UInt64 => bind_arr!(UInt64Type, U64),
        _ => None,
    })
}

/// Validated dictionary column inputs for one tile.
#[derive(Clone, Copy)]
struct DictInput<'a> {
    codes: &'a [u32],
    validity: TileValidity<'a>,
    fps: Option<&'a [[u64; 2]]>,
    part_id: u32,
}

/// Compile-time dictionary row reader specialized on validity and fingerprint availability.
trait DictRowMode: Copy {
    /// Issues a checked advisory fingerprint prefetch for `min(r + 16, last_row)`.
    #[inline]
    fn prefetch_row(self, _r: usize, _last_row: usize) {}

    /// Resolves `(fingerprint, is_null, representative)` for row `r`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a valid code lacks a fingerprint.
    fn read_row(self, r: usize) -> DataFusionResult<([u64; 2], bool, u64)>;

    /// Returns the dictionary `(part_id, code)` of `last_row` when non-null.
    #[inline]
    fn last_dict_src(self, _last_row: usize) -> Option<(u32, u32)> {
        None
    }
}

/// All-valid dictionary column with a resolved fingerprint table.
#[derive(Clone, Copy)]
struct DictAllValid<'a>(&'a [u32], &'a [[u64; 2]], u32);
impl DictRowMode for DictAllValid<'_> {
    #[inline]
    fn prefetch_row(self, r: usize, last_row: usize) {
        let idx =
            usize::try_from(self.0[(r + FP_PREFETCH_ROWS).min(last_row)]).unwrap_or(usize::MAX);
        prefetch_slice_element(self.1, idx);
    }
    #[inline]
    fn read_row(self, r: usize) -> DataFusionResult<([u64; 2], bool, u64)> {
        let code = self.0[r];
        let fp = dict_fingerprint_at(Some(self.1), code)?;
        Ok((fp, false, CodeRepresentative::new(self.2, code).word()))
    }
    #[inline]
    fn last_dict_src(self, last_row: usize) -> Option<(u32, u32)> {
        Some((self.2, self.0[last_row]))
    }
}

/// Masked-validity dictionary column with a resolved fingerprint table.
#[derive(Clone, Copy)]
struct DictMasked<'a>(&'a [u32], &'a [bool], &'a [[u64; 2]], u32);
impl DictRowMode for DictMasked<'_> {
    #[inline]
    fn prefetch_row(self, r: usize, last_row: usize) {
        let ahead = (r + FP_PREFETCH_ROWS).min(last_row);
        if self.1[ahead] {
            let idx = usize::try_from(self.0[ahead]).unwrap_or(usize::MAX);
            prefetch_slice_element(self.2, idx);
        }
    }
    #[inline]
    fn read_row(self, r: usize) -> DataFusionResult<([u64; 2], bool, u64)> {
        if !self.1[r] {
            return Ok(([0, 0], true, MINCODE_NONE));
        }
        let code = self.0[r];
        let fp = dict_fingerprint_at(Some(self.2), code)?;
        Ok((fp, false, CodeRepresentative::new(self.3, code).word()))
    }
    #[inline]
    fn last_dict_src(self, last_row: usize) -> Option<(u32, u32)> {
        self.1[last_row].then(|| (self.3, self.0[last_row]))
    }
}

/// All-null dictionary column: skips all code reads, fingerprint reads, and prefetches.
#[derive(Clone, Copy)]
struct DictAllNull;
impl DictRowMode for DictAllNull {
    #[inline]
    fn read_row(self, _r: usize) -> DataFusionResult<([u64; 2], bool, u64)> {
        Ok(([0, 0], true, MINCODE_NONE))
    }
}

/// All-valid dictionary column without a fingerprint table (`fps == None`).
#[derive(Clone, Copy)]
struct DictNoFpsAllValid<'a>(&'a [u32]);
impl DictRowMode for DictNoFpsAllValid<'_> {
    #[inline]
    fn read_row(self, r: usize) -> DataFusionResult<([u64; 2], bool, u64)> {
        let _ = dict_fingerprint_at(None, self.0[r])?;
        unreachable!("dict_fingerprint_at(None, _) always returns Err")
    }
}

/// Masked-validity dictionary column without a fingerprint table (`fps == None`).
#[derive(Clone, Copy)]
struct DictNoFpsMasked<'a>(&'a [u32], &'a [bool]);
impl DictRowMode for DictNoFpsMasked<'_> {
    #[inline]
    fn read_row(self, r: usize) -> DataFusionResult<([u64; 2], bool, u64)> {
        if !self.1[r] {
            return Ok(([0, 0], true, MINCODE_NONE));
        }
        let _ = dict_fingerprint_at(None, self.0[r])?;
        unreachable!("dict_fingerprint_at(None, _) always returns Err")
    }
}

/// Builds a [`CarryKey`] for tile-exit interchange from untagged fixed words and string metadata.
#[inline]
fn make_carry_key(
    (fixed_lo, fixed_hi): (u64, u64),
    str_fp: [u64; 2],
    str_null: bool,
    last_src: Option<(u32, u32)>,
) -> CarryKey {
    CarryKey {
        fixed_lo,
        fixed_hi,
        fixed_valid: true,
        str_fp,
        str_null,
        str_dict_src: (!str_null).then_some(last_src).flatten(),
    }
}

/// Compile-time layout encoder constructing canonical `KW`-word key images and
/// reconstructing [`CarryKey`] interchange metadata once at tile exit.
trait DictCountLayoutSpec<const KW: usize>: Copy {
    /// Builds the canonical `KW`-word key image via [`EngineAggPlan::canonical_string_image`].
    fn make_key(self, lo: u64, hi: u64, fp: [u64; 2], is_null: bool) -> [u64; KW];

    /// Reconstructs [`CarryKey`] from the final open run once at tile exit.
    fn carry_key(self, open_key: [u64; KW], last_src: Option<(u32, u32)>) -> CarryKey;
}

/// `NarrowPacked`: `[tagged_lo, fp_lo, fp_hi, count, rep]` (`KW = 3, RW = 5`).
#[derive(Clone, Copy)]
struct NarrowPackedSpec(u8);
impl DictCountLayoutSpec<3> for NarrowPackedSpec {
    #[inline]
    fn make_key(self, lo: u64, _hi: u64, fp: [u64; 2], is_null: bool) -> [u64; 3] {
        let (t, f0, f1) = EngineAggPlan::canonical_string_image(lo, Some(self.0), fp, is_null);
        [t, f0, f1]
    }
    #[inline]
    fn carry_key(self, k: [u64; 3], src: Option<(u32, u32)>) -> CarryKey {
        let bit = 1_u64 << self.0;
        make_carry_key((k[0] & !bit, 0), [k[1], k[2]], (k[0] & bit) != 0, src)
    }
}

/// `NarrowSeparate`: `[lo, fp_lo, fp_hi, null, count, rep]` (`KW = 4, RW = 6`).
#[derive(Clone, Copy)]
struct NarrowSeparateSpec;
impl DictCountLayoutSpec<4> for NarrowSeparateSpec {
    #[inline]
    fn make_key(self, lo: u64, _hi: u64, fp: [u64; 2], is_null: bool) -> [u64; 4] {
        let (_, f0, f1) = EngineAggPlan::canonical_string_image(0, None, fp, is_null);
        [lo, f0, f1, u64::from(is_null)]
    }
    #[inline]
    fn carry_key(self, k: [u64; 4], src: Option<(u32, u32)>) -> CarryKey {
        make_carry_key((k[0], 0), [k[1], k[2]], k[3] != 0, src)
    }
}

/// `WidePacked`: `[lo, tagged_hi, fp_lo, fp_hi, count, rep]` (`KW = 4, RW = 6`).
#[derive(Clone, Copy)]
struct WidePackedSpec(u8);
impl DictCountLayoutSpec<4> for WidePackedSpec {
    #[inline]
    fn make_key(self, lo: u64, hi: u64, fp: [u64; 2], is_null: bool) -> [u64; 4] {
        let (t, f0, f1) = EngineAggPlan::canonical_string_image(hi, Some(self.0), fp, is_null);
        [lo, t, f0, f1]
    }
    #[inline]
    fn carry_key(self, k: [u64; 4], src: Option<(u32, u32)>) -> CarryKey {
        let bit = 1_u64 << self.0;
        make_carry_key((k[0], k[1] & !bit), [k[2], k[3]], (k[1] & bit) != 0, src)
    }
}

/// `WideSeparate`: `[lo, hi, fp_lo, fp_hi, null, count, rep]` (`KW = 5, RW = 7`).
#[derive(Clone, Copy)]
struct WideSeparateSpec;
impl DictCountLayoutSpec<5> for WideSeparateSpec {
    #[inline]
    fn make_key(self, lo: u64, hi: u64, fp: [u64; 2], is_null: bool) -> [u64; 5] {
        let (_, f0, f1) = EngineAggPlan::canonical_string_image(0, None, fp, is_null);
        [lo, hi, f0, f1, u64::from(is_null)]
    }
    #[inline]
    fn carry_key(self, k: [u64; 5], src: Option<(u32, u32)>) -> CarryKey {
        make_carry_key((k[0], k[1]), [k[2], k[3]], k[4] != 0, src)
    }
}

/// Loop-scoped execution owner pairing `bufs`, pre-validated
/// [`FixedLayoutEmitter`], [`BlockStore`], and `tile_len` for one tile.
struct TileRunExecutor<'a, 't, 'w, 'b, const RW: usize, const KW: usize, const ROUTE_WORDS: usize> {
    bufs: &'a mut TileIngestBuffers,
    emitter: FixedLayoutEmitter<'t, 'w, 'b, RW, KW, ROUTE_WORDS>,
    store: &'a mut BlockStore,
    tile_len: usize,
}

impl<const RW: usize, const KW: usize, const ROUTE_WORDS: usize>
    TileRunExecutor<'_, '_, '_, '_, RW, KW, ROUTE_WORDS>
{
    /// Runs the specialized scalar run-collapse loop for one tile.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on demand fingerprint lookup or `T1` emission failure.
    #[inline]
    fn run_loop<L: DictCountLayoutSpec<KW>, D: DictRowMode, F: FixedColInput>(
        &mut self,
        layout: L,
        dict: D,
        fixed: F,
    ) -> DataFusionResult<()> {
        debug_assert_eq!(RW, KW + 2);
        let tile_len = self.tile_len;
        debug_assert!(tile_len > 0 && tile_len <= TILE_ROWS);
        let last_row = tile_len - 1;
        let (mut open_key, mut open_count, mut open_rep, start) = if self.bufs.carry_open {
            let key: [u64; KW] = self.bufs.carry_rec[..KW].try_into().expect("carry_rec");
            (key, self.bufs.carry_rec[KW], self.bufs.carry_rec[KW + 1], 0)
        } else {
            dict.prefetch_row(0, last_row);
            let (lo, hi) = fixed.read_row(0);
            #[cfg(test)]
            obs::record_traversal(obs::TraversalEvent::DictDemand(0));
            let (fp, is_null, rep) = dict.read_row(0)?;
            (layout.make_key(lo, hi, fp, is_null), 1_u64, rep, 1)
        };
        let hashes = &mut self.bufs.hashes;
        for r in start..tile_len {
            dict.prefetch_row(r, last_row);
            let (lo, hi) = fixed.read_row(r);
            #[cfg(test)]
            obs::record_traversal(obs::TraversalEvent::DictDemand(r));
            let (fp, is_null, rep) = dict.read_row(r)?;
            let key = layout.make_key(lo, hi, fp, is_null);
            if key == open_key {
                open_count += 1;
                open_rep = open_rep.min(rep);
            } else {
                self.emitter
                    .emit_counted(open_key, open_count, open_rep, self.store)?;
                *hashes += 1;
                #[cfg(test)]
                obs::record_closed_run();
                open_key = key;
                open_count = 1;
                open_rep = rep;
            }
        }
        self.bufs.carry_rec[..KW].copy_from_slice(&open_key);
        self.bufs.carry_rec[KW] = open_count;
        self.bufs.carry_rec[KW + 1] = open_rep;
        self.bufs.carry_key = layout.carry_key(open_key, dict.last_dict_src(last_row));
        self.bufs.carry_open = true;
        Ok(())
    }

    /// Dispatches once on dictionary validity and fingerprint availability.
    ///
    /// # Errors
    ///
    /// Propagates demand fingerprint or `T1` emission errors from [`Self::run_loop`].
    fn run_dict<L: DictCountLayoutSpec<KW>>(
        &mut self,
        layout: L,
        fixed: BoundFixedInputs<'_>,
        dict: DictInput<'_>,
    ) -> DataFusionResult<()> {
        use TileValidity as V;
        let len = self.tile_len;
        macro_rules! go {
            ($d:expr) => {
                self.run_fixed_specialized(layout, $d, fixed)
            };
        }
        match (dict.validity, dict.fps) {
            (V::AllNull, _) => go!(DictAllNull),
            (V::AllValid, Some(fps)) => go!(DictAllValid(dict.codes, fps, dict.part_id)),
            (V::Mask(m), Some(fps)) => go!(DictMasked(dict.codes, &m[..len], fps, dict.part_id)),
            (V::AllValid, None) => go!(DictNoFpsAllValid(dict.codes)),
            (V::Mask(m), None) => go!(DictNoFpsMasked(dict.codes, &m[..len])),
        }
    }

    /// Runs a hot 2-column primitive pair single-pass with hoisted validities.
    ///
    /// # Errors
    ///
    /// Propagates demand fingerprint or `T1` emission errors from [`Self::run_loop`].
    fn run_two_direct<L: DictCountLayoutSpec<KW>, D: DictRowMode, T0: PlainInt, T1: PlainInt>(
        &mut self,
        layout: L,
        dict: D,
        (v0, m0, p0): (&[T0], Option<&[bool]>, ColPlacement),
        (v1, m1, p1): (&[T1], Option<&[bool]>, ColPlacement),
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        obs::record_direct_pair_tile();
        macro_rules! go {
            ($a:expr, $b:expr) => {
                self.run_loop(layout, dict, TwoCol($a, $b))
            };
        }
        match (m0, m1) {
            (None, None) => go!(PrimAllValid(v0, p0), PrimAllValid(v1, p1)),
            (None, Some(b)) => go!(PrimAllValid(v0, p0), PrimMasked(v1, b, p1)),
            (Some(a), None) => go!(PrimMasked(v0, a, p0), PrimAllValid(v1, p1)),
            (Some(a), Some(b)) => go!(PrimMasked(v0, a, p0), PrimMasked(v1, b, p1)),
        }
    }

    /// Dispatches one 1-column fixed input into [`Self::run_loop`].
    ///
    /// # Errors
    ///
    /// Propagates demand fingerprint or `T1` emission errors from [`Self::run_loop`].
    fn run_one_fixed<L: DictCountLayoutSpec<KW>, D: DictRowMode>(
        &mut self,
        layout: L,
        dict: D,
        s0: FixedColSlice<'_>,
        p0: ColPlacement,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            with_fixed_col!(s0, p0, |col| {
                self.run_loop(layout, dict, obs::ObservedOne(col))
            })
        }
        #[cfg(not(test))]
        with_fixed_col!(s0, p0, |col| self.run_loop(layout, dict, col))
    }

    /// Dispatches once on the bound 1-column or 2-column fixed integer inputs.
    ///
    /// # Errors
    ///
    /// Propagates demand fingerprint or `T1` emission errors from [`Self::run_loop`].
    fn run_fixed_specialized<L: DictCountLayoutSpec<KW>, D: DictRowMode>(
        &mut self,
        layout: L,
        dict: D,
        fixed: BoundFixedInputs<'_>,
    ) -> DataFusionResult<()> {
        use FixedColSlice as F;
        match fixed {
            BoundFixedInputs::One(s0, p0)
            | BoundFixedInputs::Two((F::AllNull, _), (s0, p0))
            | BoundFixedInputs::Two((s0, p0), (F::AllNull, _)) => {
                self.run_one_fixed(layout, dict, s0, p0)
            }
            BoundFixedInputs::Two((s0, p0), (s1, p1)) => {
                macro_rules! direct {
                    ($a:expr, $ma:expr, $b:expr, $mb:expr) => {
                        self.run_two_direct(layout, dict, ($a, $ma, p0), ($b, $mb, p1))
                    };
                }
                match (s0, s1) {
                    (F::I64(a, ma), F::I32(b, mb)) => direct!(a, ma, b, mb),
                    (F::I64(a, ma), F::I16(b, mb)) => direct!(a, ma, b, mb),
                    (F::I64(a, ma), F::I64(b, mb)) => direct!(a, ma, b, mb),
                    (F::I32(a, ma), F::I64(b, mb)) => direct!(a, ma, b, mb),
                    _ => {
                        #[cfg(test)]
                        obs::record_bound_pair_tile();
                        self.run_loop(
                            layout,
                            dict,
                            TwoCol(BoundColumn::bind(s0, p0), BoundColumn::bind(s1, p1)),
                        )
                    }
                }
            }
        }
    }
}

/// Opens [`FixedLayoutEmitter`] once for routing prefix `P` and runs one tile.
///
/// # Errors
///
/// Returns emitter-open, demand-fingerprint, or `T1` emission errors.
fn run_for_prefix<const RW: usize, const KW: usize, const P: usize, L: DictCountLayoutSpec<KW>>(
    layout: L,
    fixed: BoundFixedInputs<'_>,
    dict: DictInput<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    let mut exec = TileRunExecutor {
        bufs,
        emitter: sink.t1.open_fixed_emitter::<RW, KW, P>()?,
        store: sink.store,
        tile_len: dict.codes.len(),
    };
    exec.run_dict(layout, fixed, dict)
}

/// Dispatches `route_words == KW` directly and shorter prefixes out of line.
///
/// # Errors
///
/// Propagates route-validation, emitter-open, fingerprint, or emission errors.
fn dispatch_route<const RW: usize, const KW: usize, L: DictCountLayoutSpec<KW>>(
    layout: L,
    fixed: BoundFixedInputs<'_>,
    dict: DictInput<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    if sink.t1.route_words() == KW {
        return run_for_prefix::<RW, KW, KW, L>(layout, fixed, dict, bufs, sink);
    }
    dispatch_short_route::<RW, KW, L>(layout, fixed, dict, bufs, sink)
}

/// Out-of-line dispatcher for route prefixes strictly shorter than `KW`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on unsupported `route_words` or propagates execution errors.
#[cold]
#[inline(never)]
fn dispatch_short_route<const RW: usize, const KW: usize, L: DictCountLayoutSpec<KW>>(
    layout: L,
    fixed: BoundFixedInputs<'_>,
    dict: DictInput<'_>,
    bufs: &mut TileIngestBuffers,
    sink: &mut TileSink<'_, '_>,
) -> DataFusionResult<()> {
    match sink.t1.route_words() {
        0 => run_for_prefix::<RW, KW, 0, L>(layout, fixed, dict, bufs, sink),
        1 => run_for_prefix::<RW, KW, 1, L>(layout, fixed, dict, bufs, sink),
        2 => run_for_prefix::<RW, KW, 2, L>(layout, fixed, dict, bufs, sink),
        3 if KW >= 3 => run_for_prefix::<RW, KW, 3, L>(layout, fixed, dict, bufs, sink),
        4 if KW >= 4 => run_for_prefix::<RW, KW, 4, L>(layout, fixed, dict, bufs, sink),
        other => Err(bad_desc(format!(
            "unsupported route_words {other} for KW={KW}"
        ))),
    }
}
