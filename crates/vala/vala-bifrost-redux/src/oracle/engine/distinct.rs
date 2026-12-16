//! Shared single- and multi-argument distinct pair emission and pair-to-accumulator
//! translation.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use super::key::KeyHashStream;
use super::{
    DistinctDesc, FoldDesc, KeyHash, MINCODE_NONE, RecordDesc, SlotKind, fold_slot_between,
    record_null_seen, record_valid, set_record_null_seen, set_record_valid,
};

/// One distinct-argument value passed to [`emit_distinct_pairs`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct DistinctArg<'a> {
    /// Encoded argument payload words (`<= distinct.argument_words`, zero-padded).
    pub(crate) words: &'a [u64],
    /// Whether this argument is SQL `NULL`.
    pub(crate) is_null: bool,
}

/// Borrowed ordinary-rider values for one input row passed to
/// [`emit_distinct_pairs`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct RiderInput<'a> {
    /// Contiguous rider slot words matching `record.slots[0..record.riding_slots()]`
    /// (length `record.sentinel - record.key_words`).
    pub(crate) words: &'a [u64],
    /// Optional per-rider validity bitmask words (required when
    /// `record.validity.is_some()`).
    pub(crate) valid_words: &'a [u64],
    /// Whether any rider input value for this row was SQL `NULL`.
    pub(crate) null_seen: bool,
}

impl RiderInput<'static> {
    /// Empty rider payload for distinct queries with zero ordinary riders.
    #[must_use]
    pub(crate) const fn empty() -> Self {
        Self {
            words: &[],
            valid_words: &[],
            null_seen: false,
        }
    }
}

/// Extracts `(tag, is_null_argument)` from a pair record with checked tag bounds.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if a multi-argument pair carries a
/// tag index `>= distinct.tags`.
#[inline]
pub(crate) fn extract_pair_tag_and_flag(
    pair: &[u64],
    distinct: &DistinctDesc,
) -> DataFusionResult<(usize, bool)> {
    let tag = if distinct.tags > 1 {
        let raw = pair[distinct.group_words];
        let idx = usize::try_from(raw).map_err(|_| {
            DataFusionError::Execution(format!("pair tag {raw} exceeds usize range"))
        })?;
        if idx >= distinct.tags {
            return Err(DataFusionError::Execution(format!(
                "pair tag {idx} out of bounds for {} distinct tags",
                distinct.tags
            )));
        }
        idx
    } else {
        0
    };
    let flagged = match (distinct.flags_word, distinct.null_argument_bit) {
        (Some(fw), Some(bit)) if tag == 0 => ((pair[fw] >> bit) & 1) != 0,
        _ => false,
    };
    Ok((tag, flagged))
}

/// Emits one or more deduplication pair records for a single input row under
/// `fold` into `scratch_pair`, passing each finished record slice to `emit`.
///
/// Tag `0` always emits (masking `NULL` arguments to zero with
/// `null_argument_bit` set) and carries all ordinary riders and rider validity
/// state. Additional tags `1..tags` emit only when non-null, with zero-padded
/// arguments and zeroed riders.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `fold` is non-distinct or slice lengths
/// do not match descriptor bounds, and propagates any error returned by `emit`.
pub(crate) fn emit_distinct_pairs(
    fold: &FoldDesc,
    group: &[u64],
    group_flags: u64,
    args: &[DistinctArg<'_>],
    riders: &RiderInput<'_>,
    scratch_pair: &mut [u64],
    emit: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let distinct = fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Plan("emit_distinct_pairs requires distinct".to_owned()))?;
    validate_emit_inputs(&fold.record, distinct, group, args, riders, scratch_pair)?;
    emit_distinct_pairs_inner(fold, group, group_flags, args, riders, scratch_pair, emit)
}

/// Validates tile-invariant emission buffer dimensions once per worker or tile.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if descriptor or scratch dimensions
/// disagree with `fold`.
pub(crate) fn validate_distinct_emit_layout(
    fold: &FoldDesc,
    group_len: usize,
    arg_count: usize,
    rider_words_len: usize,
    valid_words_len: usize,
    scratch_pair_len: usize,
) -> DataFusionResult<()> {
    let distinct = fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Plan("emit_distinct_pairs requires distinct".to_owned()))?;
    let pair_desc = &fold.record;
    if scratch_pair_len != pair_desc.words() {
        return Err(DataFusionError::Plan(format!(
            "pair scratch length {scratch_pair_len} does not match {}",
            pair_desc.words()
        )));
    }
    if group_len != distinct.group_words {
        return Err(DataFusionError::Plan(format!(
            "group length {group_len} does not match {}",
            distinct.group_words
        )));
    }
    if arg_count != distinct.tags {
        return Err(DataFusionError::Plan(format!(
            "distinct arg count {arg_count} does not match {}",
            distinct.tags
        )));
    }
    let expected_rider_words = pair_desc.sentinel() - pair_desc.key_words;
    if rider_words_len != expected_rider_words {
        return Err(DataFusionError::Plan(format!(
            "rider words length {rider_words_len} does not match {expected_rider_words}"
        )));
    }
    if pair_desc.validity.is_some() && valid_words_len < pair_desc.riding_slots().div_ceil(64) {
        return Err(DataFusionError::Plan(
            "rider valid_words bitmap shorter than riding slots".to_owned(),
        ));
    }
    Ok(())
}

/// Emits `(group, tag, arg_t)` pairs after [`validate_distinct_emit_layout`] has
/// already verified buffer dimensions for the current worker or tile.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `fold` is non-distinct, a null
/// argument lacks `flags_word` + `null_argument_bit`, or `emit` fails.
pub(crate) fn emit_distinct_pairs_prechecked(
    fold: &FoldDesc,
    group: &[u64],
    group_flags: u64,
    args: &[DistinctArg<'_>],
    riders: &RiderInput<'_>,
    scratch_pair: &mut [u64],
    emit: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    emit_distinct_pairs_inner(fold, group, group_flags, args, riders, scratch_pair, emit)
}

/// Shared distinct-pair emission loop avoiding redundant full-buffer zero fills.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `fold` is non-distinct, tag indexing
/// overflows, a null argument lacks `flags_word` + `null_argument_bit`, or
/// `emit` fails.
fn emit_distinct_pairs_inner(
    fold: &FoldDesc,
    group: &[u64],
    group_flags: u64,
    args: &[DistinctArg<'_>],
    riders: &RiderInput<'_>,
    scratch_pair: &mut [u64],
    mut emit: impl FnMut(&[u64]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let distinct = fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Plan("emit_distinct_pairs requires distinct".to_owned()))?;
    let pair_desc = &fold.record;
    let tag_words = usize::from(distinct.tags > 1);
    let arg_off = distinct.group_words + tag_words;
    let sentinel = pair_desc.sentinel();
    let expected_key_words =
        arg_off + distinct.argument_words + usize::from(distinct.flags_word.is_some());

    for (tag, arg) in args.iter().enumerate() {
        if tag > 0 && arg.is_null {
            continue;
        }
        if tag == 0 {
            scratch_pair[..distinct.group_words].copy_from_slice(group);
            if pair_desc.key_words > expected_key_words {
                scratch_pair[arg_off + distinct.argument_words..pair_desc.key_words].fill(0);
            }
            write_tag0_riders(pair_desc, riders, scratch_pair);
            scratch_pair[sentinel] = 1;
        } else if tag == 1 {
            scratch_pair[pair_desc.key_words..sentinel].fill(0);
            if let Some(v_off) = pair_desc.validity {
                scratch_pair[v_off..].fill(0);
            }
        }
        if distinct.tags > 1 {
            scratch_pair[distinct.group_words] = u64::try_from(tag)
                .map_err(|_| DataFusionError::Plan("distinct tag index overflow".to_owned()))?;
        }
        write_distinct_arg(distinct, arg_off, *arg, group_flags, scratch_pair)?;
        emit(scratch_pair)?;
    }
    Ok(())
}

/// Validates input buffer dimensions for [`emit_distinct_pairs`].
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if any buffer or argument count mismatches
/// `pair_desc` or `distinct`.
fn validate_emit_inputs(
    pair_desc: &RecordDesc,
    distinct: &DistinctDesc,
    group: &[u64],
    args: &[DistinctArg<'_>],
    riders: &RiderInput<'_>,
    scratch_pair: &[u64],
) -> DataFusionResult<()> {
    if scratch_pair.len() != pair_desc.words() {
        return Err(DataFusionError::Plan(format!(
            "pair scratch length {} does not match {}",
            scratch_pair.len(),
            pair_desc.words()
        )));
    }
    if group.len() != distinct.group_words {
        return Err(DataFusionError::Plan(format!(
            "group length {} does not match {}",
            group.len(),
            distinct.group_words
        )));
    }
    if args.len() != distinct.tags {
        return Err(DataFusionError::Plan(format!(
            "distinct arg count {} does not match {}",
            args.len(),
            distinct.tags
        )));
    }
    let expected_rider_words = pair_desc.sentinel() - pair_desc.key_words;
    if riders.words.len() != expected_rider_words {
        return Err(DataFusionError::Plan(format!(
            "rider words length {} does not match {expected_rider_words}",
            riders.words.len()
        )));
    }
    if pair_desc.validity.is_some()
        && riders.valid_words.len() < pair_desc.riding_slots().div_ceil(64)
    {
        return Err(DataFusionError::Plan(
            "rider valid_words bitmap shorter than riding slots".to_owned(),
        ));
    }
    Ok(())
}

/// Writes padded argument words (or zero-masked null) and `flags_word` into
/// `scratch_pair`.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if a null argument lacks `flags_word` +
/// `null_argument_bit` or if `arg.words` exceeds `distinct.argument_words`.
fn write_distinct_arg(
    distinct: &DistinctDesc,
    arg_off: usize,
    arg: DistinctArg<'_>,
    group_flags: u64,
    scratch_pair: &mut [u64],
) -> DataFusionResult<()> {
    if arg.is_null {
        if distinct.flags_word.is_none() || distinct.null_argument_bit.is_none() {
            return Err(DataFusionError::Plan(
                "cannot emit null distinct argument without flags_word and null_argument_bit"
                    .to_owned(),
            ));
        }
        scratch_pair[arg_off..arg_off + distinct.argument_words].fill(0);
    } else {
        if arg.words.len() > distinct.argument_words {
            return Err(DataFusionError::Plan(format!(
                "distinct arg word length {} exceeds {}",
                arg.words.len(),
                distinct.argument_words
            )));
        }
        scratch_pair[arg_off..arg_off + arg.words.len()].copy_from_slice(arg.words);
        if arg.words.len() < distinct.argument_words {
            scratch_pair[arg_off + arg.words.len()..arg_off + distinct.argument_words].fill(0);
        }
    }

    if let Some(fw) = distinct.flags_word {
        let mut flags = group_flags;
        if let Some(bit) = distinct.null_argument_bit {
            if arg.is_null {
                flags |= 1_u64 << bit;
            } else {
                flags &= !(1_u64 << bit);
            }
        }
        scratch_pair[fw] = flags;
    }
    Ok(())
}

/// Copies tag-0 ordinary riders and validity state into `scratch_pair`.
#[inline]
fn write_tag0_riders(pair_desc: &RecordDesc, riders: &RiderInput<'_>, scratch_pair: &mut [u64]) {
    let rw = riders.words.len();
    if rw > 0 {
        scratch_pair[pair_desc.key_words..pair_desc.key_words + rw].copy_from_slice(riders.words);
    }
    if let Some(v_off) = pair_desc.validity {
        let slots = pair_desc.riding_slots();
        let val_words = pair_desc.words() - v_off;
        let byte_idx = pair_desc.slots.len().div_ceil(8);
        if val_words == 1 && slots < 64 && byte_idx < 8 {
            let mask = if slots == 0 { 0 } else { (1_u64 << slots) - 1 };
            let null_bit = if riders.null_seen {
                1_u64 << ((byte_idx % 8) * 8)
            } else {
                0
            };
            scratch_pair[v_off] = (riders.valid_words[0] & mask) | null_bit;
            return;
        }
        let dst = &mut scratch_pair[v_off..];
        dst.fill(0);
        let full_words = slots / 64;
        let rem_bits = slots % 64;
        for (idx, word) in dst.iter_mut().enumerate().take(full_words.min(val_words)) {
            *word = riders.valid_words[idx];
        }
        if rem_bits > 0 && full_words < val_words {
            let mask = (1_u64 << rem_bits) - 1;
            dst[full_words] = riders.valid_words[full_words] & mask;
        }
        if riders.null_seen {
            set_record_null_seen(pair_desc, scratch_pair);
        }
    }
}

/// Returns word `idx` (`0..acc_desc.key_words`) of the projected Round-2
/// accumulator key for `pair`, clearing `null_argument_bit` on carried flags.
#[inline]
#[must_use]
fn acc_key_word_at(pair: &[u64], distinct: &DistinctDesc, idx: usize) -> u64 {
    if idx < distinct.group_words {
        return pair[idx];
    }
    if let Some(fw) = distinct.flags_word {
        let rel = idx - distinct.group_words;
        let w = pair[fw + rel];
        if rel == 0
            && let Some(bit) = distinct.null_argument_bit
        {
            return w & !(1_u64 << bit);
        }
        return w;
    }
    0
}

/// Computes `(route_hash, full_hash)` of `pair`'s projected Round-2
/// accumulator key without copying or allocating an intermediate key buffer.
#[inline]
#[must_use]
pub(crate) fn acc_key_hashes(
    pair: &[u64],
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
) -> (KeyHash, KeyHash) {
    let kw = acc_desc.key_words;
    let rw = acc_desc.route_words.min(kw);
    let mut full = KeyHashStream::new(kw);
    let mut route = KeyHashStream::new(rw);
    for i in 0..kw {
        let w = acc_key_word_at(pair, distinct, i);
        full.push(w);
        if i < rw {
            route.push(w);
        }
    }
    let full_h = full.finish();
    let route_h = if rw >= kw { full_h } else { route.finish() };
    (route_h, full_h)
}

/// Returns `true` when `acc_key[..acc_desc.key_words]` equals the projected
/// accumulator key of `pair`.
#[inline]
#[must_use]
pub(crate) fn acc_key_eq(
    acc_key: &[u64],
    pair: &[u64],
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
) -> bool {
    let kw = acc_desc.key_words;
    if acc_key[..distinct.group_words] != pair[..distinct.group_words] {
        return false;
    }
    for (i, &w) in acc_key
        .iter()
        .enumerate()
        .take(kw)
        .skip(distinct.group_words)
    {
        if w != acc_key_word_at(pair, distinct, i) {
            return false;
        }
    }
    true
}

/// Copies group key words and carried flags (with `null_argument_bit` cleared)
/// from `pair` into `key_buf`.
#[inline]
pub(crate) fn copy_accumulator_key_words(
    pair: &[u64],
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    key_buf: &mut [u64],
) {
    key_buf[..distinct.group_words].copy_from_slice(&pair[..distinct.group_words]);
    if let Some(fw) = distinct.flags_word {
        let carried_words = acc_desc.key_words - distinct.group_words;
        if carried_words > 0 {
            key_buf[distinct.group_words..acc_desc.key_words]
                .copy_from_slice(&pair[fw..fw + carried_words]);
            if let Some(bit) = distinct.null_argument_bit {
                key_buf[distinct.group_words] &= !(1_u64 << bit);
            }
        }
    }
}

/// Initializes a new Round-2 accumulator slot `acc_dst` directly in place from
/// one deduplicated Round-1 `pair`, setting the group sentinel to `1` once.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `pair` carries an out-of-bounds
/// tag or if folding a floating-point rider overflows.
pub(crate) fn init_distinct_accumulator_in_place(
    pair: &[u64],
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    acc_dst: &mut [u64],
) -> DataFusionResult<()> {
    acc_dst.fill(0);
    copy_accumulator_key_words(pair, acc_desc, distinct, &mut acc_dst[..acc_desc.key_words]);
    if acc_desc.validity.is_none() {
        for slot in &*acc_desc.slots {
            if slot.kind == SlotKind::MinCode {
                acc_dst[slot.offset] = MINCODE_NONE;
            }
        }
    }
    acc_dst[acc_desc.sentinel()] = 1;
    set_record_valid(acc_desc, acc_dst, 0);
    fold_pair_into_distinct_accumulator(pair, pair_desc, acc_desc, distinct, acc_dst)
}

/// Folds one deduplicated Round-1 `pair` directly into an existing Round-2
/// accumulator slot `acc_dst` without modifying the per-group sentinel.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `pair` carries an out-of-bounds
/// tag or if folding a floating-point rider overflows.
pub(crate) fn fold_pair_into_distinct_accumulator(
    pair: &[u64],
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    acc_dst: &mut [u64],
) -> DataFusionResult<()> {
    let (tag, flagged) = extract_pair_tag_and_flag(pair, distinct)?;
    if !flagged {
        let count_slot = distinct.count_slots[tag];
        let c_off = acc_desc.slots[count_slot].offset;
        acc_dst[c_off] = acc_dst[c_off].wrapping_add(1);
        set_record_valid(acc_desc, acc_dst, count_slot);
    }
    if tag == 0 {
        if record_null_seen(pair_desc, pair) {
            set_record_null_seen(acc_desc, acc_dst);
        }
        let has_validity = pair_desc.validity.is_some();
        for j in 0..pair_desc.riding_slots() {
            if has_validity && !record_valid(pair_desc, pair, j) {
                continue;
            }
            fold_slot_between(acc_desc, acc_dst, 2 + j, pair_desc, pair, j)?;
        }
    }
    Ok(())
}
