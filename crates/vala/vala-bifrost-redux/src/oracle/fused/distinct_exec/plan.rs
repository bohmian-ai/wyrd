//! Physical descriptor and layout builder mapping [`FusedDistinctSpec`] onto
//! [`crate::oracle::engine`] (`RecordDesc`, `DistinctDesc`, `FoldDesc`,
//! `OwnerPlan`, and `KeyTieCmp`).

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use vortex::array::arrays::VarBinViewArray;
use vortex::array::{ArrayRef as VortexArrayRef, VortexSessionExecute as _};

use crate::oracle::engine::key::{CodeRepresentative, FingerprintKeys, KeyHash, KeyHashStream};
use crate::oracle::engine::owner::{dense_pays, fill_threshold};
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, ResultForm};
use crate::oracle::engine::t1::MachineFacts;
use crate::oracle::engine::topk::{KeyComponent, KeyTieCmp, KeyWordOrder};
use crate::oracle::engine::{
    DistinctDesc, FoldDesc, MINCODE_NONE, RecordDesc, SlotKind, fold_slot_between,
    record_null_seen, record_valid, set_record_null_seen, set_record_valid,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
use crate::oracle::vortex_engine::german_str::varbinview_bytes_at;
use crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictOptions;
use crate::storage::file_cache::RetainedFlatDict;

use super::extract::{
    ResolvedNumSlice, ResolvedTileCol, ResolvedTileCols, ResolvedValidity, build_hoisted_riders,
    fold_hoisted_riders_row, fold_resolved_rider_in_place, is_int_num_slice, read_int_slice_word,
};
use super::spec::{DistinctValKind, FusedDistinctSpec, is_str_group_type};

/// Maximum local dictionary/string parts per scan worker (`1 << 20`).
pub(crate) const WORKER_PART_STRIDE_SHIFT: u32 = 20;
const WORKER_PART_LOCAL_MASK: u32 = (1 << WORKER_PART_STRIDE_SHIFT) - 1;

/// Logical representation of one grouping column inside the engine word stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupColRep {
    /// Signed integer or temporal column sign-extended to `i64` (`1` key word).
    SignedI64 { col_idx: usize, key_word: usize },
    /// Unsigned integer column zero-extended to `u64` (`1` key word).
    UnsignedU64 { col_idx: usize, key_word: usize },
    /// Boolean stored as `0` / `1` (`1` key word).
    Boolean { col_idx: usize, key_word: usize },
    /// Floating-point (`Float32` widened to `f64`, or `Float64`) canonicalized (`1` key word).
    Float64 { col_idx: usize, key_word: usize },
    /// `Decimal128` stored as `[lo, hi]` (`2` key words).
    Decimal128 { col_idx: usize, key_word: usize },
    /// UTF-8 / binary / dictionary string stored as 128-bit `[fp_lo, fp_hi]`
    /// identity plus a trailing `SlotKind::MinCode` representative rider.
    Bytes {
        col_idx: usize,
        key_word: usize,
        rep_rider_idx: usize,
    },
}

impl GroupColRep {
    /// Returns the input column index in `raw_schema`.
    #[inline]
    #[must_use]
    pub(crate) const fn col_idx(self) -> usize {
        match self {
            Self::SignedI64 { col_idx, .. }
            | Self::UnsignedU64 { col_idx, .. }
            | Self::Boolean { col_idx, .. }
            | Self::Float64 { col_idx, .. }
            | Self::Decimal128 { col_idx, .. }
            | Self::Bytes { col_idx, .. } => col_idx,
        }
    }

    /// Returns the `KeyWordOrder` for tie-breaking comparison.
    #[inline]
    #[must_use]
    const fn word_order(self) -> KeyWordOrder {
        match self {
            Self::SignedI64 { .. } => KeyWordOrder::SignedI64,
            Self::UnsignedU64 { .. } | Self::Boolean { .. } | Self::Decimal128 { .. } => {
                KeyWordOrder::UnsignedU64
            }
            Self::Float64 { .. } => KeyWordOrder::Float64,
            Self::Bytes { .. } => KeyWordOrder::Fingerprint128,
        }
    }
}

/// Physical slot mapping for one ordinary rider aggregate.
#[derive(Clone, Debug)]
pub(crate) struct RiderPlan {
    /// Input column index (`None` for `COUNT(*)`).
    pub(crate) col_idx: Option<usize>,
    /// Logical rider specification.
    pub(crate) kind: RiderKind,
    /// Physical `SlotKind` inside `pair_desc` and `acc_desc`.
    pub(crate) slot_kind: SlotKind,
    /// Accumulator slot index (`2 + pair_slot_idx`).
    pub(crate) acc_slot_idx: usize,
    /// Word offset within `RiderInput::words`.
    pub(crate) rider_word_off: usize,
    /// Number of `u64` words occupied by this slot (`1` or `2` for `AvgF64`).
    pub(crate) word_len: usize,
    /// Starting bit index inside `RiderInput::valid_words` (equals `pair_slot_idx`).
    pub(crate) valid_bit: usize,
}

/// Descriptor for ordinary riders accumulated directly by group key when
/// separated from distinct pairs in [`DistinctEngineLayout`].
#[derive(Clone)]
pub(crate) struct GroupRiderPlan {
    /// Ordinary 1-round group-keyed rider record (`key_words = 2`,
    /// `slots = riders`, implicit sentinel, validity bitmap).
    pub(crate) rider_desc: RecordDesc,
    /// Ordinary rider plans matching `rider_desc.slots[0..riders.len()]`.
    pub(crate) riders: Vec<RiderPlan>,
}

/// Complete immutable engine descriptor layout derived from [`FusedDistinctSpec`].
#[derive(Clone)]
pub(crate) struct DistinctEngineLayout {
    /// Source distinct specification.
    pub(crate) spec: FusedDistinctSpec,
    /// Group column mappings in key order.
    pub(crate) group_cols: Vec<GroupColRep>,
    /// Number of `u64` group key words (`distinct.group_words`).
    pub(crate) group_words: usize,
    /// Whether `acc_desc` appends a group null-flags word after `group_words`.
    pub(crate) has_group_flags: bool,
    /// Ordinary rider plans (`0..num_riders`) carried in distinct pairs.
    pub(crate) riders: Vec<RiderPlan>,
    /// Optional separated group-local ordinary rider plan (empty `riders`).
    pub(crate) group_rider_plan: Option<Arc<GroupRiderPlan>>,
    /// Total `u64` rider words per pair record (ordinary riders + group string `MinCode` reps).
    pub(crate) total_rider_words: usize,
    /// Pair-to-accumulator fold descriptor.
    pub(crate) fold: FoldDesc,
    /// Logical group-key class for [`OwnerPlan`].
    pub(crate) group_key_kind: GroupKeyKind,
    /// Optional explicit key tie comparator for Top-K.
    pub(crate) key_cmp: Option<KeyTieCmp>,
    /// Whether any group column is UTF-8/binary/dict.
    pub(crate) has_bytes_group: bool,
    /// Whether any distinct column is `Bytes`.
    pub(crate) has_bytes_distinct: bool,
    /// Process-seeded SipHash-2-4-128 key pair.
    pub(crate) fp_keys: FingerprintKeys,
    /// Optional exact/bounded distinct group-count estimate from scan statistics.
    pub(crate) est_groups: Option<u64>,
    /// Optional estimated input row count from scan statistics.
    pub(crate) est_rows: Option<u64>,
    /// Optional bounded signed integer group-key domain `(lo, span)` for dense
    /// Round-1/Round-2 direct indexing.
    pub(crate) dense_domain: Option<(i64, u32)>,
    /// Whether `TopK` can execute natively via [`ResultForm::CountTopK`] in [`OwnerPlan`].
    pub(crate) native_count_topk: Option<(usize, usize)>,
    /// Full Top-K specification (used for fallback / ascending / secondary tie-break sorting).
    pub(crate) top_k: Option<DistinctTopKSpec>,
}

/// Maps an ordinary [`RiderKind`] to its engine [`SlotKind`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] when a rider uses an unsupported Arrow type.
fn map_rider_slot_kind(kind: &RiderKind) -> DataFusionResult<SlotKind> {
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => Ok(SlotKind::Count),
        RiderKind::Sum { output_type, .. } => match output_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Ok(SlotKind::SumI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(SlotKind::SumU64)
            }
            DataType::Float32 => Ok(SlotKind::SumF32),
            DataType::Float64 => Ok(SlotKind::SumF64),
            other => Err(DataFusionError::Plan(format!(
                "unsupported distinct rider SUM type {other:?}"
            ))),
        },
        RiderKind::Avg { .. } => Ok(SlotKind::AvgF64),
        RiderKind::Min { data_type } => match data_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Ok(SlotKind::MinI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(SlotKind::MinU64)
            }
            DataType::Float32 | DataType::Float64 => Ok(SlotKind::MinF64),
            other => Err(DataFusionError::Plan(format!(
                "unsupported distinct rider MIN type {other:?}"
            ))),
        },
        RiderKind::Max { data_type } => match data_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Ok(SlotKind::MaxI64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(SlotKind::MaxU64)
            }
            DataType::Float32 | DataType::Float64 => Ok(SlotKind::MaxF64),
            other => Err(DataFusionError::Plan(format!(
                "unsupported distinct rider MAX type {other:?}"
            ))),
        },
    }
}

/// Classifies one Arrow group column into [`GroupColRep`] and its word count.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] for unsupported group key types.
fn classify_group_col(
    col_idx: usize,
    dt: &DataType,
    key_word: usize,
    next_rep_rider: &mut usize,
) -> DataFusionResult<(GroupColRep, usize)> {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    match logical {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => Ok((GroupColRep::SignedI64 { col_idx, key_word }, 1)),
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Ok((GroupColRep::UnsignedU64 { col_idx, key_word }, 1))
        }
        DataType::Boolean => Ok((GroupColRep::Boolean { col_idx, key_word }, 1)),
        DataType::Float32 | DataType::Float64 => {
            Ok((GroupColRep::Float64 { col_idx, key_word }, 1))
        }
        DataType::Decimal128(_, _) => Ok((GroupColRep::Decimal128 { col_idx, key_word }, 2)),
        other if is_str_group_type(other) => {
            let rep_rider_idx = *next_rep_rider;
            *next_rep_rider += 1;
            Ok((
                GroupColRep::Bytes {
                    col_idx,
                    key_word,
                    rep_rider_idx,
                },
                2,
            ))
        }
        other => Err(DataFusionError::Plan(format!(
            "unsupported distinct group key type {other:?}"
        ))),
    }
}

/// Builds the [`KeyTieCmp`] descriptor matching `group_cols` and trailing null
/// `flags_word`.
fn build_key_tie_cmp(group_cols: &[GroupColRep], group_words: usize) -> Option<KeyTieCmp> {
    if group_cols.is_empty() {
        return None;
    }
    let mut comps = Vec::with_capacity(group_cols.len());
    for (g_idx, &rep) in group_cols.iter().enumerate() {
        let null_bit = u16::try_from(g_idx).ok();
        match rep {
            GroupColRep::Decimal128 { .. } => {
                comps.push(KeyComponent {
                    order: KeyWordOrder::UnsignedU64,
                    null_bit,
                });
                comps.push(KeyComponent {
                    order: KeyWordOrder::UnsignedU64,
                    null_bit,
                });
            }
            other => {
                comps.push(KeyComponent {
                    order: other.word_order(),
                    null_bit,
                });
            }
        }
    }
    KeyTieCmp::try_composite(&comps, Some(group_words)).ok()
}

/// Builds the accumulator and distinct descriptors for one layout.
fn build_acc_and_distinct_desc(
    group_cols: &[GroupColRep],
    group_words: usize,
    arg_words: usize,
    pair_slots: &[SlotKind],
    tags: usize,
    flags_word: usize,
    has_validity: bool,
) -> DataFusionResult<(RecordDesc, DistinctDesc)> {
    let has_group_flags = !group_cols.is_empty();
    let acc_key_words = if has_group_flags { group_words + 1 } else { 0 };
    let mut acc_slots = Vec::with_capacity(2 + pair_slots.len() + (tags - 1));
    acc_slots.push(SlotKind::Count);
    acc_slots.push(SlotKind::Count);
    acc_slots.extend_from_slice(pair_slots);
    let mut count_slots = Vec::with_capacity(tags);
    count_slots.push(1);
    for _ in 1..tags {
        count_slots.push(acc_slots.len());
        acc_slots.push(SlotKind::Count);
    }
    let acc_desc = RecordDesc::try_new(
        acc_key_words,
        acc_key_words,
        &acc_slots,
        Some(0),
        has_validity,
    )?;
    let distinct_desc = DistinctDesc {
        group_words,
        argument_words: arg_words,
        tags,
        flags_word: Some(flags_word),
        null_argument_bit: u32::try_from(group_cols.len()).ok(),
        count_slots: Arc::from(count_slots),
    };
    Ok((acc_desc, distinct_desc))
}

/// Compiled rider metadata and slot descriptors returned by [`build_rider_plans`].
struct CompiledRiders {
    riders: Vec<RiderPlan>,
    pair_slots: Vec<SlotKind>,
    total_rider_words: usize,
}

/// Compiles non-representative riders and trailing string representative slots
/// into [`CompiledRiders`].
fn build_rider_plans(
    spec: &FusedDistinctSpec,
    next_rep_rider: usize,
) -> DataFusionResult<CompiledRiders> {
    let mut pair_slots = Vec::with_capacity(next_rep_rider);
    let mut riders = Vec::with_capacity(spec.riders.len());
    let mut rider_word_off = 0_usize;
    for (idx, r) in spec.riders.iter().enumerate() {
        let slot_kind = map_rider_slot_kind(&r.kind)?;
        let word_len = slot_kind.words();
        pair_slots.push(slot_kind);
        riders.push(RiderPlan {
            col_idx: r.col_idx,
            kind: r.kind.clone(),
            slot_kind,
            acc_slot_idx: 2 + idx,
            rider_word_off,
            word_len,
            valid_bit: idx,
        });
        rider_word_off += word_len;
    }
    for _rep_idx in spec.riders.len()..next_rep_rider {
        pair_slots.push(SlotKind::MinCode);
        rider_word_off += 1;
    }
    Ok(CompiledRiders {
        riders,
        pair_slots,
        total_rider_words: rider_word_off,
    })
}

/// Classifies group columns and resolves whether ordinary riders separate
/// from distinct pairs.
fn classify_group_cols(
    spec: &FusedDistinctSpec,
    separate_group_riders: bool,
) -> DataFusionResult<(Vec<GroupColRep>, usize, usize, bool)> {
    let mut group_cols = Vec::with_capacity(spec.group_cols.len());
    let mut group_words = 0_usize;
    let can_separate_base = separate_group_riders
        && !spec.output_mode.is_partial()
        && !spec.riders.is_empty()
        && spec.group_cols.len() == 1;
    let mut next_rep_rider = if can_separate_base {
        0
    } else {
        spec.riders.len()
    };
    for &(col_idx, ref dt) in &spec.group_cols {
        let (rep, w) = classify_group_col(col_idx, dt, group_words, &mut next_rep_rider)?;
        group_cols.push(rep);
        group_words += w;
    }
    let can_separate = can_separate_base
        && matches!(
            group_cols.as_slice(),
            [GroupColRep::SignedI64 { .. } | GroupColRep::UnsignedU64 { .. }]
        );
    if can_separate_base && !can_separate {
        next_rep_rider = spec.riders.len();
        group_cols.clear();
        group_words = 0;
        for &(col_idx, ref dt) in &spec.group_cols {
            let (rep, w) = classify_group_col(col_idx, dt, group_words, &mut next_rep_rider)?;
            group_cols.push(rep);
            group_words += w;
        }
    }
    Ok((group_cols, group_words, next_rep_rider, can_separate))
}

impl DistinctEngineLayout {
    /// Compiles [`FusedDistinctSpec`] and optional [`DistinctTopKSpec`] into
    /// validated engine descriptors with ordinary riders carried on pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if any column type, rider kind, or
    /// descriptor invariant is unsupported.
    pub(crate) fn try_new(
        spec: &FusedDistinctSpec,
        top_k: Option<DistinctTopKSpec>,
        group_routed: bool,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_rider_mode(spec, top_k, group_routed, false)
    }

    /// Compiles [`FusedDistinctSpec`] and optional [`DistinctTopKSpec`] into
    /// validated engine descriptors, optionally separating group-local
    /// ordinary riders from distinct pairs when eligible.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if any column type, rider kind, or
    /// descriptor invariant is unsupported.
    pub(crate) fn try_new_with_rider_mode(
        spec: &FusedDistinctSpec,
        top_k: Option<DistinctTopKSpec>,
        group_routed: bool,
        separate_group_riders: bool,
    ) -> DataFusionResult<Self> {
        let (group_cols, group_words, next_rep_rider, can_separate) =
            classify_group_cols(spec, separate_group_riders)?;
        let has_group_flags = !group_cols.is_empty();
        let has_bytes_group = group_cols
            .iter()
            .any(|g| matches!(g, GroupColRep::Bytes { .. }));
        let has_bytes_distinct = spec
            .distincts
            .iter()
            .any(|d| d.val_kind == DistinctValKind::Bytes);

        let tags = spec.distincts.len().max(1);
        let tag_words = usize::from(tags > 1);
        let arg_words = if has_bytes_distinct { 2 } else { 1 };
        let flags_word = group_words + tag_words + arg_words;
        let pair_key_words = flags_word + 1;
        let pair_route_words = if group_words > 0 && group_routed {
            group_words
        } else {
            pair_key_words
        };

        let compiled = build_rider_plans(spec, next_rep_rider)?;
        let (riders, group_rider_plan, pair_slots, rider_word_off) = if can_separate {
            let slot_kinds: Vec<SlotKind> = compiled.riders.iter().map(|r| r.slot_kind).collect();
            let rider_desc = RecordDesc::try_new(2, 2, &slot_kinds, None, true)?;
            let plan = Arc::new(GroupRiderPlan {
                rider_desc,
                riders: compiled.riders,
            });
            (Vec::new(), Some(plan), Vec::new(), 0_usize)
        } else {
            (
                compiled.riders,
                None,
                compiled.pair_slots,
                compiled.total_rider_words,
            )
        };

        let has_validity = !pair_slots.is_empty();
        let pair_desc = RecordDesc::try_new(
            pair_key_words,
            pair_route_words,
            &pair_slots,
            None,
            has_validity,
        )?;

        let (acc_desc, distinct_desc) = build_acc_and_distinct_desc(
            &group_cols,
            group_words,
            arg_words,
            &pair_slots,
            tags,
            flags_word,
            has_validity,
        )?;
        let fold = FoldDesc::try_distinct(pair_desc, acc_desc, distinct_desc)?;
        let group_key_kind = match group_cols.as_slice() {
            [GroupColRep::SignedI64 { .. }] => GroupKeyKind::SignedInt,
            [GroupColRep::UnsignedU64 { .. } | GroupColRep::Boolean { .. }] => {
                GroupKeyKind::UnsignedInt
            }
            [GroupColRep::Float64 { .. }] => GroupKeyKind::Float,
            [GroupColRep::Bytes { .. }] => GroupKeyKind::Bytes,
            _ => GroupKeyKind::Composite,
        };
        let key_cmp = build_key_tie_cmp(&group_cols, group_words);
        let native_count_topk = Self::resolve_native_topk(
            top_k,
            &fold,
            &riders,
            &group_cols,
            has_bytes_group,
            spec.output_mode.is_partial(),
        );

        Ok(Self {
            spec: spec.clone(),
            group_cols,
            group_words,
            has_group_flags,
            riders,
            group_rider_plan,
            total_rider_words: rider_word_off,
            fold,
            group_key_kind,
            key_cmp,
            has_bytes_group,
            has_bytes_distinct,
            fp_keys: FingerprintKeys::process(),
            est_groups: None,
            est_rows: None,
            dense_domain: None,
            native_count_topk,
            top_k,
        })
    }

    /// Attaches estimated input row count hint.
    #[must_use]
    pub(crate) fn with_est_rows(mut self, est_rows: Option<u64>) -> Self {
        self.est_rows = est_rows;
        self
    }

    /// Returns the active ordinary rider plans (carried on pairs or separated by group).
    #[inline]
    #[must_use]
    pub(crate) fn effective_riders(&self) -> &[RiderPlan] {
        match &self.group_rider_plan {
            Some(grp) => &grp.riders,
            None => &self.riders,
        }
    }

    /// Returns the riders physically carried on distinct pair records (`&[]`
    /// when ordinary riders are accumulated in the separated group-rider table).
    #[inline]
    #[must_use]
    pub(crate) fn carried_riders(&self) -> &[RiderPlan] {
        if self.group_rider_plan.is_some() {
            &[]
        } else {
            &self.riders
        }
    }

    /// Attaches scan-derived distinct group-count and dense integer-domain
    /// hints without altering the `try_new` signature.
    #[must_use]
    pub(crate) fn with_domain_hints(
        mut self,
        est_groups: Option<u64>,
        dense_domain: Option<(i64, u32)>,
    ) -> Self {
        self.est_groups = est_groups;
        self.dense_domain = dense_domain;
        self
    }

    /// Determines whether `top_k` maps directly onto [`ResultForm::CountTopK`].
    fn resolve_native_topk(
        top_k: Option<DistinctTopKSpec>,
        fold: &FoldDesc,
        riders: &[RiderPlan],
        group_cols: &[GroupColRep],
        has_bytes_group: bool,
        is_partial: bool,
    ) -> Option<(usize, usize)> {
        let tk = top_k?;
        if is_partial || tk.offset > 0 || !tk.descending || group_cols.is_empty() {
            return None;
        }
        if let Some((sec_desc, sec_nulls_first)) = tk.key_tie_break
            && (sec_desc || sec_nulls_first || has_bytes_group)
        {
            return None;
        }
        let count_slot = match tk.order_by {
            DistinctTopKOrderBy::DistinctCount(d_idx) => {
                fold.distinct.as_ref()?.count_slots.get(d_idx).copied()?
            }
            DistinctTopKOrderBy::Rider(r_idx) => {
                let r = riders.get(r_idx)?;
                if r.slot_kind != SlotKind::Count {
                    return None;
                }
                r.acc_slot_idx
            }
        };
        Some((tk.keep_count(), count_slot))
    }

    /// Returns the [`ResultForm`] for final group output.
    #[inline]
    #[must_use]
    pub(crate) fn final_result_form(&self) -> ResultForm {
        match self.native_count_topk {
            Some((k, count_slot)) => ResultForm::CountTopK { k, count_slot },
            None => ResultForm::Runs,
        }
    }

    /// Builds an [`OwnerPlan`] for a two-round owner over `pbits` partitions.
    #[must_use]
    pub(crate) fn two_round_owner_plan(
        &self,
        groups: usize,
        rows: Option<u64>,
        pbits: u8,
        owners: usize,
    ) -> OwnerPlan {
        let is_runs = matches!(self.final_result_form(), ResultForm::Runs);
        let dense = if self.group_key_kind == GroupKeyKind::SignedInt && self.group_words == 1 {
            self.dense_domain
                .map(|(lo, span)| crate::oracle::engine::region::DensePlan {
                    lo,
                    span,
                    rider_entries: self.fold.record.riding_slots(),
                })
        } else {
            None
        };
        OwnerPlan {
            fold: self.fold.clone(),
            group_key: self.group_key_kind,
            groups,
            rows,
            pbits,
            result: self.final_result_form(),
            dense,
            owners: owners.max(1),
            table_cap_override: None,
            key_cmp: if is_runs { None } else { self.key_cmp.clone() },
        }
    }

    /// Builds an [`OwnerPlan`] for a one-round [`FoldDesc::ordinary`] pass.
    #[must_use]
    pub(crate) fn one_round_owner_plan(
        &self,
        desc: RecordDesc,
        groups: usize,
        rows: Option<u64>,
        pbits: u8,
        result: ResultForm,
        owners: usize,
    ) -> OwnerPlan {
        let is_runs = matches!(result, ResultForm::Runs);
        let group_key = if is_runs {
            GroupKeyKind::UnsignedInt
        } else {
            self.group_key_kind
        };
        let key_cmp = if is_runs { None } else { self.key_cmp.clone() };
        OwnerPlan {
            fold: FoldDesc::ordinary(desc),
            group_key,
            groups,
            rows,
            pbits,
            result,
            dense: None,
            owners: owners.max(1),
            table_cap_override: None,
            key_cmp,
        }
    }

    /// Returns the host-detected machine facts used for `T1` open sizing.
    #[inline]
    #[must_use]
    pub(crate) fn machine_facts() -> MachineFacts {
        crate::oracle::engine::front_light::detect_host_machine_facts()
    }

    /// Word-aligns a requested byte size up to 64-byte cache-line alignment.
    #[inline]
    #[must_use]
    pub(crate) const fn align_u64_words_len(bytes: usize) -> usize {
        bytes.div_ceil(64) * 8
    }
}

/// Backing storage for one registered dictionary or raw byte part referenced
/// by [`CodeRepresentative`] during output emission.
pub(crate) enum TextPart {
    /// Retained flat dictionary values (zero ingest-time string decoding).
    FlatDict(RetainedFlatDict),
    /// Direct zero-copy Vortex `VarBinView` dictionary values array.
    DirectVarBinView(VarBinViewArray),
    /// Backed by cached hash-only front-coded restart-block entry decoding.
    FrontCoded(Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>),
    /// Unexpanded front-coded or general Vortex dictionary `values` array;
    /// decoded lazily ONLY for winning output codes.
    LazyVortexDict {
        values: VortexArrayRef,
        session: vortex::session::VortexSession,
    },
    /// Worker-local append-only byte arena for non-dictionary string/binary
    /// columns, tracking `(start, len)` offsets per entry.
    RawBytes {
        offsets: Vec<(u32, u32)>,
        data: Vec<u8>,
    },
}

impl TextPart {
    /// Resolves raw bytes for `code` inside this part.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `code` is out of bounds or
    /// lazy dictionary decoding fails.
    pub(crate) fn resolve_bytes(&self, code: u32) -> DataFusionResult<&[u8]> {
        let idx = usize::try_from(code)
            .map_err(|_| DataFusionError::Execution(format!("code {code} exceeds usize")))?;
        match self {
            Self::FlatDict(dict) => dict.flat().get_bytes(code).ok_or_else(|| {
                DataFusionError::Execution(format!("flat dict code {idx} out of bounds"))
            }),
            Self::DirectVarBinView(view) => {
                if idx < view.len() {
                    Ok(varbinview_bytes_at(view, idx))
                } else {
                    Err(DataFusionError::Execution(format!(
                        "direct varbinview dict code {idx} out of bounds"
                    )))
                }
            }
            Self::RawBytes { offsets, data } => {
                let &(start, len) = offsets.get(idx).ok_or_else(|| {
                    DataFusionError::Execution(format!("raw bytes code {idx} out of bounds"))
                })?;
                let s = start as usize;
                let e = s + len as usize;
                data.get(s..e).ok_or_else(|| {
                    DataFusionError::Execution("raw bytes slice out of bounds".to_owned())
                })
            }
            Self::FrontCoded(_) | Self::LazyVortexDict { .. } => Err(DataFusionError::Internal(
                "lazy or front-coded Vortex dict requires owned resolution".to_owned(),
            )),
        }
    }

    /// Resolves bytes for `code` into an owned `Vec<u8>` or borrowed slice via
    /// callback so lazy front-coded dictionaries decode only winning rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if decoding or bounds fail.
    pub(crate) fn with_resolved_bytes<R>(
        &self,
        code: u32,
        f: impl FnOnce(&[u8]) -> DataFusionResult<R>,
    ) -> DataFusionResult<R> {
        match self {
            Self::FrontCoded(entry) => {
                let mut scratch = entry.resolution_scratch();
                let mut f_opt = Some(f);
                let mut out: Option<DataFusionResult<R>> = None;
                entry.with_resolved_entry_bytes(code, &mut scratch, |opt| {
                    if let Some(bs) = opt
                        && let Some(cb) = f_opt.take()
                    {
                        out = Some(cb(bs));
                    }
                })?;
                out.unwrap_or_else(|| {
                    Err(DataFusionError::Execution(format!(
                        "front-coded dictionary code {code} is null or out of bounds"
                    )))
                })
            }
            Self::LazyVortexDict { values, session } => {
                let idx = usize::try_from(code).unwrap_or(usize::MAX);
                if idx >= values.len() {
                    return Err(DataFusionError::Execution(format!(
                        "lazy dictionary code {code} out of bounds"
                    )));
                }
                let mut ctx = session.create_execution_ctx();
                let sliced = values
                    .slice(idx..idx + 1)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let vbv = sliced
                    .execute::<VarBinViewArray>(&mut ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                f(varbinview_bytes_at(&vbv, 0))
            }
            other => {
                let bytes = other.resolve_bytes(code)?;
                f(bytes)
            }
        }
    }
}

/// Per-worker registry of [`TextPart`]s producing packed `(worker_idx << 20) | local_idx`
/// part IDs with zero cross-worker locking.
pub(crate) struct WorkerTextRegistry {
    worker_idx: u32,
    parts: Vec<TextPart>,
    raw_part_idx: Option<u32>,
    heap_bytes: usize,
}

impl WorkerTextRegistry {
    /// Creates a new registry for `worker_idx`.
    #[must_use]
    pub(crate) const fn new(worker_idx: u32) -> Self {
        Self {
            worker_idx,
            parts: Vec::new(),
            raw_part_idx: None,
            heap_bytes: 0,
        }
    }

    /// Returns tracked heap bytes retained by raw byte arenas in this registry.
    #[inline]
    #[must_use]
    pub(crate) const fn heap_bytes(&self) -> usize {
        self.heap_bytes
    }

    /// Registers a dictionary part and returns its global `part_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if local part count
    /// exceeds [`WORKER_PART_LOCAL_MASK`].
    pub(crate) fn push_part(&mut self, part: TextPart) -> DataFusionResult<u32> {
        let local = u32::try_from(self.parts.len())
            .ok()
            .filter(|&n| n <= WORKER_PART_LOCAL_MASK)
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(
                    "worker text part count exceeded 20-bit part_id space".to_owned(),
                )
            })?;
        self.parts.push(part);
        Ok((self.worker_idx << WORKER_PART_STRIDE_SHIFT) | local)
    }

    /// Appends non-dictionary bytes into the worker's [`TextPart::RawBytes`] part
    /// and returns a packed [`CodeRepresentative`] word.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if part allocation or offset range overflows.
    pub(crate) fn intern_raw_bytes(&mut self, bytes: &[u8]) -> DataFusionResult<u64> {
        let local_idx = if let Some(idx) = self.raw_part_idx {
            idx
        } else {
            let global_id = self.push_part(TextPart::RawBytes {
                offsets: Vec::new(),
                data: Vec::new(),
            })?;
            let local = global_id & WORKER_PART_LOCAL_MASK;
            self.raw_part_idx = Some(local);
            local
        };
        let TextPart::RawBytes { offsets, data } = &mut self.parts[local_idx as usize] else {
            return Err(DataFusionError::Internal(
                "expected RawBytes text part".to_owned(),
            ));
        };
        let old_cap_bytes = offsets
            .capacity()
            .saturating_mul(size_of::<(u32, u32)>())
            .saturating_add(data.capacity());
        let start = u32::try_from(data.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted("worker raw text arena exceeded 4 GiB".to_owned())
        })?;
        let len = u32::try_from(bytes.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted("string entry exceeded 4 GiB".to_owned())
        })?;
        let code = u32::try_from(offsets.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "worker raw text entry count exceeded u32".to_owned(),
            )
        })?;
        data.extend_from_slice(bytes);
        offsets.push((start, len));
        let new_cap_bytes = offsets
            .capacity()
            .saturating_mul(size_of::<(u32, u32)>())
            .saturating_add(data.capacity());
        self.heap_bytes = self
            .heap_bytes
            .saturating_sub(old_cap_bytes)
            .saturating_add(new_cap_bytes);
        let global_part = (self.worker_idx << WORKER_PART_STRIDE_SHIFT) | local_idx;
        Ok(CodeRepresentative::new(global_part, code).word())
    }

    /// Consumes this worker's part list for cross-worker output resolution.
    #[must_use]
    pub(crate) fn into_parts(self) -> Vec<TextPart> {
        self.parts
    }
}

/// Resolves a [`CodeRepresentative`] word across all workers' part tables.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `word == MINCODE_NONE` or the
/// referenced worker/part/code is out of bounds.
pub(crate) fn with_resolved_rep_bytes<R>(
    worker_parts: &[Vec<TextPart>],
    rep_word: u64,
    f: impl FnOnce(&[u8]) -> DataFusionResult<R>,
) -> DataFusionResult<R> {
    if rep_word == MINCODE_NONE {
        return Err(DataFusionError::Execution(
            "cannot resolve MINCODE_NONE representative".to_owned(),
        ));
    }
    let rep = CodeRepresentative::from_word(rep_word);
    let worker_idx = (rep.part() >> WORKER_PART_STRIDE_SHIFT) as usize;
    let local_idx = (rep.part() & WORKER_PART_LOCAL_MASK) as usize;
    let part = worker_parts
        .get(worker_idx)
        .and_then(|parts| parts.get(local_idx))
        .ok_or_else(|| {
            DataFusionError::Execution(format!(
                "representative part ({worker_idx}, {local_idx}) out of bounds"
            ))
        })?;
    part.with_resolved_bytes(rep.code(), f)
}

/// Builds the canonical [`PreparedDictOptions`] using process-seeded
/// [`FingerprintKeys`].
#[inline]
#[must_use]
pub(crate) fn distinct_dict_options<'a>(
    fp_keys: FingerprintKeys,
    front_coded: bool,
    pool: Option<&'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    cancel: Option<&'a tokio_util::sync::CancellationToken>,
) -> PreparedDictOptions<'a> {
    let mut opts = PreparedDictOptions::new(fp_keys, true, false, front_coded);
    if let Some(p) = pool {
        opts = opts.with_pool(p);
    }
    if let Some(c) = cancel {
        opts = opts.with_cancel(c);
    }
    opts
}

/// Backing storage for [`GroupRiderTable`].
enum GroupRiderStorage {
    /// Direct-indexed dense array for small bounded signed-integer domains
    /// (`slot span` holds SQL `NULL`).
    Dense {
        lo: i64,
        span: usize,
        slots: Vec<u64>,
    },
    /// Open-addressed hash table keyed by `[group_word, group_flag]`.
    Hash {
        cap: usize,
        len: usize,
        slots: Vec<u64>,
    },
}

impl GroupRiderStorage {
    #[inline]
    fn slots(&self) -> &[u64] {
        match self {
            Self::Dense { slots, .. } | Self::Hash { slots, .. } => slots,
        }
    }

    #[inline]
    fn slots_mut(&mut self) -> &mut [u64] {
        match self {
            Self::Dense { slots, .. } | Self::Hash { slots, .. } => slots,
        }
    }
}

/// Per-worker reservation-backed group-rider accumulator for separated
/// low-cardinality single-integer grouped `COUNT(DISTINCT)`.
pub(crate) struct GroupRiderTable {
    plan: Arc<GroupRiderPlan>,
    group_col: GroupColRep,
    rw: usize,
    sentinel: usize,
    v_off: usize,
    null_seen_mask: u64,
    pool: Arc<dyn MemoryPool>,
    storage: GroupRiderStorage,
    res: FusedReservation,
}

impl GroupRiderTable {
    /// Maximum span (`65,536`) and dense byte size (`2 MiB`) for per-worker
    /// direct dense group-rider indexing before using the bounded hash table.
    const MAX_WORKER_DENSE_SPAN: u32 = 65_536;
    const MAX_WORKER_DENSE_BYTES: usize = 2 << 20;

    /// Opens a worker group-rider table when `layout.group_rider_plan` is set.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses even
    /// the minimum hash table reservation.
    pub(crate) fn try_open(
        layout: &DistinctEngineLayout,
        worker_idx: usize,
        worker_count: usize,
        est_groups: u64,
        est_rows: u64,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<Self>> {
        let Some(plan_ref) = layout.group_rider_plan.as_ref() else {
            return Ok(None);
        };
        let plan = Arc::clone(plan_ref);
        let group_col = layout.group_cols[0];
        let rw = plan.rider_desc.words();
        let sentinel = plan.rider_desc.sentinel();
        let v_off = plan.rider_desc.validity.ok_or_else(|| {
            DataFusionError::Internal("group rider desc missing validity".to_owned())
        })?;
        let byte_idx = plan.rider_desc.slots.len().div_ceil(8);
        let null_seen_mask = 1_u64 << ((byte_idx % 8) * 8);

        let mut res = FusedReservation::new(format!("DistinctGroupRiders[{worker_idx}]"), pool);
        let storage = if let Some(dense) = Self::try_open_dense(
            layout,
            group_col,
            rw,
            worker_count,
            est_rows,
            pool,
            &mut res,
        ) {
            dense
        } else {
            Self::open_hash(rw, est_groups, pool, &mut res)?
        };
        Ok(Some(Self {
            plan,
            group_col,
            rw,
            sentinel,
            v_off,
            null_seen_mask,
            pool: Arc::clone(pool),
            storage,
            res,
        }))
    }

    /// Attempts dense direct-indexed backing when `dense_domain` fits worker grant.
    fn try_open_dense(
        layout: &DistinctEngineLayout,
        group_col: GroupColRep,
        rw: usize,
        worker_count: usize,
        est_rows: u64,
        pool: &Arc<dyn MemoryPool>,
        res: &mut FusedReservation,
    ) -> Option<GroupRiderStorage> {
        let (lo, span_u32) = layout.dense_domain?;
        if !matches!(group_col, GroupColRep::SignedI64 { .. })
            || span_u32 == 0
            || span_u32 > Self::MAX_WORKER_DENSE_SPAN
        {
            return None;
        }
        let span = span_u32 as usize;
        let slot_count = span + 1;
        let rec_bytes = rw * 8;
        let dense_bytes = slot_count.saturating_mul(rec_bytes);
        if dense_bytes > Self::MAX_WORKER_DENSE_BYTES {
            return None;
        }
        let avail = match pool.memory_limit() {
            MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
            MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
        };
        let worker_grant = avail / worker_count.max(1);
        if !dense_pays(
            slot_count as u64,
            rec_bytes as u64,
            est_rows.max(1),
            worker_grant as u64,
        ) || res.sync_exact(dense_bytes).is_err()
        {
            let _ = res.sync_exact(0);
            return None;
        }
        let total_words = slot_count * rw;
        let mut slots = Vec::new();
        if slots.try_reserve_exact(total_words).is_err() {
            let _ = res.sync_exact(0);
            return None;
        }
        slots.resize(total_words, 0);
        let actual = slots.capacity().saturating_mul(8);
        if actual > res.reserved() && res.sync_exact(actual).is_err() {
            drop(slots);
            let _ = res.sync_exact(0);
            return None;
        }
        Some(GroupRiderStorage::Dense { lo, span, slots })
    }

    /// Opens an open-addressed hash table backing with pool-pressure backoff.
    fn open_hash(
        rw: usize,
        est_groups: u64,
        pool: &Arc<dyn MemoryPool>,
        res: &mut FusedReservation,
    ) -> DataFusionResult<GroupRiderStorage> {
        let rec_bytes = rw * 8;
        let mut cap = usize::try_from(est_groups.max(16))
            .unwrap_or(65_536)
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(65_536)
            .clamp(64, 131_072);
        let avail = match pool.memory_limit() {
            MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
            MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
        };
        while cap > 8 && cap.saturating_mul(rec_bytes) > avail {
            cap /= 2;
        }
        loop {
            match res.sync_exact(cap.saturating_mul(rec_bytes)) {
                Ok(()) => break,
                Err(DataFusionError::ResourcesExhausted(_)) if cap > 8 => {
                    cap /= 2;
                }
                Err(err) => return Err(err),
            }
        }
        let total_words = cap * rw;
        let mut slots = Vec::new();
        slots.try_reserve_exact(total_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("group rider hash alloc failed: {e}"))
        })?;
        slots.resize(total_words, 0);
        let actual = slots.capacity().saturating_mul(8);
        if actual > res.reserved() {
            res.sync_exact(actual)?;
        }
        Ok(GroupRiderStorage::Hash { cap, len: 0, slots })
    }

    /// Returns the number of ordinary riders tracked per group.
    #[inline]
    #[must_use]
    pub(crate) fn num_riders(&self) -> usize {
        self.plan.riders.len()
    }

    /// Returns the [`RecordDesc`] of records stored in this table.
    #[inline]
    #[must_use]
    pub(crate) fn rider_desc(&self) -> &RecordDesc {
        &self.plan.rider_desc
    }

    #[inline]
    fn hash_group_key(g_word: u64, g_flag: u64) -> KeyHash {
        let mut s = KeyHashStream::new(2);
        s.push(g_word);
        s.push(g_flag);
        s.finish()
    }

    /// Spills dense storage into an open-addressed hash table on out-of-domain key.
    fn spill_dense_to_hash(&mut self) -> DataFusionResult<()> {
        let GroupRiderStorage::Dense {
            span: _,
            slots: old_slots,
            ..
        } = &mut self.storage
        else {
            return Ok(());
        };
        let rw = self.rw;
        let sentinel = self.sentinel;
        let count = old_slots
            .chunks_exact(rw)
            .filter(|rec| rec[sentinel] != 0)
            .count();
        let new_cap = count.saturating_mul(2).max(64).next_power_of_two();
        let new_words = new_cap.checked_mul(rw).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("group rider spill size overflow".to_owned())
        })?;
        let mut grow_res = FusedReservation::new("DistinctGroupRidersSpill", &self.pool);
        grow_res.sync_exact(new_words.saturating_mul(8))?;
        let mut new_slots = Vec::new();
        new_slots.try_reserve_exact(new_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("group rider spill alloc failed: {e}"))
        })?;
        new_slots.resize(new_words, 0);
        let actual = new_slots.capacity().saturating_mul(8);
        if actual > grow_res.reserved() {
            grow_res.sync_exact(actual)?;
        }
        Self::rehash_into(old_slots, &mut new_slots, new_cap, rw, sentinel);
        self.storage = GroupRiderStorage::Hash {
            cap: new_cap,
            len: count,
            slots: new_slots,
        };
        self.res = grow_res;
        Ok(())
    }

    /// Doubles hash table capacity under a live temporary [`FusedReservation`].
    fn grow_hash(&mut self) -> DataFusionResult<()> {
        let GroupRiderStorage::Hash { cap, len, slots } = &self.storage else {
            return Ok(());
        };
        let rw = self.rw;
        let sentinel = self.sentinel;
        let new_cap = cap.checked_mul(2).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("group rider hash capacity overflow".to_owned())
        })?;
        let new_words = new_cap.checked_mul(rw).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("group rider hash word overflow".to_owned())
        })?;
        let mut grow_res = FusedReservation::new("DistinctGroupRidersGrow", &self.pool);
        grow_res.sync_exact(new_words.saturating_mul(8))?;
        let mut new_slots = Vec::new();
        new_slots.try_reserve_exact(new_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("group rider grow alloc failed: {e}"))
        })?;
        new_slots.resize(new_words, 0);
        let actual = new_slots.capacity().saturating_mul(8);
        if actual > grow_res.reserved() {
            grow_res.sync_exact(actual)?;
        }
        Self::rehash_into(slots, &mut new_slots, new_cap, rw, sentinel);
        let kept_len = *len;
        self.storage = GroupRiderStorage::Hash {
            cap: new_cap,
            len: kept_len,
            slots: new_slots,
        };
        self.res = grow_res;
        Ok(())
    }

    /// Rehashes all occupied records from `src` into `dst[..new_cap * rw]`.
    fn rehash_into(src: &[u64], dst: &mut [u64], new_cap: usize, rw: usize, sentinel: usize) {
        let cap_bits = new_cap.trailing_zeros();
        let mask = new_cap - 1;
        for rec in src.chunks_exact(rw) {
            if rec[sentinel] == 0 {
                continue;
            }
            let mut slot = Self::hash_group_key(rec[0], rec[1]).home(cap_bits, 0);
            for _ in 0..new_cap {
                let off = slot * rw;
                if dst[off + sentinel] == 0 {
                    dst[off..off + rw].copy_from_slice(rec);
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
    }

    /// Resolves or opens the slot word offset for `(g_word, g_flag)`, returning
    /// `(word_offset, is_new_slot, storage_reallocated)`.
    fn slot_mut_for(&mut self, g_word: u64, g_flag: u64) -> DataFusionResult<(usize, bool, bool)> {
        let mut realloc = false;
        if let GroupRiderStorage::Dense { lo, span, slots } = &mut self.storage {
            if g_flag != 0 {
                let off = *span * self.rw;
                let is_new = slots[off + self.sentinel] == 0;
                if is_new {
                    slots[off] = g_word;
                    slots[off + 1] = g_flag;
                    slots[off + self.sentinel] = 1;
                }
                return Ok((off, is_new, false));
            }
            let ri_u64 = i64::from_ne_bytes(g_word.to_ne_bytes())
                .wrapping_sub(*lo)
                .cast_unsigned();
            if let Ok(ri) = usize::try_from(ri_u64)
                && ri < *span
            {
                let off = ri * self.rw;
                let is_new = slots[off + self.sentinel] == 0;
                if is_new {
                    slots[off] = g_word;
                    slots[off + 1] = g_flag;
                    slots[off + self.sentinel] = 1;
                }
                return Ok((off, is_new, false));
            }
            self.spill_dense_to_hash()?;
            realloc = true;
        }
        if let GroupRiderStorage::Hash { cap, slots, .. } = &self.storage {
            let cap_bits = cap.trailing_zeros();
            let mask = *cap - 1;
            let mut slot = Self::hash_group_key(g_word, g_flag).home(cap_bits, 0);
            for _ in 0..*cap {
                let off = slot * self.rw;
                if slots[off + self.sentinel] == 0 {
                    break;
                }
                if slots[off] == g_word && slots[off + 1] == g_flag {
                    return Ok((off, false, realloc));
                }
                slot = (slot + 1) & mask;
            }
        }
        if let GroupRiderStorage::Hash { cap, len, .. } = &self.storage
            && *len >= fill_threshold(*cap)
        {
            self.grow_hash()?;
            realloc = true;
        }
        let GroupRiderStorage::Hash { cap, len, slots } = &mut self.storage else {
            return Err(DataFusionError::Internal(
                "expected Hash group rider storage".to_owned(),
            ));
        };
        let cap_bits = cap.trailing_zeros();
        let mask = *cap - 1;
        let mut slot = Self::hash_group_key(g_word, g_flag).home(cap_bits, 0);
        for _ in 0..*cap {
            let off = slot * self.rw;
            if slots[off + self.sentinel] == 0 {
                slots[off] = g_word;
                slots[off + 1] = g_flag;
                slots[off + self.sentinel] = 1;
                *len += 1;
                return Ok((off, true, realloc));
            }
            if slots[off] == g_word && slots[off + 1] == g_flag {
                return Ok((off, false, realloc));
            }
            slot = (slot + 1) & mask;
        }
        Err(DataFusionError::Internal(
            "group rider hash table full without grow".to_owned(),
        ))
    }

    /// Accumulates all rows of one decoded tile into this worker's group-rider table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on lane extraction failure, float overflow,
    /// or pool exhaustion.
    pub(super) fn ingest_tile(
        &mut self,
        resolved: &ResolvedTileCols<'_>,
        group_v_pos: usize,
        rider_v_pos: &[Option<usize>],
        tile_len: usize,
        fallback_group_key: &mut impl FnMut(usize) -> DataFusionResult<(u64, u64)>,
    ) -> DataFusionResult<()> {
        let num_riders = self.plan.riders.len();
        let signed = matches!(self.group_col, GroupColRep::SignedI64 { .. });
        if let ResolvedTileCol::Numeric { values, validity } = *resolved.get(group_v_pos)
            && is_int_num_slice(values, signed)
            && num_riders <= 8
        {
            return self.ingest_tile_int_hoisted(
                values,
                validity,
                signed,
                resolved,
                rider_v_pos,
                tile_len,
            );
        }
        let rw = self.rw;
        for row in 0..tile_len {
            let (g_word, g_flag) =
                if let ResolvedTileCol::Numeric { values, validity } = *resolved.get(group_v_pos) {
                    if validity.is_valid(row) {
                        (read_int_slice_word(values, row, signed), 0_u64)
                    } else {
                        (0_u64, 1_u64)
                    }
                } else {
                    fallback_group_key(row)?
                };
            let (off, is_new, _) = self.slot_mut_for(g_word, g_flag)?;
            let plan = Arc::clone(&self.plan);
            let dst = &mut self.storage.slots_mut()[off..off + rw];
            Self::fold_generic_row(&plan, resolved, rider_v_pos, row, dst, !is_new)?;
        }
        Ok(())
    }

    /// Fast hoisted tile loop for integer group columns with `<= 8` riders.
    fn ingest_tile_int_hoisted(
        &mut self,
        values: ResolvedNumSlice<'_>,
        validity: ResolvedValidity<'_>,
        signed: bool,
        resolved: &ResolvedTileCols<'_>,
        rider_v_pos: &[Option<usize>],
        tile_len: usize,
    ) -> DataFusionResult<()> {
        let plan = Arc::clone(&self.plan);
        let num_riders = plan.riders.len();
        let (hoisted, _) =
            build_hoisted_riders(&plan.riders, rider_v_pos, |pos| resolved.get(pos), 2);
        let rw = self.rw;
        let v_off = self.v_off;
        let null_seen_mask = self.null_seen_mask;
        let all_valid = matches!(validity, ResolvedValidity::AllValid);
        let mut last_key: Option<(u64, u64)> = None;
        let mut last_off = 0_usize;

        for row in 0..tile_len {
            let (g_word, g_flag) = if all_valid || validity.is_valid(row) {
                (read_int_slice_word(values, row, signed), 0_u64)
            } else {
                (0_u64, 1_u64)
            };
            let (off, is_new) = if last_key == Some((g_word, g_flag)) {
                (last_off, false)
            } else {
                let (slot_off, new_slot, _) = self.slot_mut_for(g_word, g_flag)?;
                last_key = Some((g_word, g_flag));
                last_off = slot_off;
                (slot_off, new_slot)
            };
            let dst = &mut self.storage.slots_mut()[off..off + rw];
            let mut valid_bits = if is_new {
                0
            } else {
                dst[v_off] & !null_seen_mask
            };
            let mut null_seen = !is_new && (dst[v_off] & null_seen_mask) != 0;
            fold_hoisted_riders_row(
                &hoisted[..num_riders],
                row,
                dst,
                &mut valid_bits,
                &mut null_seen,
                !is_new,
            )?;
            dst[v_off] = valid_bits | if null_seen { null_seen_mask } else { 0 };
        }
        Ok(())
    }

    /// Folds one row for generic/fallback group or `> 8` rider layouts.
    fn fold_generic_row(
        plan: &GroupRiderPlan,
        resolved: &ResolvedTileCols<'_>,
        rider_v_pos: &[Option<usize>],
        row: usize,
        dst: &mut [u64],
        is_continuation: bool,
    ) -> DataFusionResult<()> {
        let desc = &plan.rider_desc;
        for (idx, rider) in plan.riders.iter().enumerate() {
            let d_valid = is_continuation && record_valid(desc, dst, idx);
            let col = rider_v_pos[idx].map(|p| resolved.get(p));
            let slot = &desc.slots[idx];
            if fold_resolved_rider_in_place(
                &rider.kind,
                rider.slot_kind,
                col,
                row,
                &mut dst[slot.offset..slot.offset + slot.words],
                d_valid,
            )? {
                set_record_valid(desc, dst, idx);
            } else {
                set_record_null_seen(desc, dst);
            }
        }
        Ok(())
    }

    /// Merges every occupied group record from `other` into `self` and drops `other`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on float overflow or pool exhaustion.
    pub(crate) fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        let rw = self.rw;
        let sentinel = self.sentinel;
        let plan = Arc::clone(&self.plan);
        let desc = &plan.rider_desc;
        for src in other.storage.slots().chunks_exact(rw) {
            if src[sentinel] == 0 {
                continue;
            }
            let (off, is_new, _) = self.slot_mut_for(src[0], src[1])?;
            let dst = &mut self.storage.slots_mut()[off..off + rw];
            if is_new {
                dst.copy_from_slice(src);
            } else {
                if record_null_seen(desc, src) {
                    set_record_null_seen(desc, dst);
                }
                for j in 0..desc.riding_slots() {
                    if record_valid(desc, src, j) {
                        fold_slot_between(desc, dst, j, desc, src, j)?;
                    }
                }
            }
        }
        drop(other);
        Ok(())
    }
}

/// Owned `T1` backing storage that returns resident capacity to [`oracle_region_depot`].
pub(super) struct T1StorageBuf(pub(super) Vec<u64>);

impl Drop for T1StorageBuf {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.0);
        if buf.capacity() > 0 {
            crate::oracle::memory::oracle_region_depot().put_initialized_u64_vec(buf);
        }
    }
}

impl GroupRiderTable {
    /// Returns the number of occupied group entries currently stored.
    #[must_use]
    pub(crate) fn occupied_count(&self) -> usize {
        let sentinel = self.sentinel;
        self.storage
            .slots()
            .chunks_exact(self.rw)
            .filter(|src| src[sentinel] != 0)
            .count()
    }

    /// Iterates over every occupied group rider record slice `(g_word, g_flag, riders...)`.
    pub(crate) fn iter_occupied(&self) -> impl Iterator<Item = &[u64]> {
        let sentinel = self.sentinel;
        self.storage
            .slots()
            .chunks_exact(self.rw)
            .filter(move |src| src[sentinel] != 0)
    }

    /// Returns `true` if this table is backed by open-addressed hash storage.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_hash_storage(&self) -> bool {
        matches!(self.storage, GroupRiderStorage::Hash { .. })
    }
}
