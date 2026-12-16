//! E07 per-code dictionary walk, derived fingerprint table, and parted `HAVING` reduction.
//! All state is strictly execution-scoped in caller scratch (`&mut [u64]`), safe Rust only.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use crate::oracle::memory::TrackedReservation;

#[cfg(test)]
use super::key::FingerprintKeys;
use super::key::{CodeRepresentative, KeyHash};
use super::t1::{BlockSink, T1};
use super::topk::check_cancel;
use super::{FrontDecision, RecordDesc, SlotKind, fold_record, open_record_keys, set_record_valid};

/// Specific reason a CountWalk span declined code-domain execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CountWalkDeclineReason {
    /// Input leaf encoding is not a supported dictionary wrapper.
    UnsupportedEncoding,
    /// Dictionary values or unsigned code lane could not be prepared.
    MissingPreparation,
    /// Dictionary or live-code cardinality exceeded the bounded domain.
    Cardinality,
}

/// Worker-local counters aggregating [`CountWalkDeclineReason`] occurrences
/// without per-row atomics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CountWalkDeclineCounts {
    /// Declines due to non-dictionary or unsupported leaf encoding.
    pub(crate) unsupported_encoding: usize,
    /// Declines due to missing prepared dictionary values or unsigned code lane.
    pub(crate) missing_preparation: usize,
    /// Declines due to dictionary or live-code cardinality exceeding domain bounds.
    pub(crate) cardinality: usize,
}

impl CountWalkDeclineCounts {
    /// Records one decline event for `reason`.
    #[inline]
    pub(crate) fn record(&mut self, reason: CountWalkDeclineReason) {
        match reason {
            CountWalkDeclineReason::UnsupportedEncoding => {
                self.unsupported_encoding = self.unsupported_encoding.saturating_add(1);
            }
            CountWalkDeclineReason::MissingPreparation => {
                self.missing_preparation = self.missing_preparation.saturating_add(1);
            }
            CountWalkDeclineReason::Cardinality => {
                self.cardinality = self.cardinality.saturating_add(1);
            }
        }
    }

    /// Adds all counts from `other` into `self`.
    #[inline]
    pub(crate) fn merge_from(&mut self, other: &Self) {
        self.unsupported_encoding = self
            .unsupported_encoding
            .saturating_add(other.unsupported_encoding);
        self.missing_preparation = self
            .missing_preparation
            .saturating_add(other.missing_preparation);
        self.cardinality = self.cardinality.saturating_add(other.cardinality);
    }

    /// Returns `true` when at least one decline was recorded.
    #[inline]
    #[must_use]
    pub(crate) const fn any(&self) -> bool {
        self.unsupported_encoding > 0 || self.missing_preparation > 0 || self.cardinality > 0
    }
}

/// Maximum dictionary codes supported by the per-code walk (`131,072`).
pub(crate) const PERCODE_CODE_DOMAIN: usize = 128 << 10;
/// Maximum resident aggregate records in the per-code hash map (`8,192`).
pub(crate) const PERCODE_RECORDS: usize = 8_192;
/// Number of hash slots in the per-code open-addressed table (`16,384`).
pub(crate) const PERCODE_HASH_SLOTS: usize = 16_384;
/// Maximum entries in the per-code touched-entry log (`4,096`).
pub(crate) const PERCODE_TOUCHED_LIST: usize = 4_096;
/// Header size of the per-code scratch buffer in bytes (`64 B`).
pub(crate) const PERCODE_HEADER_BYTES: usize = 64;
/// Header size of the per-code scratch buffer in `u64` words (`8`).
const PERCODE_HEADER_WORDS: usize = PERCODE_HEADER_BYTES / 8;
/// Touched-list entry size in bytes (`24 B`).
pub(crate) const PERCODE_TOUCHED_ENTRY_BYTES: usize = 24;
/// Touched-list entry size in `u64` words (`3`).
const PERCODE_TOUCHED_ENTRY_WORDS: usize = PERCODE_TOUCHED_ENTRY_BYTES / 8;
/// Number of sample counter words (`3 * u64`).
pub(crate) const PERCODE_SAMPLE_COUNTERS: usize = 3;
/// Minimum accumulated rows before evaluating serial decline (`4,096`).
pub(crate) const PERCODE_SAMPLE_WINDOW_ROWS: u64 = 4_096;
/// Packed serial decline weights: `(202 << 32) | 347` (`0x015b`).
pub(crate) const REFERENCE_DECLINE_WEIGHTS: u64 = (202_u64 << 32) | 0x015b_u64;
/// Fault bit index inside packed 32-bit per-code verdict entries.
pub(crate) const PC_F_VERDICT: u32 = 31;
/// Bitmask covering the 31-bit keep weight in packed per-code verdict entries.
pub(crate) const PC_F_LOW: u32 = (1_u32 << PC_F_VERDICT) - 1;

const HEADER_NRECS: usize = 0;
const HEADER_NTOUCH: usize = 1;
const HEADER_NCODES: usize = 2;
const HEADER_PART: usize = 3;
const HEADER_FLAGS: usize = 4;
const HEADER_WIDTH: usize = 5;
const HEADER_WEIGHTS: usize = 6;
const HEADER_REC_WORDS: usize = 7;

const FLAG_HAS_PART: u64 = 1 << 0;
const FLAG_DECLINED: u64 = 1 << 1;
const FLAG_CW_ACTIVE: u64 = 1 << 2;

const COUNTS_WORDS: usize = PERCODE_CODE_DOMAIN / 2;
const SLOTS_WORDS: usize = PERCODE_HASH_SLOTS / 2;
const TOUCHED_BASE_WORDS: usize = PERCODE_HEADER_WORDS + COUNTS_WORDS + SLOTS_WORDS;
const TOUCHED_WORDS: usize = PERCODE_TOUCHED_LIST * PERCODE_TOUCHED_ENTRY_WORDS;
const RECORDS_BASE_WORDS: usize = TOUCHED_BASE_WORDS + TOUCHED_WORDS;
const REC_INDEX_WORDS: usize = PERCODE_RECORDS;

/// Computes `u64` words required by [`CountWalk::try_open`] for record stride `rec_words`.
///
/// # Errors
/// Returns [`DataFusionError::Plan`] on zero stride or arithmetic overflow.
#[must_use = "checks required per-code buffer sizing"]
pub(crate) fn countwalk_storage_words(rec_words: usize) -> DataFusionResult<usize> {
    if rec_words == 0 {
        return Err(DataFusionError::Plan(
            "countwalk record stride must be non-zero".to_owned(),
        ));
    }
    PERCODE_RECORDS
        .checked_mul(rec_words)
        .and_then(|r| RECORDS_BASE_WORDS.checked_add(r))
        .and_then(|v| v.checked_add(REC_INDEX_WORDS))
        .and_then(|v| v.checked_add(PERCODE_SAMPLE_COUNTERS))
        .ok_or_else(|| DataFusionError::Plan("countwalk storage overflow".to_owned()))
}

/// Evaluates serial decline for `width <= 1` against packed `code_w` / `opened_w` weights.
#[inline]
#[must_use]
pub(crate) const fn serial_declines(
    width: usize,
    touched_codes: u64,
    rows: u64,
    opened_records: u64,
    packed_weights: u64,
) -> bool {
    if width > 1 || packed_weights == 0 || rows == 0 {
        return false;
    }
    let code_w = (packed_weights >> 32) as u128;
    let opened_w = (packed_weights & 0xffff_ffff) as u128;
    let lhs = code_w * (touched_codes as u128) + opened_w * (opened_records as u128);
    let rhs = 256_u128 * (rows as u128);
    lhs >= rhs
}

/// Length measurement semantics enforced for derived string expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DerivedLengthMetric {
    /// Length lane not requested by the plan.
    None,
    /// UTF-8 byte length (`octet_length`).
    ByteLength,
    /// Unicode scalar value count (`char_length`).
    CharLength,
}

/// Identity of an expression bound to a dictionary part within one execution.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ExprBindingKey {
    /// Expression family discriminator (identity, prefix-delim, custom tag).
    pub(crate) tag: u8,
    /// Signed integer parameter (e.g. delimiter occurrence count).
    pub(crate) param: i64,
    /// Exact literal bytes parameterizing the expression (e.g. delimiter bytes).
    pub(crate) delim: Box<[u8]>,
    /// Required length semantic.
    pub(crate) length_metric: DerivedLengthMetric,
}

#[cfg(test)]
impl ExprBindingKey {
    /// Builds a direct-value identity binding.
    #[must_use]
    pub(crate) fn identity(m: DerivedLengthMetric) -> Self {
        Self::custom(0, 0, &[], m)
    }

    /// Builds a prefix-delimiter expression binding.
    #[must_use]
    pub(crate) fn prefix_delim(d: &[u8], param: i64, m: DerivedLengthMetric) -> Self {
        Self::custom(1, param, d, m)
    }

    /// Builds a tagged opaque expression binding with exact parameter bytes.
    #[must_use]
    pub(crate) fn custom(
        tag: u8,
        param: i64,
        bytes: &[u8],
        length_metric: DerivedLengthMetric,
    ) -> Self {
        Self {
            tag,
            param,
            delim: bytes.into(),
            length_metric,
        }
    }
}

/// Bound dictionary part identity within an execution.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DictBindingId {
    /// Segment/dictionary identity token.
    pub(crate) dict_id: u64,
    /// Partition identifier owning the dictionary.
    pub(crate) part_id: u32,
    /// Cardinality of the bound dictionary.
    pub(crate) ncodes: u32,
}

/// Outcome of evaluating one dictionary code for a derived expression.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DerivedEval<'a> {
    /// Valid derived byte slice.
    Value(&'a [u8]),
    /// Explicit SQL NULL output.
    Null,
    /// SQL evaluation fault with preserved diagnostic message.
    Fault(&'a str),
}

/// Per-dictionary-part derived fingerprint table built once per `(part, expr)`.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct DerivedFingerprintTable {
    #[cfg(test)]
    binding: DictBindingId,
    #[cfg(test)]
    expr: ExprBindingKey,
    fps: Vec<[u64; 2]>,
    #[cfg(test)]
    lengths: Vec<u32>,
    #[cfg(test)]
    fault_words: Vec<u64>,
    null_words: Vec<u64>,
}

#[cfg(test)]
impl DerivedFingerprintTable {
    /// Builds a derived fingerprint table over `ncodes` using `eval(code)`.
    ///
    /// # Errors
    /// Propagates [`Self::build_reserved`] errors.
    #[cfg(test)]
    pub(crate) fn build<'a>(
        binding: DictBindingId,
        expr: ExprBindingKey,
        keys: FingerprintKeys,
        eval: impl FnMut(u32) -> DerivedEval<'a>,
    ) -> DataFusionResult<Self> {
        Self::build_reserved(binding, expr, keys, eval, None, None)
    }

    /// Builds a derived fingerprint table under `reservation`, polling `cancel`.
    ///
    /// # Errors
    /// Returns plan errors on domain overflow, resource-exhaustion on refusal, or execution errors.
    pub(crate) fn build_reserved<'a>(
        binding: DictBindingId,
        expr: ExprBindingKey,
        keys: FingerprintKeys,
        mut eval: impl FnMut(u32) -> DerivedEval<'a>,
        mut reservation: Option<&mut TrackedReservation>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        let n = binding.ncodes as usize;
        if n > PERCODE_CODE_DOMAIN {
            return Err(DataFusionError::Plan(format!(
                "cardinality {n} > {PERCODE_CODE_DOMAIN}"
            )));
        }
        let bm_w = n.div_ceil(64);
        let base_bytes = derived_table_base_bytes(n, bm_w)?;
        if let Some(res) = reservation.as_deref_mut() {
            res.try_grow(base_bytes)?;
        }
        let (mut fps, mut null_words) = (vec![[0_u64; 2]; n], vec![0_u64; bm_w]);
        #[cfg(test)]
        let (mut lengths, mut fault_words, mut prev_len) = (vec![0_u32; n], vec![0_u64; bm_w], 0);
        let (mut prev_bytes, mut has_prev, mut prev_fp) = (Vec::<u8>::new(), false, [0_u64; 2]);
        let build_res = (|| -> DataFusionResult<()> {
            for (code, fp_slot) in fps.iter_mut().enumerate() {
                if code.trailing_zeros() >= 10
                    && let Some(token) = cancel
                {
                    check_cancel(token)?;
                }
                match eval(u32::try_from(code).unwrap_or(0)) {
                    DerivedEval::Value(bytes) if has_prev && prev_bytes.as_slice() == bytes => {
                        #[cfg(test)]
                        (lengths[code] = prev_len);
                        *fp_slot = prev_fp;
                    }
                    DerivedEval::Value(bytes) => {
                        let len = measure_derived_length(bytes, expr.length_metric)?;
                        let fp = keys.fingerprint(bytes);
                        update_prev_bytes(&mut prev_bytes, bytes, reservation.as_deref_mut())?;
                        (has_prev, prev_fp, *fp_slot) = (true, fp, fp);
                        #[cfg(test)]
                        ((prev_len, lengths[code]) = (len, len));
                        let _ = len;
                    }
                    DerivedEval::Null => {
                        set_bit(&mut null_words, code);
                        has_prev = false;
                    }
                    DerivedEval::Fault(_) => {
                        #[cfg(test)]
                        set_bit(&mut fault_words, code);
                        has_prev = false;
                    }
                }
            }
            Ok(())
        })();
        let cap = prev_bytes.capacity();
        drop(prev_bytes);
        if let Some(res) = reservation.filter(|_| cap > 0) {
            let _ = res.sync(res.reserved().saturating_sub(cap));
        }
        build_res?;
        #[cfg(test)]
        return Ok(Self {
            binding,
            expr,
            fps,
            lengths,
            fault_words,
            null_words,
        });
        #[cfg(not(test))]
        Ok(Self { fps, null_words })
    }

    /// Returns the derived `[lo, hi]` fingerprint slice.
    #[inline]
    #[must_use]
    pub(crate) fn fingerprints(&self) -> &[[u64; 2]] {
        &self.fps
    }

    /// Returns `true` if `code` evaluated to SQL NULL (`[0, 0]` + null bit).
    #[inline]
    #[must_use]
    pub(crate) fn is_null(&self, code: u32) -> bool {
        test_bit(&self.null_words, code as usize)
    }
}

/// Computes exact byte allocation for derived table arrays and bitmaps.
///
/// # Errors
/// Returns [`DataFusionError::Plan`] on arithmetic overflow.
#[cfg(test)]
fn derived_table_base_bytes(ncodes: usize, bitmap_words: usize) -> DataFusionResult<usize> {
    let fp_b = ncodes.checked_mul(size_of::<[u64; 2]>());
    #[cfg(test)]
    let (bm_cnt, extra_b) = (2_usize, ncodes.checked_mul(size_of::<u32>()));
    #[cfg(not(test))]
    let (bm_cnt, extra_b) = (1_usize, Some(0_usize));
    let bm_b = bitmap_words.checked_mul(size_of::<u64>() * bm_cnt);
    fp_b.and_then(|f| bm_b.and_then(|b| f.checked_add(b)))
        .and_then(|s| extra_b.and_then(|e| s.checked_add(e)))
        .ok_or_else(|| DataFusionError::Plan("derived table byte total overflow".to_owned()))
}

/// Copies `bytes` into `prev_bytes`, admitting any capacity growth under
/// `reservation` before allocating.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` denies
/// scratch growth.
#[inline]
#[cfg(test)]
fn update_prev_bytes(
    prev_bytes: &mut Vec<u8>,
    bytes: &[u8],
    mut reservation: Option<&mut TrackedReservation>,
) -> DataFusionResult<()> {
    let old_cap = prev_bytes.capacity();
    if bytes.len() > old_cap {
        let new_cap = bytes.len().max(old_cap.saturating_mul(2));
        if let Some(res) = reservation.as_deref_mut() {
            res.try_grow(new_cap.saturating_sub(old_cap))?;
        }
        prev_bytes.reserve_exact(new_cap.saturating_sub(prev_bytes.len()));
        let actual_cap = prev_bytes.capacity();
        if actual_cap > new_cap
            && let Some(res) = reservation
        {
            res.try_grow(actual_cap - new_cap)?;
        }
    }
    prev_bytes.clear();
    prev_bytes.extend_from_slice(bytes);
    Ok(())
}

/// Execution-local binding scope storing derived tables keyed strictly by
/// `(DictBindingId, ExprBindingKey)`. Never shared across executions or queries.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct DerivedBindingScope {
    tables: HashMap<(DictBindingId, ExprBindingKey), Arc<DerivedFingerprintTable>>,
    reservation: Option<TrackedReservation>,
    #[cfg(test)]
    build_count: usize,
}

#[cfg(test)]
impl DerivedBindingScope {
    /// Creates an empty execution-local derived binding scope governed by `reservation`.
    #[must_use]
    pub(crate) fn with_reservation(reservation: TrackedReservation) -> Self {
        Self {
            tables: HashMap::new(),
            reservation: Some(reservation),
            #[cfg(test)]
            build_count: 0,
        }
    }

    /// Returns an existing derived table for `(binding, expr)` in this execution,
    /// or builds and stores it once under the scope's [`TrackedReservation`].
    ///
    /// # Errors
    /// Propagates errors from [`DerivedFingerprintTable::build_reserved`] and
    /// reservation refusal on map entry admission.
    pub(crate) fn get_or_build<'a>(
        &mut self,
        binding: DictBindingId,
        expr: ExprBindingKey,
        keys: FingerprintKeys,
        eval: impl FnMut(u32) -> DerivedEval<'a>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<DerivedFingerprintTable>> {
        if let Some(token) = cancel {
            check_cancel(token)?;
        }
        let lookup = (binding, expr.clone());
        if let Some(existing) = self.tables.get(&lookup) {
            return Ok(Arc::clone(existing));
        }
        if let Some(res) = self.reservation.as_mut() {
            let k_sz = size_of::<(
                (DictBindingId, ExprBindingKey),
                Arc<DerivedFingerprintTable>,
            )>();
            let t_sz = size_of::<DerivedFingerprintTable>().saturating_add(expr.delim.len());
            res.try_grow(k_sz.saturating_add(1).saturating_add(t_sz))?;
        }
        let tbl = DerivedFingerprintTable::build_reserved(
            binding,
            expr,
            keys,
            eval,
            self.reservation.as_mut(),
            cancel,
        )?;
        let table = Arc::new(tbl);
        #[cfg(test)]
        (self.build_count += 1);
        self.tables.insert(lookup, Arc::clone(&table));
        Ok(table)
    }

    /// Drops all retained tables and releases the scope's reservation (called on
    /// segment/part boundaries, execution teardown, cancel, or OOM).
    pub(crate) fn clear(&mut self) {
        self.tables.clear();
        if let Some(res) = self.reservation.as_mut() {
            let _ = res.sync_exact(0);
        }
    }
}

/// Measures `bytes` length under `metric`.
///
/// # Errors
/// Returns [`DataFusionError::Execution`] if `metric` is `CharLength` on
/// invalid UTF-8 or if the resulting length overflows `u32`.
#[cfg(test)]
fn measure_derived_length(bytes: &[u8], metric: DerivedLengthMetric) -> DataFusionResult<u32> {
    let len = match metric {
        DerivedLengthMetric::None => 0,
        DerivedLengthMetric::ByteLength => bytes.len(),
        DerivedLengthMetric::CharLength => {
            let s = std::str::from_utf8(bytes).map_err(|_| {
                DataFusionError::Execution("invalid UTF-8 for char_length".to_owned())
            })?;
            s.chars().count()
        }
    };
    u32::try_from(len)
        .map_err(|_| DataFusionError::Execution("derived length exceeds u32".to_owned()))
}

#[cfg(test)]
#[inline]
fn set_bit(words: &mut [u64], idx: usize) {
    words[idx / 64] |= 1_u64 << (idx % 64);
}

#[inline]
fn test_bit(words: &[u64], idx: usize) -> bool {
    let word_idx = idx / 64;
    word_idx < words.len() && ((words[word_idx] >> (idx % 64)) & 1) != 0
}

/// Length information carried by a [`DerivedWindow`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum LengthLane<'a> {
    /// Per-selected-row lengths aligned with `sel` (or `codes`).
    PerRow(&'a [u32]),
    /// Per-dictionary-code lengths indexed by `code`.
    #[cfg(test)]
    PerCode(&'a [u32]),
}

/// Per-code filter/verdict lane passed into [`CountWalk::consume`].
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum PerCodeVerdict<'a> {
    /// Every row keeps with unit verdict weight `1`.
    AllKeep,
    /// Packed 32-bit per-code entries (`bit 31 = fault`, `bits 0..31 = keep weight`).
    PerCode(&'a [u32]),
}

#[cfg(test)]
impl PerCodeVerdict<'_> {
    /// Returns `(keep_weight, is_faulted)` for `code`.
    #[inline]
    fn inspect(self, code: usize) -> (u64, bool) {
        match self {
            Self::AllKeep => (1, false),
            Self::PerCode(words) => {
                let raw = words.get(code).copied().unwrap_or(0);
                let faulted = (raw >> PC_F_VERDICT) & 1 != 0;
                let weight = u64::from(raw & PC_F_LOW);
                (weight, faulted)
            }
        }
    }
}

/// Prepared window passed to [`CountWalk::consume`].
#[derive(Clone, Copy)]
pub(crate) struct DerivedWindow<'a> {
    /// Partition identifier of this dictionary part.
    pub(crate) part_id: u32,
    /// Dictionary cardinality (`ncodes <= PERCODE_CODE_DOMAIN`).
    pub(crate) ncodes: usize,
    /// Dictionary codes for the window rows (or pre-selected codes when `sel` is `None`).
    pub(crate) codes: &'a [u32],
    /// Optional row indices selecting a subset of `codes`.
    pub(crate) sel: Option<&'a [u32]>,
    /// Optional row-level validity bitmap (`None` = all valid).
    pub(crate) row_valid: Option<&'a [u64]>,
    /// Derived `[lo, hi]` 128-bit fingerprints indexed by dictionary code.
    pub(crate) derived_fps: &'a [[u64; 2]],
    /// Optional derived per-code lengths.
    pub(crate) derived_lengths: Option<&'a [u32]>,
    /// Length lane for the window.
    pub(crate) length_lane: LengthLane<'a>,
    /// Length semantics carried by the lane.
    pub(crate) length_metric: DerivedLengthMetric,
    /// Per-code verdict/filter lane.
    #[cfg(test)]
    pub(crate) verdict: PerCodeVerdict<'a>,
    /// `true` if all codes in this window are non-null and within `0..ncodes`.
    pub(crate) all_codes_valid: bool,
    /// `true` if the predicate/verdict condition cache covers this segment.
    pub(crate) condition_cache_covered: bool,
}

#[cfg(test)]
impl<'a> DerivedWindow<'a> {
    /// Builds a [`DerivedWindow`] bound to a [`DerivedFingerprintTable`].
    #[must_use]
    pub(crate) fn from_table(
        part_id: u32,
        codes: &'a [u32],
        table: &'a DerivedFingerprintTable,
    ) -> Self {
        Self {
            part_id,
            ncodes: table.binding.ncodes as usize,
            codes,
            sel: None,
            row_valid: None,
            derived_fps: &table.fps,
            derived_lengths: Some(&table.lengths),
            length_lane: LengthLane::PerCode(&table.lengths),
            length_metric: table.expr.length_metric,
            verdict: PerCodeVerdict::AllKeep,
            all_codes_valid: true,
            condition_cache_covered: true,
        }
    }
}

/// Aggregate slot update semantics driven by [`CountWalk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountWalkSlotOp {
    /// Row multiplicity (`Count`).
    RowCount,
    /// Weighted sum of string lengths (`SumI64` / `SumU64`).
    SumLength,
    /// Weighted sum of per-code verdict values (`SumI64` / `SumU64`).
    SumVerdict,
    /// Minimum string length (`MinI64` / `MinU64`).
    MinLength,
    /// Maximum string length (`MaxI64` / `MaxU64`).
    MaxLength,
    /// Minimum `(part << 32) | code` representative (`MinCode`).
    MinCode,
    /// Maximum `(part << 32) | code` representative (`MaxCode`).
    MaxCode,
}

/// Counting and settlement strategy executed by [`CountWalk::consume`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CountWalkStrategy {
    /// Accumulate whole windows into per-part `counts` and settle in ascending code order.
    #[default]
    PartWide,
    /// Log first-seen codes in the `4,096`-entry touched list and evaluate serial decline.
    TouchedSample,
}

/// Physical plan configuring [`CountWalk`].
#[derive(Clone)]
pub(crate) struct CountWalkPlan {
    /// Target record descriptor matching the downstream [`T1`] producer.
    pub(crate) desc: RecordDesc,
    /// Semantic operation for each riding slot in `desc` (`0..desc.riding_slots()`).
    pub(crate) slot_ops: Arc<[CountWalkSlotOp]>,
    /// Whether to append `part_id as u64` as the third key word (`key_words == 3`).
    pub(crate) append_part_key: bool,
    /// Whether this query requires a populated length lane.
    pub(crate) requires_length: bool,
    /// Required length semantic when `requires_length` is `true`.
    pub(crate) expected_length_metric: DerivedLengthMetric,
    /// Execution lane width (`width <= 1` permits serial decline; `>= 2` never does).
    pub(crate) width: usize,
    /// Packed serial decline weights (`REFERENCE_DECLINE_WEIGHTS` or `0` to disable).
    pub(crate) decline_weights: u64,
    /// Counting and settlement strategy selected for [`CountWalk::consume`].
    pub(crate) strategy: CountWalkStrategy,
    /// Execution cancellation token.
    pub(crate) cancel: CancellationToken,
}

impl CountWalkPlan {
    /// Returns a copy of `self` configured with `strategy`.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_strategy(mut self, strategy: CountWalkStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Validates plan invariants against `desc` and `slot_ops`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Plan`] on incompatible key/slot descriptors.
    pub(crate) fn validate(&self) -> DataFusionResult<()> {
        let expected_kw = 2 + usize::from(self.append_part_key);
        if self.desc.key_words != expected_kw {
            return Err(DataFusionError::Plan(format!(
                "expected key_words={expected_kw}"
            )));
        }
        if self.slot_ops.len() != self.desc.riding_slots() {
            return Err(DataFusionError::Plan("slot_ops len mismatch".to_owned()));
        }
        Ok(())
    }
}

/// Weighted run of contiguous codes sharing the same live `[lo, hi]` derived image.
#[derive(Clone, Copy, Debug)]
struct WeightedRun {
    image: [u64; 2],
    rows: u64,
    weighted_len: u64,
    weighted_verdict: u64,
    min_len: u64,
    max_len: u64,
    first_code: u32,
    last_code: u32,
}

/// Snapshot of runtime counters exposed for deterministic verification.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CountWalkStats {
    /// Resident records currently buffered in the per-code hash table.
    pub(crate) live_records: usize,
    /// Touched entries logged since the last flush.
    pub(crate) touched_entries: usize,
    /// Current accumulated sample `[touched_codes, rows, opened_records]`.
    pub(crate) sample: [u64; 3],
    /// Total records flushed downstream into `T1`.
    pub(crate) flushed_records: u64,
    /// Total number of per-code table flushes executed.
    pub(crate) flushes: u64,
    /// Number of coalesced weighted runs emitted into the per-code table.
    pub(crate) runs_recorded: u64,
    /// Whether serial decline has tripped.
    pub(crate) declined: bool,
}

/// Deterministic identity hasher for bounded `u32` dictionary codes.
#[derive(Default)]
struct IdentityCodeHasher(u64);

impl Hasher for IdentityCodeHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Auxiliary per-code buffers governed under [`CountWalkAux::res`].
#[derive(Default)]
struct CountWalkAux {
    res: Option<TrackedReservation>,
    code_lengths: Vec<u32>,
    extra_meta: HashMap<u32, (u64, u64), BuildHasherDefault<IdentityCodeHasher>>,
    extra_meta_peak_bytes: usize,
    part_fps: Vec<[u64; 2]>,
    part_lens: Vec<u32>,
    part_verdicts: Vec<u32>,
}

impl CountWalkAux {
    /// Returns tracked byte capacity of auxiliary per-code buffers.
    fn bytes(&self) -> usize {
        let cur = super::hashmap_backing_bytes::<u32, (u64, u64)>(self.extra_meta.capacity());
        self.code_lengths.capacity() * size_of::<u32>()
            + self.extra_meta_peak_bytes.max(cur)
            + self.part_fps.capacity() * size_of::<[u64; 2]>()
            + self.part_lens.capacity() * size_of::<u32>()
            + self.part_verdicts.capacity() * size_of::<u32>()
    }

    /// Admits `add_bytes` against the optional auxiliary reservation.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if admission is denied.
    fn admit(&mut self, add_bytes: usize) -> DataFusionResult<()> {
        if let Some(res) = self.res.as_mut() {
            res.try_grow(add_bytes)?;
        }
        Ok(())
    }

    /// Synchronizes the auxiliary reservation to live byte capacity.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if growth admission is denied.
    fn sync(&mut self) -> DataFusionResult<()> {
        let bytes = self.bytes();
        if let Some(res) = self.res.as_mut() {
            res.sync_exact(bytes)?;
        }
        Ok(())
    }

    /// Releases all auxiliary per-code buffers and zeroes their reservation.
    fn clear(&mut self) {
        (self.code_lengths, self.extra_meta) = (Vec::new(), HashMap::default());
        self.extra_meta_peak_bytes = 0;
        (self.part_fps, self.part_lens, self.part_verdicts) = (Vec::new(), Vec::new(), Vec::new());
        if let Some(res) = self.res.as_mut() {
            let _ = res.sync_exact(0);
        }
    }
}

/// Copies `src` into `dst` (optionally padding to `pad.0`), polling `cancel` every `<= 1,024` items.
///
/// # Errors
/// Returns execution errors on cancellation or resource-exhaustion on reservation denial.
fn copy_part_vec<T: Copy>(
    dst: &mut Vec<T>,
    src: &[T],
    pad: Option<(usize, T)>,
    res: &mut Option<TrackedReservation>,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let target = pad.map_or(src.len(), |(n, _)| src.len().max(n));
    let (need, cur) = (target * size_of::<T>(), dst.capacity() * size_of::<T>());
    if let Some(r) = res.as_mut().filter(|_| need > cur) {
        r.try_grow(need - cur)?;
    }
    dst.clear();
    dst.reserve_exact(target);
    for chunk in src.chunks(1_024) {
        check_cancel(cancel)?;
        dst.extend_from_slice(chunk);
    }
    if let Some((_, fill)) = pad {
        while dst.len() < target {
            check_cancel(cancel)?;
            dst.resize((dst.len() + 1_024).min(target), fill);
        }
    }
    Ok(())
}

/// E07 per-code dictionary walk owning a caller-supplied `&mut [u64]` scratch region.
pub(crate) struct CountWalk<'a> {
    storage: &'a mut [u64],
    plan: CountWalkPlan,
    aux: CountWalkAux,
    #[cfg(test)]
    test_stats: [u64; 3],
}

impl<'a> CountWalk<'a> {
    /// Opens a [`CountWalk`] over caller-provided scratch `storage`.
    ///
    /// # Errors
    /// Returns plan, execution (cancel), or resource-exhaustion errors if `storage` is undersized.
    pub(crate) fn try_open(storage: &'a mut [u64], plan: CountWalkPlan) -> DataFusionResult<Self> {
        check_cancel(&plan.cancel)?;
        plan.validate()?;
        let rec_words = plan.desc.words();
        let needed = countwalk_storage_words(rec_words)?;
        if storage.len() < needed {
            let m = format!("countwalk requires {needed} words, got {}", storage.len());
            return Err(DataFusionError::ResourcesExhausted(m));
        }
        storage[..RECORDS_BASE_WORDS].fill(0);
        let sample_off = RECORDS_BASE_WORDS + PERCODE_RECORDS * rec_words + REC_INDEX_WORDS;
        storage[sample_off..sample_off + PERCODE_SAMPLE_COUNTERS].fill(0);
        storage[HEADER_WIDTH] = plan.width as u64;
        storage[HEADER_WEIGHTS] = plan.decline_weights;
        storage[HEADER_REC_WORDS] = rec_words as u64;
        Ok(Self {
            storage,
            plan,
            aux: CountWalkAux::default(),
            #[cfg(test)]
            test_stats: [0; 3],
        })
    }

    /// Attaches an explicit [`TrackedReservation`] governing auxiliary per-code buffers.
    #[must_use]
    pub(crate) fn with_aux_reservation(mut self, reservation: TrackedReservation) -> Self {
        self.aux.res = Some(reservation);
        self
    }

    /// Accumulates `window` into per-part `counts` or the `4,096`-entry touched log,
    /// folding and evaluating serial decline under [`CountWalkStrategy::TouchedSample`].
    ///
    /// # Errors
    /// Propagates cancellation, auxiliary admission, overflow, or downstream `T1` spill failures.
    pub(crate) fn consume(
        &mut self,
        window: DerivedWindow<'_>,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<FrontDecision> {
        let touched = self.plan.strategy == CountWalkStrategy::TouchedSample;
        if let Some(d) = self.begin_consume(&window, touched, (producer, sink))? {
            return Ok(d);
        }
        if touched {
            self.accumulate_counts(&window, true, (producer, sink))?;
            self.fold_touched_list((producer, sink))?;
            let _ = self.maybe_serial_decline((producer, sink))?;
        } else {
            self.storage[HEADER_FLAGS] |= FLAG_CW_ACTIVE;
            self.prepare_part_tables(&window)?;
            self.accumulate_counts(&window, false, (producer, sink))?;
        }
        Ok(FrontDecision::Consumed)
    }

    /// Validates `window`, settles prior mode/part transitions, preflights, and prepares lengths.
    ///
    /// # Errors
    /// Propagates cancellation, auxiliary admission, or downstream `T1` spill failures.
    fn begin_consume(
        &mut self,
        window: &DerivedWindow<'_>,
        touched: bool,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<Option<FrontDecision>> {
        check_cancel(&self.plan.cancel)?;
        if self.storage[HEADER_FLAGS] & FLAG_DECLINED != 0 {
            return Ok(Some(FrontDecision::Declined));
        }
        let bad = !window.condition_cache_covered
            || !window.all_codes_valid
            || window.ncodes > PERCODE_CODE_DOMAIN
            || window.derived_fps.len() < window.ncodes
            || (self.plan.requires_length
                && window.length_metric != self.plan.expected_length_metric);
        if bad {
            self.settle_and_decline(out)?;
            return Ok(Some(FrontDecision::Declined));
        }
        if !touched && self.ntouch() > 0 {
            self.fold_touched_list((out.0, out.1))?;
        } else if touched && self.storage[HEADER_FLAGS] & FLAG_CW_ACTIVE != 0 {
            self.settle_part((out.0, out.1))?;
        }
        let has_part = self.storage[HEADER_FLAGS] & FLAG_HAS_PART != 0;
        let cur_part = u32::try_from(self.storage[HEADER_PART]).unwrap_or(u32::MAX);
        if has_part && cur_part != window.part_id {
            self.settle_pending((out.0, out.1))?;
            self.flush_map(out.0, out.1)?;
            self.reset_part_state();
            if touched && self.maybe_serial_decline((out.0, out.1))? {
                return Ok(Some(FrontDecision::Declined));
            }
        }
        self.storage[HEADER_PART] = u64::from(window.part_id);
        self.storage[HEADER_NCODES] = window.ncodes as u64;
        self.storage[HEADER_FLAGS] |= FLAG_HAS_PART;
        if let Some(d) = self.preflight_selected_rows(window, (out.0, out.1))? {
            return Ok(Some(d));
        }
        if !self.prepare_lengths(window)? {
            self.settle_and_decline(out)?;
            return Ok(Some(FrontDecision::Declined));
        }
        Ok(None)
    }

    /// Settles pending counts, flushes the map to `producer`, and clears all scratch storage.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    pub(crate) fn finish(
        mut self,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        check_cancel(&self.plan.cancel)?;
        let res = self.settle_pending((producer, sink));
        let res = res.and_then(|()| self.flush_map(producer, sink));
        self.release_scratch();
        res
    }

    /// Test-only finalization returning final [`CountWalkStats`] after settlement.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    #[cfg(test)]
    pub(crate) fn finish_stats(
        mut self,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<CountWalkStats> {
        check_cancel(&self.plan.cancel)?;
        self.settle_pending((producer, sink))?;
        self.flush_map(producer, sink)?;
        let stats = self.stats();
        self.release_scratch();
        Ok(stats)
    }

    /// Returns a snapshot of runtime counters for assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn stats(&self) -> CountWalkStats {
        let b = self.sample_base();
        CountWalkStats {
            live_records: usize::try_from(self.storage[HEADER_NRECS]).unwrap_or(usize::MAX),
            touched_entries: usize::try_from(self.storage[HEADER_NTOUCH]).unwrap_or(usize::MAX),
            sample: [self.storage[b], self.storage[b + 1], self.storage[b + 2]],
            flushed_records: self.test_stats[0],
            flushes: self.test_stats[1],
            runs_recorded: self.test_stats[2],
            declined: self.storage[HEADER_FLAGS] & FLAG_DECLINED != 0,
        }
    }

    /// Checks selected kept rows for faults, `[0, 0]` images, or out-of-range codes.
    ///
    /// # Errors
    /// Propagates cancellation or `T1` spill failures on pre-decline flush.
    fn preflight_selected_rows(
        &mut self,
        window: &DerivedWindow<'_>,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<Option<FrontDecision>> {
        let n = window.sel.map_or(window.codes.len(), <[u32]>::len);
        for i in 0..n {
            if i & 1023 == 1023 {
                check_cancel(&self.plan.cancel)?;
            }
            let row_idx = window.sel.map_or(i, |s| s[i] as usize);
            if window.row_valid.is_some_and(|v| !test_bit(v, row_idx)) {
                continue;
            }
            let code = window.codes[row_idx] as usize;
            #[cfg(test)]
            let (weight, verdict_fault) = window.verdict.inspect(code);
            #[cfg(not(test))]
            let (weight, verdict_fault) = (1_u64, false);
            let bad = code >= window.ncodes || verdict_fault;
            if bad || (weight != 0 && window.derived_fps[code] == [0, 0]) {
                self.settle_and_decline(out)?;
                return Ok(Some(FrontDecision::Declined));
            }
        }
        Ok(None)
    }

    /// Resolves per-row lengths into `aux.code_lengths`, polling cancel every `<= 1,024` steps.
    ///
    /// # Errors
    /// Returns execution errors on cancellation or resource-exhaustion on denied admission.
    fn prepare_lengths(&mut self, window: &DerivedWindow<'_>) -> DataFusionResult<bool> {
        let is_per_code = {
            #[cfg(test)]
            {
                matches!(window.length_lane, LengthLane::PerCode(_))
            }
            #[cfg(not(test))]
            false
        };
        if !self.plan.requires_length || window.derived_lengths.is_some() || is_per_code {
            return Ok(true);
        }
        #[cfg(test)]
        let LengthLane::PerRow(row_lens) = window.length_lane else {
            return Ok(false);
        };
        #[cfg(not(test))]
        let LengthLane::PerRow(row_lens) = window.length_lane;
        let n = window.sel.map_or(window.codes.len(), <[u32]>::len);
        if row_lens.len() < n {
            return Ok(false);
        }
        if self.aux.code_lengths.len() < window.ncodes {
            let (dst, res, c) = (
                &mut self.aux.code_lengths,
                &mut self.aux.res,
                &self.plan.cancel,
            );
            copy_part_vec(dst, &[], Some((window.ncodes, u32::MAX)), res, c)?;
            self.aux.sync()?;
        }
        for (i, &len) in row_lens[..n].iter().enumerate() {
            if i & 1023 == 1023 {
                check_cancel(&self.plan.cancel)?;
            }
            let row_idx = window.sel.map_or(i, |s| s[i] as usize);
            if window.row_valid.is_some_and(|v| !test_bit(v, row_idx)) {
                continue;
            }
            let slot = &mut self.aux.code_lengths[window.codes[row_idx] as usize];
            if *slot == u32::MAX {
                *slot = len;
            } else if *slot != len {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Populates active-part tables once per part under `self.aux`.
    ///
    /// # Errors
    /// Returns execution errors on cancellation or resource-exhaustion on denied admission.
    fn prepare_part_tables(&mut self, window: &DerivedWindow<'_>) -> DataFusionResult<()> {
        let (n, cancel) = (window.ncodes, &self.plan.cancel);
        if self.aux.part_fps.len() < n {
            copy_part_vec(
                &mut self.aux.part_fps,
                &window.derived_fps[..n],
                None,
                &mut self.aux.res,
                cancel,
            )?;
        }
        #[cfg(test)]
        let len_src = if !self.plan.requires_length {
            None
        } else if let Some(lens) = window.derived_lengths {
            Some(&lens[..n])
        } else if let LengthLane::PerCode(lens) = window.length_lane {
            Some(&lens[..n])
        } else {
            None
        };
        #[cfg(not(test))]
        let len_src = self
            .plan
            .requires_length
            .then_some(window.derived_lengths)
            .flatten()
            .map(|lens| &lens[..n]);
        if let Some(src) = len_src
            && self.aux.part_lens.len() < n
        {
            copy_part_vec(
                &mut self.aux.part_lens,
                src,
                None,
                &mut self.aux.res,
                cancel,
            )?;
        }
        #[cfg(test)]
        if self.plan.slot_ops.contains(&CountWalkSlotOp::SumVerdict)
            && let PerCodeVerdict::PerCode(words) = window.verdict
            && self.aux.part_verdicts.len() < n
        {
            let slice = &words[..words.len().min(n)];
            let (dst, res) = (&mut self.aux.part_verdicts, &mut self.aux.res);
            copy_part_vec(dst, slice, Some((n, 0)), res, cancel)?;
        }
        self.aux.sync()
    }

    /// Accumulates per-code counts into part `counts` or the `4,096`-entry touched log.
    ///
    /// # Errors
    /// Propagates cancellation, overflow, auxiliary admission, or downstream `T1` spill errors.
    fn accumulate_counts(
        &mut self,
        window: &DerivedWindow<'_>,
        touched: bool,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<()> {
        let has_verdict = self.plan.slot_ops.contains(&CountWalkSlotOp::SumVerdict);
        let req_len = self.plan.requires_length;
        let n = window.sel.map_or(window.codes.len(), <[u32]>::len);
        for i in 0..n {
            if i & 1023 == 1023 {
                check_cancel(&self.plan.cancel)?;
            }
            let row_idx = window.sel.map_or(i, |s| s[i] as usize);
            if window.row_valid.is_some_and(|v| !test_bit(v, row_idx)) {
                continue;
            }
            let code = window.codes[row_idx] as usize;
            #[cfg(test)]
            let (weight, _) = window.verdict.inspect(code);
            #[cfg(not(test))]
            let weight = 1_u64;
            if weight == 0 {
                continue;
            }
            let mut prev = self.read_count(code);
            if prev == u32::MAX {
                if touched {
                    self.fold_touched_list((out.0, out.1))?;
                } else {
                    self.settle_part((out.0, out.1))?;
                }
                prev = self.read_count(code);
            }
            if touched && prev == 0 {
                if self.ntouch() >= PERCODE_TOUCHED_LIST {
                    self.fold_touched_list((out.0, out.1))?;
                }
                let c_u32 = u32::try_from(code).unwrap_or(0);
                let len = if !req_len {
                    0
                } else if let Some(lens) = window.derived_lengths {
                    u64::from(lens[code])
                } else {
                    match window.length_lane {
                        #[cfg(test)]
                        LengthLane::PerCode(lens) => u64::from(lens[code]),
                        LengthLane::PerRow(_) => u64::from(self.aux.code_lengths[code]),
                    }
                };
                let f = self.pack_touched_meta(c_u32, len, weight, req_len, has_verdict)?;
                self.append_touched(window.derived_fps[code], f, c_u32);
                self.write_count(code, 1);
                if self.ntouch() >= PERCODE_TOUCHED_LIST {
                    self.fold_touched_list((out.0, out.1))?;
                }
            } else {
                self.write_count(code, prev + 1);
            }
        }
        Ok(())
    }

    /// Evaluates serial decline if `sample_rows >= PERCODE_SAMPLE_WINDOW_ROWS`.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures on decline settlement.
    fn maybe_serial_decline(
        &mut self,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<bool> {
        let b = self.sample_base();
        if self.storage[b + 1] < PERCODE_SAMPLE_WINDOW_ROWS {
            return Ok(false);
        }
        let (r0, r1, r2) = (self.storage[b], self.storage[b + 1], self.storage[b + 2]);
        let decline = serial_declines(self.plan.width, r0, r1, r2, self.plan.decline_weights);
        self.storage[b..b + PERCODE_SAMPLE_COUNTERS].fill(0);
        if decline {
            self.settle_and_decline(out)?;
        }
        Ok(decline)
    }

    /// Settles pending counts, flushes the map, resets part state, and marks declined.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    fn settle_and_decline(
        &mut self,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<()> {
        self.settle_pending((out.0, out.1))?;
        self.flush_map(out.0, out.1)?;
        self.reset_part_state();
        self.storage[HEADER_FLAGS] |= FLAG_DECLINED;
        Ok(())
    }

    /// Settles any pending part counts or touched entries for the active part.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    fn settle_pending(&mut self, out: (&mut T1<'_>, &mut impl BlockSink)) -> DataFusionResult<()> {
        if self.storage[HEADER_FLAGS] & FLAG_CW_ACTIVE != 0 {
            self.settle_part((out.0, out.1))?;
        }
        if self.ntouch() > 0 {
            self.fold_touched_list(out)?;
        }
        Ok(())
    }

    /// Walks live codes `0..ncodes` in ascending code order, folding adjacent equal images.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    fn settle_part(&mut self, out: (&mut T1<'_>, &mut impl BlockSink)) -> DataFusionResult<()> {
        self.storage[HEADER_FLAGS] &= !FLAG_CW_ACTIVE;
        let ncodes = usize::try_from(self.storage[HEADER_NCODES])
            .unwrap_or(0)
            .min(self.aux.part_fps.len());
        if ncodes == 0 {
            return Ok(());
        }
        let part_id = u32::try_from(self.storage[HEADER_PART]).unwrap_or(u32::MAX);
        let has_verdict = self.plan.slot_ops.contains(&CountWalkSlotOp::SumVerdict);
        let req_len = self.plan.requires_length;
        let mut active: Option<WeightedRun> = None;
        for code in 0..ncodes {
            if code & 1023 == 1023 {
                check_cancel(&self.plan.cancel)?;
            }
            let cnt = self.read_count(code);
            if cnt == 0 {
                continue;
            }
            self.write_count(code, 0);
            let len = if !req_len {
                0
            } else if !self.aux.part_lens.is_empty() {
                u64::from(self.aux.part_lens[code])
            } else {
                u64::from(self.aux.code_lengths.get(code).copied().unwrap_or(0))
            };
            let weight = if has_verdict && !self.aux.part_verdicts.is_empty() {
                u64::from(self.aux.part_verdicts[code] & PC_F_LOW)
            } else {
                1
            };
            let c_u32 = u32::try_from(code).unwrap_or(0);
            let run_in = (c_u32, self.aux.part_fps[code], u64::from(cnt), len, weight);
            self.step_weighted_run(&mut active, Some(run_in), part_id, (out.0, out.1))?;
        }
        self.step_weighted_run(&mut active, None, part_id, out)?;
        Ok(())
    }

    /// Sorts touched entries by ascending `code`, folds runs, and credits sample counters.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    fn fold_touched_list(
        &mut self,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<u64> {
        let ntouch = self.ntouch();
        if ntouch == 0 {
            return Ok(0);
        }
        let end = TOUCHED_BASE_WORDS + ntouch * PERCODE_TOUCHED_ENTRY_WORDS;
        let (chunks, _) = self.storage[TOUCHED_BASE_WORDS..end].as_chunks_mut::<3>();
        sort_touched_by_code(chunks, &self.plan.cancel)?;
        let part_id = u32::try_from(self.storage[HEADER_PART]).unwrap_or(u32::MAX);
        let has_verdict = self.plan.slot_ops.contains(&CountWalkSlotOp::SumVerdict);
        let req_len = self.plan.requires_length;
        let (mut total_rows, mut active) = (0_u64, None);
        for idx in 0..ntouch {
            if idx & 1023 == 1023 {
                check_cancel(&self.plan.cancel)?;
            }
            let off = TOUCHED_BASE_WORDS + idx * PERCODE_TOUCHED_ENTRY_WORDS;
            let (img, w2) = (
                [self.storage[off], self.storage[off + 1]],
                self.storage[off + 2],
            );
            let code_u32 = u32::try_from(w2 & u64::from(u32::MAX)).unwrap_or(0);
            let cnt = self.read_count(code_u32 as usize);
            if cnt == 0 {
                continue;
            }
            self.write_count(code_u32 as usize, 0);
            let rows = u64::from(cnt);
            total_rows += rows;
            let f = u32::try_from(w2 >> 32).unwrap_or(0);
            let (len, weight) = self.unpack_touched_meta(code_u32, f, req_len, has_verdict);
            let run_in = (code_u32, img, rows, len, weight);
            self.step_weighted_run(&mut active, Some(run_in), part_id, (out.0, out.1))?;
        }
        self.step_weighted_run(&mut active, None, part_id, out)?;
        self.storage[HEADER_NTOUCH] = 0;
        let _ = self.aux.sync();
        let base = self.sample_base();
        self.storage[base] += ntouch as u64;
        self.storage[base + 1] += total_rows;
        Ok(total_rows)
    }

    /// Merges adjacent equal-image entries into `active`, or flushes `active` on `None`.
    ///
    /// # Errors
    /// Propagates downstream `T1` push/spill failures on run flush.
    fn step_weighted_run(
        &mut self,
        active: &mut Option<WeightedRun>,
        next: Option<(u32, [u64; 2], u64, u64, u64)>,
        part_id: u32,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<()> {
        let Some((code, img, rows, len, weight)) = next else {
            return active
                .take()
                .map_or(Ok(()), |r| self.record_run(r, part_id, out));
        };
        if let Some(run) = active
            && run.image == img
        {
            run.rows += rows;
            run.weighted_len += rows * len;
            run.weighted_verdict += rows * weight;
            run.min_len = run.min_len.min(len);
            run.max_len = run.max_len.max(len);
            run.last_code = code;
            return Ok(());
        }
        if let Some(done_run) = active.take() {
            self.record_run(done_run, part_id, out)?;
        }
        let (wl, wv) = (rows * len, rows * weight);
        *active = Some(WeightedRun {
            image: img,
            rows,
            weighted_len: wl,
            weighted_verdict: wv,
            min_len: len,
            max_len: len,
            first_code: code,
            last_code: code,
        });
        Ok(())
    }

    /// Appends one `[lo, hi, (f << 32) | code]` entry to the `4,096`-entry touched log.
    #[inline]
    fn append_touched(&mut self, img: [u64; 2], f: u32, code: u32) {
        let idx = self.ntouch();
        let off = TOUCHED_BASE_WORDS + idx * PERCODE_TOUCHED_ENTRY_WORDS;
        (self.storage[off], self.storage[off + 1]) = (img[0], img[1]);
        self.storage[off + 2] = (u64::from(f) << 32) | u64::from(code);
        self.storage[HEADER_NTOUCH] = (idx + 1) as u64;
    }

    /// Packs length and verdict metadata, falling back to `aux.extra_meta` when needed.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] if auxiliary admission is denied.
    fn pack_touched_meta(
        &mut self,
        code: u32,
        len: u64,
        weight: u64,
        req_len: bool,
        has_sum_verdict: bool,
    ) -> DataFusionResult<u32> {
        let inline = match (req_len, has_sum_verdict) {
            (true, true) if weight == 1 && len <= u64::from(PC_F_LOW) => {
                Some((1_u32 << PC_F_VERDICT) | u32::try_from(len).unwrap_or(0))
            }
            (true, true) => None,
            (false, true) => u32::try_from(weight).ok(),
            (true, false) => u32::try_from(len).ok(),
            (false, false) => Some(0),
        };
        if let Some(f) = inline {
            return Ok(f);
        }
        if !self.aux.extra_meta.contains_key(&code)
            && self.aux.extra_meta.len() >= self.aux.extra_meta.capacity()
        {
            let next_phys = super::hashmap_next_backing_bytes::<u32, (u64, u64)>(
                self.aux.extra_meta.capacity(),
            );
            self.aux.admit(next_phys)?;
        }
        self.aux.extra_meta.insert(code, (len, weight));
        let phys = super::hashmap_backing_bytes::<u32, (u64, u64)>(self.aux.extra_meta.capacity());
        self.aux.extra_meta_peak_bytes = self.aux.extra_meta_peak_bytes.max(phys);
        self.aux.sync()?;
        Ok(0)
    }

    /// Unpacks length and verdict metadata from `aux.extra_meta` or inline touched flags.
    #[inline]
    fn unpack_touched_meta(
        &mut self,
        code: u32,
        f: u32,
        req_len: bool,
        has_sum_verdict: bool,
    ) -> (u64, u64) {
        if let Some(pair) = self.aux.extra_meta.remove(&code) {
            return pair;
        }
        match (req_len, has_sum_verdict) {
            (true, true) => (u64::from(f & PC_F_LOW), 1),
            (false, true) => (0, u64::from(f)),
            (true, false) => (u64::from(f), 1),
            (false, false) => (0, 1),
        }
    }

    /// Inserts or folds a completed [`WeightedRun`] into the per-code hash map.
    ///
    /// # Errors
    /// Propagates downstream `T1` spill errors or internal hash-table saturation errors.
    fn record_run(
        &mut self,
        run: WeightedRun,
        part_id: u32,
        out: (&mut T1<'_>, &mut impl BlockSink),
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        (self.test_stats[2] += 1);
        let rec_words = self.plan.desc.words();
        let kw = self.plan.desc.key_words;
        let key_buf = [run.image[0], run.image[1], u64::from(part_id)];
        let home = KeyHash::of(&key_buf[..kw]).home(14, 0);
        if let Some(rec_idx) = self.probe_slot(home, &key_buf[..kw], rec_words) {
            return self.fold_run_into_record(rec_idx, run, part_id);
        }
        if self.nrecs() >= PERCODE_RECORDS {
            self.flush_map(out.0, out.1)?;
        }
        let rec_idx = self.insert_record(home, &key_buf[..kw])?;
        self.fold_run_into_record(rec_idx, run, part_id)?;
        self.storage[self.sample_base() + 2] += 1;
        Ok(())
    }

    /// Probes the linear-probed hash table for `key`, returning its record index if present.
    fn probe_slot(&self, home: usize, key: &[u64], rec_words: usize) -> Option<usize> {
        let (mask, kw) = (PERCODE_HASH_SLOTS - 1, key.len());
        let slots_off = PERCODE_HEADER_WORDS + COUNTS_WORDS;
        for step in 0..PERCODE_HASH_SLOTS {
            let raw = T1::read_u32(self.storage, slots_off, (home + step) & mask);
            if raw == 0 {
                return None;
            }
            let rec_idx = (raw - 1) as usize;
            let off = RECORDS_BASE_WORDS + rec_idx * rec_words;
            if self.storage[off..off + kw] == *key {
                return Some(rec_idx);
            }
        }
        None
    }

    /// Opens a fresh record slot for `key` and inserts its 1-based handle into the hash table.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Internal`] if the hash table or record counter overflows.
    fn insert_record(&mut self, home: usize, key: &[u64]) -> DataFusionResult<usize> {
        let (mask, rec_w, rec_idx) = (PERCODE_HASH_SLOTS - 1, self.plan.desc.words(), self.nrecs());
        let off = RECORDS_BASE_WORDS + rec_idx * rec_w;
        open_record_keys(&self.plan.desc, &mut self.storage[off..off + rec_w], key);
        let slots_off = PERCODE_HEADER_WORDS + COUNTS_WORDS;
        let slot = (0..PERCODE_HASH_SLOTS)
            .map(|step| (home + step) & mask)
            .find(|&s| T1::read_u32(self.storage, slots_off, s) == 0)
            .ok_or_else(|| DataFusionError::Internal("per-code hash table saturated".to_owned()))?;
        let next = u32::try_from(rec_idx + 1)
            .map_err(|_| DataFusionError::Internal("per-code record index overflow".to_owned()))?;
        T1::write_u32(self.storage, slots_off, slot, next);
        self.storage[HEADER_NRECS] = (rec_idx + 1) as u64;
        Ok(rec_idx)
    }

    /// Encodes `run` into a temporary record and folds it into record slot `rec_idx`.
    ///
    /// # Errors
    /// Propagates [`fold_record`] descriptor/overflow failures.
    fn fold_run_into_record(
        &mut self,
        rec_idx: usize,
        run: WeightedRun,
        part_id: u32,
    ) -> DataFusionResult<()> {
        let rec_words = self.plan.desc.words();
        let (mut stack_buf, mut heap_buf) = ([0_u64; 16], Vec::new());
        let src = if rec_words <= stack_buf.len() {
            &mut stack_buf[..rec_words]
        } else {
            heap_buf.resize(rec_words, 0);
            &mut heap_buf[..rec_words]
        };
        let key_buf = [run.image[0], run.image[1], u64::from(part_id)];
        open_record_keys(&self.plan.desc, src, &key_buf[..self.plan.desc.key_words]);
        if self.plan.desc.implicit_count {
            src[self.plan.desc.sentinel()] = 1 + run.rows;
        }
        let min_c = CodeRepresentative::new(part_id, run.first_code).word();
        let max_c = CodeRepresentative::new(part_id, run.last_code).word();
        for (idx, &op) in self.plan.slot_ops.iter().enumerate() {
            let off = self.plan.desc.slot(idx).offset;
            src[off] = match op {
                CountWalkSlotOp::RowCount => run.rows,
                CountWalkSlotOp::SumLength => run.weighted_len,
                CountWalkSlotOp::SumVerdict => run.weighted_verdict,
                CountWalkSlotOp::MinLength => run.min_len,
                CountWalkSlotOp::MaxLength => run.max_len,
                CountWalkSlotOp::MinCode => min_c,
                CountWalkSlotOp::MaxCode => max_c,
            };
            set_record_valid(&self.plan.desc, src, idx);
        }
        if self.plan.desc.implicit_count {
            set_record_valid(&self.plan.desc, src, self.plan.desc.slots.len() - 1);
        }
        let off = RECORDS_BASE_WORDS + rec_idx * rec_words;
        fold_record(
            &self.plan.desc,
            &mut self.storage[off..off + rec_words],
            src,
        )
    }

    /// Flushes buffered per-code map records into `producer`, preserving unsettled counts.
    ///
    /// # Errors
    /// Propagates cancellation or downstream `T1` push/spill failures.
    pub(crate) fn flush_map(
        &mut self,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let (nrecs, rec_words) = (self.nrecs(), self.plan.desc.words());
        if nrecs > 0 {
            let id_base = RECORDS_BASE_WORDS + PERCODE_RECORDS * rec_words;
            for k in 0..nrecs {
                if k & 1023 == 1023 {
                    check_cancel(&self.plan.cancel)?;
                }
                self.storage[id_base + k] = k as u64;
                let off = RECORDS_BASE_WORDS + k * rec_words;
                producer.push(&self.storage[off..off + rec_words], sink)?;
            }
            #[cfg(test)]
            (self.test_stats[0] += nrecs as u64);
            #[cfg(test)]
            (self.test_stats[1] += 1);
        }
        let slots_base = PERCODE_HEADER_WORDS + COUNTS_WORDS;
        self.storage[slots_base..slots_base + SLOTS_WORDS].fill(0);
        self.storage[HEADER_NRECS] = 0;
        Ok(())
    }

    /// Clears per-part counts, hash slots, touched count, and auxiliary buffers.
    fn reset_part_state(&mut self) {
        let dom = PERCODE_CODE_DOMAIN;
        let ncodes = usize::try_from(self.storage[HEADER_NCODES])
            .unwrap_or(dom)
            .min(dom);
        let count_words = ncodes.div_ceil(2);
        self.storage[PERCODE_HEADER_WORDS..PERCODE_HEADER_WORDS + count_words].fill(0);
        let slots_base = PERCODE_HEADER_WORDS + COUNTS_WORDS;
        self.storage[slots_base..slots_base + SLOTS_WORDS].fill(0);
        self.storage[HEADER_NRECS] = 0;
        self.storage[HEADER_NTOUCH] = 0;
        self.storage[HEADER_FLAGS] &= !(FLAG_HAS_PART | FLAG_CW_ACTIVE);
        self.aux.clear();
    }

    /// Zeroes all fixed scratch headers, sample counters, and auxiliary allocations.
    fn release_scratch(&mut self) {
        self.storage[..RECORDS_BASE_WORDS].fill(0);
        let sb = self.sample_base();
        self.storage[sb..sb + PERCODE_SAMPLE_COUNTERS].fill(0);
        self.aux.clear();
    }

    #[inline]
    fn nrecs(&self) -> usize {
        usize::try_from(self.storage[HEADER_NRECS]).unwrap_or(PERCODE_RECORDS)
    }

    #[inline]
    fn ntouch(&self) -> usize {
        usize::try_from(self.storage[HEADER_NTOUCH]).unwrap_or(PERCODE_TOUCHED_LIST)
    }

    #[inline]
    fn read_count(&self, code: usize) -> u32 {
        T1::read_u32(self.storage, PERCODE_HEADER_WORDS, code)
    }

    #[inline]
    fn write_count(&mut self, code: usize, val: u32) {
        T1::write_u32(self.storage, PERCODE_HEADER_WORDS, code, val);
    }

    #[inline]
    fn sample_base(&self) -> usize {
        RECORDS_BASE_WORDS + PERCODE_RECORDS * self.plan.desc.words() + REC_INDEX_WORDS
    }
}

/// Sorts touched entries `[lo, hi, (f << 32) | code]` in-place by `code`, polling `cancel`.
///
/// # Errors
/// Returns [`DataFusionError::Execution`] on cancellation.
fn sort_touched_by_code(
    entries: &mut [[u64; 3]],
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let n = entries.len();
    if n <= 1 {
        return Ok(());
    }
    let mut ops = 0_usize;
    for start in (0..n / 2).rev() {
        sift_down_touched(entries, start, n, &mut ops, cancel)?;
    }
    for end in (1..n).rev() {
        entries.swap(0, end);
        sift_down_touched(entries, 0, end, &mut ops, cancel)?;
    }
    Ok(())
}

/// Restores the max-heap invariant below `root` while polling `cancel` every `1,024` steps.
///
/// # Errors
/// Returns [`DataFusionError::Execution`] on cancellation.
fn sift_down_touched(
    entries: &mut [[u64; 3]],
    mut root: usize,
    len: usize,
    ops: &mut usize,
    cancel: &CancellationToken,
) -> DataFusionResult<()> {
    let key = |e: &[u64; 3]| u32::try_from(e[2] & u64::from(u32::MAX)).unwrap_or(0);
    while 2 * root + 1 < len {
        *ops += 1;
        if *ops >= 1_024 {
            check_cancel(cancel)?;
            *ops = 0;
        }
        let (left, right) = (2 * root + 1, 2 * root + 2);
        let mut best = if key(&entries[left]) > key(&entries[root]) {
            left
        } else {
            root
        };
        if right < len && key(&entries[right]) > key(&entries[best]) {
            best = right;
        }
        if best == root {
            break;
        }
        entries.swap(root, best);
        root = best;
    }
    Ok(())
}

/// Execution-bound `COUNT(*) > K` / `>= K` floor threshold.
///
/// `k = None` represents SQL `NULL`, which evaluates `COUNT(*) > NULL` /
/// `>= NULL` to UNKNOWN and rejects every group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartHavingFloor {
    /// Bound `K` threshold (`None` for SQL `NULL`).
    pub(crate) k: Option<i64>,
    /// `true` for `COUNT(*) > K`, `false` for `COUNT(*) >= K`.
    pub(crate) strict_gt: bool,
}

impl PartHavingFloor {
    /// Converts `self` to an inclusive `u64` minimum count threshold, or `None`
    /// if every group is rejected (`NULL` threshold or `> i64::MAX`).
    #[inline]
    #[must_use]
    pub(crate) const fn min_count(self) -> Option<u64> {
        let Some(k) = self.k else {
            return None;
        };
        match (self.strict_gt, k) {
            (true, i64::MAX) => None,
            (true, ..0) | (false, ..=0) => Some(0),
            (true, _) => Some((k + 1).cast_unsigned()),
            (false, _) => Some(k.cast_unsigned()),
        }
    }
}

/// One partial `(image, part)` group entry produced by [`CountWalk`] + [`T1`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartHavingEntry {
    /// Derived 128-bit group key image (`[lo, hi]`).
    pub(crate) key_image: [u64; 2],
    /// Dictionary part identifier (`0` after canonical reduction).
    pub(crate) part_id: u32,
    /// Group row count for `(key_image, part_id)`.
    pub(crate) count: u64,
    /// Minimum `(part << 32) | code` observed in this part.
    pub(crate) min_rep: CodeRepresentative,
    /// Accumulated length or rider sum (`0` if unused).
    pub(crate) rider_sum: u64,
}

/// Final surviving group emitted once after summing counts across parts and
/// resolving `MIN(text)` only for surviving multi-part groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartHavingWinner<T> {
    /// Canonical key image with `part` cleared (`0`).
    pub(crate) key_image: [u64; 2],
    /// Summed group count across all parts.
    pub(crate) total_count: u64,
    /// Summed rider value across all parts.
    pub(crate) total_rider: u64,
    /// Winning representative `(part << 32) | code`.
    pub(crate) winning_rep: CodeRepresentative,
    /// Single-render output text for `winning_rep`.
    pub(crate) rendered: T,
}

/// Builds a `parted_having` [`RecordDesc`] (`key_words=3`, `route_words=2`, `MinCode`).
///
/// # Errors
/// Propagates [`RecordDesc::try_new`] errors.
pub(crate) fn parted_having_record_desc(with_length_sum: bool) -> DataFusionResult<RecordDesc> {
    let s1 = [SlotKind::Count, SlotKind::SumU64, SlotKind::MinCode];
    let s0 = [SlotKind::Count, SlotKind::MinCode];
    RecordDesc::try_new(
        3,
        2,
        if with_length_sum { &s1 } else { &s0 },
        Some(0),
        false,
    )
}

/// Streams reduced `(image, part)` partial entries under `floor` into `on_winner`,
/// polling cancellation at `CANCEL_POLL_INTERVAL` boundaries with zero internal allocation.
///
/// # Errors
/// Returns [`DataFusionError`] on cancellation, comparison, rendering, or sink failure.
pub(crate) fn reduce_parted_having_into<T>(
    entries: &mut [PartHavingEntry],
    floor: PartHavingFloor,
    cancel: &super::topk::CancelFlag,
    mut compare_bytes: impl FnMut(
        CodeRepresentative,
        CodeRepresentative,
    ) -> DataFusionResult<std::cmp::Ordering>,
    mut render_winner: impl FnMut(CodeRepresentative) -> DataFusionResult<T>,
    mut on_winner: impl FnMut(PartHavingWinner<T>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    cancel.check_boundary()?;
    let Some(min_count) = floor.min_count() else {
        return Ok(());
    };
    entries.sort_unstable_by(|a, b| {
        a.key_image
            .cmp(&b.key_image)
            .then(a.part_id.cmp(&b.part_id))
    });
    let mut i = 0;
    let mut step = 0_usize;
    while i < entries.len() {
        if step.is_multiple_of(super::topk::CANCEL_POLL_INTERVAL) {
            cancel.check_hot(step)?;
        }
        step = step.saturating_add(1);
        let img = entries[i].key_image;
        let (mut j, mut cnt, mut rider) = (i + 1, entries[i].count, entries[i].rider_sum);
        while j < entries.len() && entries[j].key_image == img {
            if step.is_multiple_of(super::topk::CANCEL_POLL_INTERVAL) {
                cancel.check_hot(step)?;
            }
            step = step.saturating_add(1);
            cnt = cnt.saturating_add(entries[j].count);
            rider = rider.saturating_add(entries[j].rider_sum);
            j += 1;
        }
        if cnt >= min_count {
            let mut best = entries[i].min_rep;
            for entry in &entries[i + 1..j] {
                if step.is_multiple_of(super::topk::CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(step)?;
                }
                step = step.saturating_add(1);
                if entry.min_rep != best
                    && compare_bytes(entry.min_rep, best)? == std::cmp::Ordering::Less
                {
                    best = entry.min_rep;
                }
            }
            let rendered = render_winner(best)?;
            on_winner(PartHavingWinner {
                key_image: img,
                total_count: cnt,
                total_rider: rider,
                winning_rep: best,
                rendered,
            })?;
        }
        i = j;
    }
    Ok(())
}

/// Reduces `(image, part)` partial entries under `floor` across parts, checking cancel per group.
///
/// # Errors
/// Returns [`DataFusionError::Execution`] on cancellation or callback errors.
#[cfg(test)]
pub(crate) fn reduce_parted_having<T>(
    entries: &mut [PartHavingEntry],
    floor: PartHavingFloor,
    cancel: &CancellationToken,
    compare_bytes: impl FnMut(
        CodeRepresentative,
        CodeRepresentative,
    ) -> DataFusionResult<std::cmp::Ordering>,
    render_winner: impl FnMut(CodeRepresentative) -> DataFusionResult<T>,
) -> DataFusionResult<Vec<PartHavingWinner<T>>> {
    let mut winners = Vec::new();
    let cancel_flag = super::topk::CancelFlag::new(cancel.clone());
    reduce_parted_having_into(
        entries,
        floor,
        &cancel_flag,
        compare_bytes,
        render_winner,
        |w| {
            winners.push(w);
            Ok(())
        },
    )?;
    Ok(winners)
}

#[cfg(test)]
#[path = "countwalk_tests.rs"]
mod tests;
