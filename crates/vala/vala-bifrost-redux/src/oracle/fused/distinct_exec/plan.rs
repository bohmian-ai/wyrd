//! Physical descriptor and layout builder mapping [`FusedDistinctSpec`] onto
//! [`crate::oracle::engine`] (`RecordDesc`, `DistinctDesc`, `FoldDesc`,
//! `OwnerPlan`, and `KeyTieCmp`).

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::VarBinViewArray;
use vortex::array::{ArrayRef as VortexArrayRef, VortexSessionExecute as _};

use crate::oracle::engine::key::{CodeRepresentative, FingerprintKeys};
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, ResultForm};
use crate::oracle::engine::t1::MachineFacts;
use crate::oracle::engine::topk::{KeyComponent, KeyTieCmp, KeyWordOrder};
use crate::oracle::engine::{DistinctDesc, FoldDesc, MINCODE_NONE, RecordDesc, SlotKind};
use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
use crate::oracle::vortex_engine::german_str::varbinview_bytes_at;
use crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictOptions;
use crate::storage::file_cache::RetainedFlatDict;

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
    /// Ordinary rider plans (`0..num_riders`).
    pub(crate) riders: Vec<RiderPlan>,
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

impl DistinctEngineLayout {
    /// Compiles [`FusedDistinctSpec`] and optional [`DistinctTopKSpec`] into
    /// validated engine descriptors.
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
        let mut group_cols = Vec::with_capacity(spec.group_cols.len());
        let mut group_words = 0_usize;
        let mut next_rep_rider = spec.riders.len();
        for &(col_idx, ref dt) in &spec.group_cols {
            let (rep, w) = classify_group_col(col_idx, dt, group_words, &mut next_rep_rider)?;
            group_cols.push(rep);
            group_words += w;
        }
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

        let CompiledRiders {
            riders,
            pair_slots,
            total_rider_words: rider_word_off,
        } = build_rider_plans(spec, next_rep_rider)?;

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
            total_rider_words: rider_word_off,
            fold,
            group_key_kind,
            key_cmp,
            has_bytes_group,
            has_bytes_distinct,
            fp_keys: FingerprintKeys::process(),
            est_groups: None,
            dense_domain: None,
            native_count_topk,
            top_k,
        })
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
