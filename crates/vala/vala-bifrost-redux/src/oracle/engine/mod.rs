//! Safe-Rust bounded execution core for Oracle verification and analytical
//! aggregation.
//!
//! Owns physical record descriptors ([`RecordDesc`], [`FoldDesc`]), process-seeded
//! key identity ([`key`]), single-admission region geometry ([`region`]), the
//! shared phase-1 producer ([`t1`]), and bounded partition reduction ([`owner`]).

pub(crate) mod block_store;
pub(crate) mod countwalk;
pub(crate) mod dense;
pub(crate) mod distinct;
pub(crate) mod front_light;
pub(crate) mod key;
pub(crate) mod owner;
pub(crate) mod probe;
pub(crate) mod region;
pub(crate) mod resident;
pub(crate) mod t1;
pub(crate) mod t1_batch;
pub(crate) mod topk;

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};

pub(crate) use front_light::FrontDecision;
pub(crate) use key::KeyHash;

/// High bit reserved on sentinel slots for internal migration/candidate tracking.
pub(crate) const MOVING_BIT: u64 = 1 << 63;

/// Empty sentinel value for `MinCode` slots without an explicit validity bitmap.
pub(crate) const MINCODE_NONE: u64 = u64::MAX;

/// Physical aggregate operation and word width within a contiguous `u64` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SlotKind {
    /// Row or pair counter (`1` word, `i64`/`u64`).
    Count,
    /// Signed 64-bit integer sum (`1` word).
    SumI64,
    /// Unsigned 64-bit integer sum (`1` word).
    SumU64,
    /// Signed 128-bit integer sum (`2` words, little-endian).
    #[cfg(test)]
    SumI128,
    /// Single-precision floating sum stored as `f64` bits (`1` word).
    SumF32,
    /// Double-precision floating sum (`1` word).
    SumF64,
    /// Signed 64-bit integer minimum (`1` word).
    MinI64,
    /// Signed 64-bit integer maximum (`1` word).
    MaxI64,
    /// Unsigned 64-bit integer minimum (`1` word).
    MinU64,
    /// Unsigned 64-bit integer maximum (`1` word).
    MaxU64,
    /// Floating-point minimum using IEEE 754 `total_cmp` (`1` word).
    MinF64,
    /// Floating-point maximum using IEEE 754 `total_cmp` (`1` word).
    MaxF64,
    /// Minimum packed dictionary representative `(part << 32) | code` (`1` word).
    MinCode,
    /// Maximum packed dictionary representative `(part << 32) | code` (`1` word).
    MaxCode,
    /// Floating-point average `(sum_f64_bits, count_u64)` (`2` words).
    AvgF64,
    /// Bitwise AND accumulator (`1` word).
    #[cfg(test)]
    BitAnd,
}

impl SlotKind {
    /// Returns the number of `u64` words occupied by this slot kind.
    #[inline]
    #[must_use]
    pub(crate) const fn words(self) -> usize {
        match self {
            Self::Count
            | Self::SumI64
            | Self::SumU64
            | Self::SumF32
            | Self::SumF64
            | Self::MinI64
            | Self::MaxI64
            | Self::MinU64
            | Self::MaxU64
            | Self::MinF64
            | Self::MaxF64
            | Self::MinCode
            | Self::MaxCode => 1,
            #[cfg(test)]
            Self::BitAnd => 1,
            Self::AvgF64 => 2,
            #[cfg(test)]
            Self::SumI128 => 2,
        }
    }

    /// Returns whether this slot lacks a valid zero-initialized empty
    /// representation and therefore requires a per-slot validity bitmap.
    #[inline]
    #[must_use]
    pub(crate) const fn requires_validity(self) -> bool {
        match self {
            Self::MinI64
            | Self::MaxI64
            | Self::MinU64
            | Self::MaxU64
            | Self::MinF64
            | Self::MaxF64
            | Self::MaxCode => true,
            #[cfg(test)]
            Self::BitAnd => true,
            _ => false,
        }
    }

    /// Returns whether an owner must fold a partition's partials of this
    /// slot in ingest order (each worker's spilled records before its
    /// resident ones): floating sums and averages do, because floating
    /// addition is not associative and `(1e16 + 1) - 1e16` differs from
    /// `(1e16 - 1e16) + 1`. Integer, count, and extreme kinds fold to the
    /// same bits in any order, so their layouts read resident records first.
    /// The exhaustive match makes each new kind choose.
    #[inline]
    #[must_use]
    pub(crate) const fn folds_oldest_first(self) -> bool {
        match self {
            Self::SumF32 | Self::SumF64 | Self::AvgF64 => true,
            Self::Count
            | Self::SumI64
            | Self::SumU64
            | Self::MinI64
            | Self::MaxI64
            | Self::MinU64
            | Self::MaxU64
            | Self::MinF64
            | Self::MaxF64
            | Self::MinCode
            | Self::MaxCode => false,
            #[cfg(test)]
            Self::SumI128 | Self::BitAnd => false,
        }
    }

    /// Returns whether merging this slot can raise floating-point overflow or
    /// exceeds the compact dense rider fold encoding.
    #[inline]
    #[must_use]
    pub(crate) const fn is_dense_rider_compatible(self) -> bool {
        match self {
            Self::Count
            | Self::SumI64
            | Self::SumU64
            | Self::MinI64
            | Self::MaxI64
            | Self::MinU64
            | Self::MaxU64
            | Self::MinCode
            | Self::MaxCode
            | Self::AvgF64 => true,
            #[cfg(test)]
            Self::SumI128 | Self::BitAnd => true,
            _ => false,
        }
    }
}

/// Physical slot descriptor inside a [`RecordDesc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SlotDesc {
    /// Aggregate operation performed on this slot.
    pub(crate) kind: SlotKind,
    /// Word offset from the start of the record.
    pub(crate) offset: usize,
    /// Width of the slot in `u64` words.
    pub(crate) words: usize,
}

/// Physical layout of a contiguous native `u64` record:
/// `[key words][aggregate slots][implicit count?][validity?]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RecordDesc {
    /// Number of key-image words at offset `0`.
    pub(crate) key_words: usize,
    /// Number of leading key-image words hashed for partition routing.
    pub(crate) route_words: usize,
    /// Aggregate slot descriptors in physical order (including implicit sentinel if appended).
    pub(crate) slots: Arc<[SlotDesc]>,
    /// Word offset of the non-zero occupancy sentinel (always a `Count` slot).
    pub(crate) sentinel: usize,
    /// Optional word offset of the validity + `null_seen` bitmap words.
    pub(crate) validity: Option<usize>,
    /// Total record stride in `u64` words.
    pub(crate) words: usize,
    /// Whether the sentinel was appended as an implicit occupancy counter.
    pub(crate) implicit_count: bool,
    /// Whether slot `0` is a per-group occupancy sentinel (initialized once to
    /// `1` per group rather than summed across records).
    pub(crate) group_sentinel: bool,
}

impl RecordDesc {
    /// Validates and builds a physical [`RecordDesc`].
    ///
    /// Physical order is `[key words][aggregate slots][implicit count?][validity?]`.
    /// When `sentinel_slot` is `Some(index)`, `slots[index]` must be
    /// [`SlotKind::Count`]; when `None`, an implicit `Count` sentinel is appended.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `route_words > key_words`, if
    /// `sentinel_slot` is out of bounds or not [`SlotKind::Count`], if any
    /// slot lacks a valid zero-initialized empty state when `validity` is
    /// `false`, or if total word/byte offsets overflow `usize`.
    pub(crate) fn try_new(
        key_words: usize,
        route_words: usize,
        slots: &[SlotKind],
        sentinel_slot: Option<usize>,
        validity: bool,
    ) -> DataFusionResult<Self> {
        if route_words > key_words {
            return Err(DataFusionError::Plan(format!(
                "record route_words ({route_words}) exceeds key_words ({key_words})"
            )));
        }
        if !validity && let Some(kind) = slots.iter().copied().find(|k| k.requires_validity()) {
            return Err(DataFusionError::Plan(format!(
                "slot kind {kind:?} requires per-slot validity bitmap"
            )));
        }
        if let Some(idx) = sentinel_slot {
            let kind = slots.get(idx).copied().ok_or_else(|| {
                DataFusionError::Plan(format!(
                    "sentinel_slot {idx} out of range for {} slots",
                    slots.len()
                ))
            })?;
            if kind != SlotKind::Count {
                return Err(DataFusionError::Plan(format!(
                    "sentinel_slot {idx} must be Count, got {kind:?}"
                )));
            }
        }

        let mut offset = key_words;
        let implicit_count = sentinel_slot.is_none();
        let total_slots = slots
            .len()
            .checked_add(usize::from(implicit_count))
            .ok_or_else(|| DataFusionError::Plan("record slot count overflow".to_owned()))?;
        let mut slot_descs = Vec::with_capacity(total_slots);
        for &kind in slots {
            let w = kind.words();
            slot_descs.push(SlotDesc {
                kind,
                offset,
                words: w,
            });
            offset = offset
                .checked_add(w)
                .ok_or_else(|| DataFusionError::Plan("record word offset overflow".to_owned()))?;
        }
        let sentinel = if let Some(idx) = sentinel_slot {
            slot_descs[idx].offset
        } else {
            let s_off = offset;
            slot_descs.push(SlotDesc {
                kind: SlotKind::Count,
                offset: s_off,
                words: 1,
            });
            offset = offset
                .checked_add(1)
                .ok_or_else(|| DataFusionError::Plan("record sentinel overflow".to_owned()))?;
            s_off
        };

        let validity_off = if validity {
            let v_off = offset;
            // Valid bits (1 bit per slot) + 1 `null_seen` byte, rounded up to u64 words.
            let v_words = (total_slots.div_ceil(8) + 1).div_ceil(8);
            offset = offset
                .checked_add(v_words)
                .ok_or_else(|| DataFusionError::Plan("record validity overflow".to_owned()))?;
            Some(v_off)
        } else {
            None
        };

        let _ = offset
            .checked_mul(8)
            .ok_or_else(|| DataFusionError::Plan("record byte size overflow".to_owned()))?;

        Ok(Self {
            key_words,
            route_words,
            slots: Arc::from(slot_descs),
            sentinel,
            validity: validity_off,
            words: offset,
            implicit_count,
            group_sentinel: false,
        })
    }

    /// Returns the total stride of one record in `u64` words.
    #[inline]
    #[must_use]
    pub(crate) const fn words(&self) -> usize {
        self.words
    }

    /// Returns the total byte stride of one record (`words * 8`).
    #[inline]
    #[must_use]
    pub(crate) const fn bytes(&self) -> usize {
        self.words * 8
    }

    /// Returns the descriptor for aggregate slot `index`.
    ///
    /// # Panics
    ///
    /// Panics if `index >= self.slots.len()`.
    #[inline]
    #[must_use]
    pub(crate) fn slot(&self, index: usize) -> &SlotDesc {
        &self.slots[index]
    }

    /// Returns the word offset of the record's occupancy sentinel.
    #[inline]
    #[must_use]
    pub(crate) const fn sentinel(&self) -> usize {
        self.sentinel
    }

    /// Returns the number of non-implicit riding slots in this record.
    #[inline]
    #[must_use]
    pub(crate) fn riding_slots(&self) -> usize {
        self.slots.len() - usize::from(self.implicit_count)
    }
}

/// Distinct-pair folding metadata mapping round-1 pair records into per-group
/// accumulators.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DistinctDesc {
    /// Leading group-key words shared between pair and accumulator records.
    pub(crate) group_words: usize,
    /// Padded argument words in the pair record (excluding optional tag and flags).
    pub(crate) argument_words: usize,
    /// Number of distinct argument tags (`1` for single-arg, `>= 1` for tagged multi-arg).
    pub(crate) tags: usize,
    /// Word offset of the nullable flags word in the pair record, if any.
    pub(crate) flags_word: Option<usize>,
    /// Bit position inside `flags_word` marking SQL `NULL` on the tag-0 distinct argument.
    pub(crate) null_argument_bit: Option<u32>,
    /// Accumulator slot indices receiving distinct counts for tags `0..tags`.
    pub(crate) count_slots: Arc<[usize]>,
}

/// Complete folding descriptor for ordinary or distinct bounded owner execution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FoldDesc {
    /// Input record layout consumed by phase-1 and round-1 tables.
    pub(crate) record: RecordDesc,
    /// Output accumulator layout produced by reduction (equals `record` when non-distinct).
    pub(crate) accumulator: RecordDesc,
    /// Distinct pair-to-accumulator mapping, when executing `COUNT(DISTINCT)`.
    pub(crate) distinct: Option<DistinctDesc>,
}

impl FoldDesc {
    /// Builds a one-round ordinary fold descriptor where `record` and
    /// `accumulator` share the same layout.
    #[must_use]
    pub(crate) fn ordinary(record: RecordDesc) -> Self {
        let accumulator = record.clone();
        Self {
            record,
            accumulator,
            distinct: None,
        }
    }

    /// Validates and builds a two-round distinct fold descriptor.
    ///
    /// Pair keys follow `[group words][tag?][padded arg words][flags?]`, and
    /// pair records must append an implicit `Count` sentinel. Accumulator slot
    /// `0` must be the explicit group-count sentinel, slot `1` must be the
    /// tag-0 distinct count, slots `2..2 + riders` must match pair rider kinds,
    /// and slots `2 + riders..` must provide one unique `Count` slot per
    /// additional tag `1..tags`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `distinct` violates pair or
    /// accumulator geometry, group width compatibility, rider compatibility,
    /// uniqueness of appended count slots, or tag/flag bounds.
    pub(crate) fn try_distinct(
        record: RecordDesc,
        mut accumulator: RecordDesc,
        distinct: DistinctDesc,
    ) -> DataFusionResult<Self> {
        validate_distinct_pair_layout(&record, &distinct)?;
        validate_distinct_acc_layout(&record, &accumulator, &distinct)?;
        accumulator.group_sentinel = true;
        Ok(Self {
            record,
            accumulator,
            distinct: Some(distinct),
        })
    }
}

/// Validates pair-record layout and flag bounds for [`FoldDesc::try_distinct`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] when tag counts, argument width, pair
/// key geometry, or `flags_word` / `null_argument_bit` bounds are invalid.
fn validate_distinct_pair_layout(
    record: &RecordDesc,
    distinct: &DistinctDesc,
) -> DataFusionResult<()> {
    if distinct.tags == 0 || distinct.count_slots.len() != distinct.tags {
        return Err(DataFusionError::Plan(
            "distinct descriptor must provide one count slot per tag".to_owned(),
        ));
    }
    if distinct.argument_words == 0 {
        return Err(DataFusionError::Plan(
            "distinct descriptor must have at least one argument word".to_owned(),
        ));
    }
    if !record.implicit_count {
        return Err(DataFusionError::Plan(
            "distinct pair record must use an implicit count sentinel".to_owned(),
        ));
    }
    let tag_words = usize::from(distinct.tags > 1);
    let flag_words = usize::from(distinct.flags_word.is_some());
    let expected_pair_kw = distinct
        .group_words
        .checked_add(tag_words)
        .and_then(|v| v.checked_add(distinct.argument_words))
        .and_then(|v| v.checked_add(flag_words))
        .ok_or_else(|| DataFusionError::Plan("distinct pair key width overflow".to_owned()))?;
    if record.key_words != expected_pair_kw {
        return Err(DataFusionError::Plan(format!(
            "distinct pair key_words ({}) does not match expected layout ({expected_pair_kw})",
            record.key_words
        )));
    }
    if let Some(fw) = distinct.flags_word {
        let expected_fw = distinct.group_words + tag_words + distinct.argument_words;
        if fw != expected_fw {
            return Err(DataFusionError::Plan(format!(
                "distinct flags_word ({fw}) must be at word {expected_fw}"
            )));
        }
    }
    if let Some(bit) = distinct.null_argument_bit
        && (bit >= 64 || distinct.flags_word.is_none())
    {
        return Err(DataFusionError::Plan(
            "invalid null_argument_bit without valid flags_word".to_owned(),
        ));
    }
    Ok(())
}

/// Validates accumulator key width, rider compatibility, validity propagation,
/// and unique appended count-slot mappings for [`FoldDesc::try_distinct`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] on incompatible group widths, rider kinds,
/// or invalid/duplicate count-slot mappings.
fn validate_distinct_acc_layout(
    record: &RecordDesc,
    accumulator: &RecordDesc,
    distinct: &DistinctDesc,
) -> DataFusionResult<()> {
    let max_acc_kw = distinct.group_words + usize::from(distinct.flags_word.is_some());
    if accumulator.key_words < distinct.group_words || accumulator.key_words > max_acc_kw {
        return Err(DataFusionError::Plan(format!(
            "distinct accumulator key_words ({}) incompatible with group_words ({})",
            accumulator.key_words, distinct.group_words
        )));
    }
    let riders = record.riding_slots();
    let expected_acc_slots = 2 + riders + (distinct.tags - 1);
    if accumulator.slots.len() != expected_acc_slots {
        return Err(DataFusionError::Plan(format!(
            "distinct accumulator slot count ({}) does not match expected ({expected_acc_slots})",
            accumulator.slots.len()
        )));
    }
    if accumulator.implicit_count
        || accumulator.slots[0].kind != SlotKind::Count
        || accumulator.sentinel != accumulator.slots[0].offset
        || accumulator.slots[1].kind != SlotKind::Count
        || distinct.count_slots[0] != 1
    {
        return Err(DataFusionError::Plan(
            "distinct accumulator must reserve explicit sentinel slot 0 and tag-0 count slot 1"
                .to_owned(),
        ));
    }
    if record.validity.is_some() && accumulator.validity.is_none() {
        return Err(DataFusionError::Plan(
            "distinct accumulator must carry validity when pair records carry validity".to_owned(),
        ));
    }
    for j in 0..riders {
        if accumulator.slots[2 + j].kind != record.slots[j].kind {
            return Err(DataFusionError::Plan(format!(
                "distinct rider slot {j} kind mismatch: pair {:?} vs acc {:?}",
                record.slots[j].kind,
                accumulator.slots[2 + j].kind
            )));
        }
    }
    let appended_base = 2 + riders;
    let mut seen_appended = vec![false; distinct.tags - 1];
    for &slot_idx in &distinct.count_slots[1..] {
        if slot_idx < appended_base || slot_idx >= expected_acc_slots {
            return Err(DataFusionError::Plan(format!(
                "distinct appended count_slot {slot_idx} must lie in {appended_base}..{expected_acc_slots}"
            )));
        }
        if accumulator.slots[slot_idx].kind != SlotKind::Count {
            return Err(DataFusionError::Plan(format!(
                "distinct count_slot {slot_idx} must be Count"
            )));
        }
        let rel = slot_idx - appended_base;
        if seen_appended[rel] {
            return Err(DataFusionError::Plan(format!(
                "duplicate distinct count_slot {slot_idx}"
            )));
        }
        seen_appended[rel] = true;
    }
    Ok(())
}

/// Returns `true` when aggregate slot `slot_idx` of `record` is valid (non-null).
#[inline]
#[must_use]
pub(crate) fn record_valid(desc: &RecordDesc, record: &[u64], slot_idx: usize) -> bool {
    if let Some(v_off) = desc.validity {
        let word = record[v_off + slot_idx / 64];
        return ((word >> (slot_idx % 64)) & 1) != 0;
    }
    let slot = &desc.slots[slot_idx];
    match slot.kind {
        SlotKind::MinCode => record[slot.offset] != MINCODE_NONE,
        SlotKind::AvgF64 => record[slot.offset + 1] != 0,
        _ => true,
    }
}

/// Marks aggregate slot `slot_idx` of `record` as valid when `desc` carries a
/// validity bitmap.
#[inline]
pub(crate) fn set_record_valid(desc: &RecordDesc, record: &mut [u64], slot_idx: usize) {
    if let Some(v_off) = desc.validity {
        record[v_off + slot_idx / 64] |= 1_u64 << (slot_idx % 64);
    }
}

/// Returns `true` when `record` has observed at least one `NULL` value.
#[inline]
#[must_use]
pub(crate) fn record_null_seen(desc: &RecordDesc, record: &[u64]) -> bool {
    if let Some(v_off) = desc.validity {
        let byte_idx = desc.slots.len().div_ceil(8);
        let word = record[v_off + byte_idx / 8];
        return ((word >> ((byte_idx % 8) * 8)) & 0xff) != 0;
    }
    false
}

/// Sets the `null_seen` marker byte in `record` when `desc` carries validity.
#[inline]
pub(crate) fn set_record_null_seen(desc: &RecordDesc, record: &mut [u64]) {
    if let Some(v_off) = desc.validity {
        let byte_idx = desc.slots.len().div_ceil(8);
        record[v_off + byte_idx / 8] |= 1_u64 << ((byte_idx % 8) * 8);
    }
}

/// Initializes a zeroed `dst` record with `keys`, an implicit count of `1` if
/// applicable, and `MINCODE_NONE` on unflagged `MinCode` slots.
#[inline]
pub(crate) fn open_record_keys(desc: &RecordDesc, dst: &mut [u64], keys: &[u64]) {
    dst.fill(0);
    dst[..desc.key_words].copy_from_slice(&keys[..desc.key_words]);
    if desc.implicit_count {
        dst[desc.sentinel] = 1;
    }
    if desc.validity.is_none() {
        for slot in desc.slots.iter() {
            if slot.kind == SlotKind::MinCode {
                dst[slot.offset] = MINCODE_NONE;
            }
        }
    }
}

/// Adds two 64-bit floating-point values, rejecting finite-to-infinite overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on floating-point overflow.
#[inline]
pub(crate) fn float8_pl(a: f64, b: f64) -> DataFusionResult<f64> {
    let r = a + b;
    if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(DataFusionError::Execution(
            "value out of range: overflow".to_owned(),
        ));
    }
    Ok(r)
}

/// Adds two 32-bit floating-point values, rejecting finite-to-infinite overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on floating-point overflow.
#[inline]
pub(crate) fn float4_pl(a: f32, b: f32) -> DataFusionResult<f32> {
    let r = a + b;
    if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(DataFusionError::Execution(
            "value out of range: overflow".to_owned(),
        ));
    }
    Ok(r)
}

/// Reads a little-endian `i128` from two consecutive `u64` words.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn read_i128(words: &[u64], offset: usize) -> i128 {
    let bits = (u128::from(words[offset + 1]) << 64) | u128::from(words[offset]);
    i128::from_ne_bytes(bits.to_ne_bytes())
}

/// Writes a little-endian `i128` into two consecutive `u64` words.
#[cfg(test)]
#[inline]
pub(crate) fn write_i128(words: &mut [u64], offset: usize, val: i128) {
    let bs = val.to_le_bytes();
    words[offset] = u64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]]);
    words[offset + 1] =
        u64::from_le_bytes([bs[8], bs[9], bs[10], bs[11], bs[12], bs[13], bs[14], bs[15]]);
}

/// Folds `src` slot `src_idx` into `dst` slot `dst_idx` (which may belong to
/// different [`RecordDesc`] descriptors sharing the same [`SlotKind`]).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on floating-point overflow.
#[inline]
pub(crate) fn fold_slot_between(
    dst_desc: &RecordDesc,
    dst: &mut [u64],
    dst_idx: usize,
    src_desc: &RecordDesc,
    src: &[u64],
    src_idx: usize,
) -> DataFusionResult<()> {
    let d = &dst_desc.slots[dst_idx];
    let s = &src_desc.slots[src_idx];
    let (d_off, s_off) = (d.offset, s.offset);
    if dst_desc.group_sentinel && dst_idx == 0 {
        dst[d_off] = 1;
        set_record_valid(dst_desc, dst, dst_idx);
        return Ok(());
    }
    let d_valid = record_valid(dst_desc, dst, dst_idx);
    let has_validity = dst_desc.validity.is_some();

    match d.kind {
        SlotKind::Count | SlotKind::SumI64 | SlotKind::SumU64 => {
            fold_integer_slot(
                d.kind,
                dst,
                d_off,
                src,
                s_off,
                src_desc.implicit_count && s_off == src_desc.sentinel,
                has_validity && !d_valid,
            );
        }
        #[cfg(test)]
        SlotKind::SumI128 | SlotKind::BitAnd => {
            fold_integer_slot(
                d.kind,
                dst,
                d_off,
                src,
                s_off,
                src_desc.implicit_count && s_off == src_desc.sentinel,
                has_validity && !d_valid,
            );
        }
        SlotKind::MinI64
        | SlotKind::MaxI64
        | SlotKind::MinU64
        | SlotKind::MaxU64
        | SlotKind::MinF64
        | SlotKind::MaxF64
        | SlotKind::MinCode
        | SlotKind::MaxCode => {
            if d.kind == SlotKind::MinCode && !has_validity {
                if src[s_off] < dst[d_off] {
                    dst[d_off] = src[s_off];
                }
                return Ok(());
            }
            fold_extreme_slot(d.kind, dst, d_off, src[s_off], d_valid);
        }
        SlotKind::SumF64 | SlotKind::SumF32 => {
            fold_float_slot(d.kind, dst, d_off, src, s_off, has_validity && !d_valid)?;
        }
        SlotKind::AvgF64 => {
            fold_avg_slot(d.kind, dst, d_off, src, s_off, has_validity && !d_valid);
        }
    }
    set_record_valid(dst_desc, dst, dst_idx);
    Ok(())
}

/// Folds integer sum, count, and bitwise slots.
#[inline]
fn fold_integer_slot(
    kind: SlotKind,
    dst: &mut [u64],
    d_off: usize,
    src: &[u64],
    s_off: usize,
    is_implicit_sentinel: bool,
    init_empty: bool,
) {
    match kind {
        SlotKind::Count => {
            let raw = i64::from_ne_bytes((src[s_off] & !MOVING_BIT).to_ne_bytes());
            let add = if is_implicit_sentinel {
                raw.saturating_sub(1).max(0)
            } else {
                raw
            };
            let cur = i64::from_ne_bytes(dst[d_off].to_ne_bytes());
            dst[d_off] = u64::from_ne_bytes(cur.wrapping_add(add).to_ne_bytes());
        }
        SlotKind::SumI64 => {
            let cur = i64::from_ne_bytes(dst[d_off].to_ne_bytes());
            let inc = i64::from_ne_bytes(src[s_off].to_ne_bytes());
            dst[d_off] = u64::from_ne_bytes(cur.wrapping_add(inc).to_ne_bytes());
        }
        SlotKind::SumU64 => dst[d_off] = dst[d_off].wrapping_add(src[s_off]),
        #[cfg(test)]
        SlotKind::SumI128 => {
            let v = read_i128(dst, d_off).wrapping_add(read_i128(src, s_off));
            write_i128(dst, d_off, v);
        }
        #[cfg(test)]
        SlotKind::BitAnd => {
            dst[d_off] = if init_empty {
                src[s_off]
            } else {
                dst[d_off] & src[s_off]
            }
        }
        _ => {
            let _ = init_empty;
        }
    }
}

/// Folds signed, unsigned, floating-point, and code extremum slots.
#[inline]
fn fold_extreme_slot(kind: SlotKind, dst: &mut [u64], d_off: usize, s_val: u64, d_valid: bool) {
    let take = match kind {
        SlotKind::MinI64 => {
            !d_valid
                || i64::from_ne_bytes(s_val.to_ne_bytes())
                    < i64::from_ne_bytes(dst[d_off].to_ne_bytes())
        }
        SlotKind::MaxI64 => {
            !d_valid
                || i64::from_ne_bytes(s_val.to_ne_bytes())
                    > i64::from_ne_bytes(dst[d_off].to_ne_bytes())
        }
        SlotKind::MinU64 | SlotKind::MinCode => !d_valid || s_val < dst[d_off],
        SlotKind::MaxU64 | SlotKind::MaxCode => !d_valid || s_val > dst[d_off],
        SlotKind::MinF64 => {
            !d_valid
                || f64::from_bits(s_val)
                    .total_cmp(&f64::from_bits(dst[d_off]))
                    .is_lt()
        }
        SlotKind::MaxF64 => {
            !d_valid
                || f64::from_bits(s_val)
                    .total_cmp(&f64::from_bits(dst[d_off]))
                    .is_gt()
        }
        _ => false,
    };
    if take {
        dst[d_off] = s_val;
    }
}

/// Narrows `f64` to `f32` preserving signed infinity and NaN without lossy casts.
#[inline]
fn f64_to_f32_checked(v: f64) -> f32 {
    use num_traits::ToPrimitive as _;
    v.to_f32().unwrap_or(if v.is_sign_negative() {
        f32::NEG_INFINITY
    } else {
        f32::INFINITY
    })
}

/// Folds floating-point sum and Youngs-Cramer accumulator slots.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on floating-point overflow.
#[inline]
fn fold_float_slot(
    kind: SlotKind,
    dst: &mut [u64],
    d_off: usize,
    src: &[u64],
    s_off: usize,
    init_empty: bool,
) -> DataFusionResult<()> {
    match kind {
        SlotKind::SumF64 => {
            let v = if init_empty {
                f64::from_bits(src[s_off])
            } else {
                float8_pl(f64::from_bits(dst[d_off]), f64::from_bits(src[s_off]))?
            };
            dst[d_off] = v.to_bits();
        }
        SlotKind::SumF32 => {
            let sv = f64_to_f32_checked(f64::from_bits(src[s_off]));
            let sum = if init_empty {
                sv
            } else {
                let dv = f64_to_f32_checked(f64::from_bits(dst[d_off]));
                float4_pl(dv, sv)?
            };
            dst[d_off] = f64::from(sum).to_bits();
        }
        _ => {}
    }
    Ok(())
}

/// Folds average accumulator slots.
#[inline]
fn fold_avg_slot(
    kind: SlotKind,
    dst: &mut [u64],
    d_off: usize,
    src: &[u64],
    s_off: usize,
    init_empty: bool,
) {
    if kind == SlotKind::AvgF64 {
        let d_sum = f64::from_bits(dst[d_off]);
        let s_sum = f64::from_bits(src[s_off]);
        dst[d_off] = if init_empty {
            s_sum.to_bits()
        } else {
            (d_sum + s_sum).to_bits()
        };
        dst[d_off + 1] = dst[d_off + 1].wrapping_add(src[s_off + 1]);
    }
}

/// Folds every valid slot of `src` into `dst` under `desc`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on floating-point overflow.
#[inline]
pub(crate) fn fold_record(desc: &RecordDesc, dst: &mut [u64], src: &[u64]) -> DataFusionResult<()> {
    if record_null_seen(desc, src) {
        set_record_null_seen(desc, dst);
    }
    let has_validity = desc.validity.is_some();
    for j in 0..desc.slots.len() {
        if has_validity && !record_valid(desc, src, j) {
            continue;
        }
        fold_slot_between(desc, dst, j, desc, src, j)?;
    }
    Ok(())
}

/// Returns the physical bucket count of a `HashMap` with usable capacity `cap`.
#[inline]
#[must_use]
pub(crate) const fn hashmap_buckets_for_cap(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    if cap < 8 {
        return if cap <= 3 { 4 } else { 8 };
    }
    cap.saturating_mul(8).div_ceil(7).next_power_of_two()
}

/// Returns the physical backing allocation size in bytes (entries, per-bucket
/// control bytes, and 16-byte SIMD control group padded to entry alignment)
/// for a `HashMap<K, V>` with `buckets` physical buckets.
#[inline]
#[must_use]
pub(crate) const fn hashmap_phys_bytes<K, V>(buckets: usize) -> usize {
    if buckets == 0 {
        return 0;
    }
    let ctrl = buckets.saturating_add(16);
    let padded_ctrl = ctrl.next_multiple_of(align_of::<(K, V)>());
    buckets
        .saturating_mul(size_of::<(K, V)>())
        .saturating_add(padded_ctrl)
}

/// Returns the physical backing allocation size in bytes for a `HashMap<K, V>`
/// with usable capacity `cap`.
#[inline]
#[must_use]
pub(crate) const fn hashmap_backing_bytes<K, V>(cap: usize) -> usize {
    hashmap_phys_bytes::<K, V>(hashmap_buckets_for_cap(cap))
}

/// Returns the prospective physical backing allocation size in bytes for the
/// next power-of-two table allocated when growing a `HashMap<K, V>` from
/// usable capacity `old_cap`.
#[inline]
#[must_use]
pub(crate) const fn hashmap_next_backing_bytes<K, V>(old_cap: usize) -> usize {
    let cur = hashmap_buckets_for_cap(old_cap);
    let next = if cur == 0 { 4 } else { cur.saturating_mul(2) };
    hashmap_phys_bytes::<K, V>(next)
}

/// Copies `src.len()` 64-bit words into `dst`, specializing small fixed widths
/// to avoid dynamic `memcpy` calls on hot record transfers.
#[inline]
pub(crate) fn copy_words(dst: &mut [u64], src: &[u64]) {
    debug_assert_eq!(dst.len(), src.len());
    match src.len() {
        0 => {}
        1 => dst[0] = src[0],
        2 => {
            dst[0] = src[0];
            dst[1] = src[1];
        }
        3 => {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }
        4 => {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
            dst[3] = src[3];
        }
        5 => dst[..5].copy_from_slice(&src[..5]),
        6 => dst[..6].copy_from_slice(&src[..6]),
        7 => dst[..7].copy_from_slice(&src[..7]),
        8 => dst[..8].copy_from_slice(&src[..8]),
        _ => dst.copy_from_slice(src),
    }
}
