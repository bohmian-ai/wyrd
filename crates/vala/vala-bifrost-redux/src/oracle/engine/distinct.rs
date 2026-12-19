//! Shared single- and multi-argument distinct pair emission and pair-to-accumulator
//! translation.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use super::{
    DistinctDesc, FoldDesc, MINCODE_NONE, RecordDesc, SlotKind, fold_slot_between,
    record_null_seen, record_valid, set_record_null_seen, set_record_valid,
};
use crate::storage::dictionary::key::KeyHash;
use crate::storage::dictionary::key::KeyHashStream;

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
/// Emits one pair per argument tag: tag zero always (NULL arguments are
/// flagged), later tags only when non-NULL. Only tag zero carries rider
/// payload and validity; both are cleared immediately after tag zero is
/// emitted so no later tag inherits them.
///
/// Preconditions, verified by [`validate_emit_inputs`] or
/// [`validate_distinct_emit_layout`]: `group.len() == group_words`,
/// `args.len() == tags`, every argument holds `argument_words` words,
/// `scratch_pair.len() == fold.record.words()`, and `riders` match the
/// record's rider and validity widths.
///
/// # Panics
///
/// Panics on slice indexing if a precondition above does not hold.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] (via [`non_null_layout_violation`])
/// before any pair is emitted if any argument, at any tag, is SQL `NULL` on a
/// proven non-null identity layout (no `flags_word`), and
/// [`DataFusionError::Plan`] if `fold` is non-distinct, tag indexing
/// overflows, a null argument lacks `null_argument_bit`, or `emit` fails.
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
    if distinct.flags_word.is_none() && args.iter().any(|arg| arg.is_null) {
        return Err(non_null_layout_violation());
    }
    let pair_desc = &fold.record;
    if args.len() == 1 && distinct.tags == 1 {
        let arg = args[0];
        let gw = distinct.group_words;
        if gw == 1 {
            scratch_pair[0] = group[0];
        } else if gw == 2 {
            scratch_pair[0] = group[0];
            scratch_pair[1] = group[1];
        } else if gw > 0 {
            scratch_pair[..gw].copy_from_slice(group);
        }
        let expected_kw = gw + distinct.argument_words + usize::from(distinct.flags_word.is_some());
        if pair_desc.key_words > expected_kw {
            scratch_pair[gw + distinct.argument_words..pair_desc.key_words].fill(0);
        }
        write_tag0_riders(pair_desc, riders, scratch_pair);
        scratch_pair[pair_desc.sentinel()] = 1;
        write_distinct_arg(distinct, gw, arg, group_flags, scratch_pair)?;
        return emit(scratch_pair);
    }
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
        }
        if distinct.tags > 1 {
            scratch_pair[distinct.group_words] = u64::try_from(tag)
                .map_err(|_| DataFusionError::Plan("distinct tag index overflow".to_owned()))?;
        }
        write_distinct_arg(distinct, arg_off, *arg, group_flags, scratch_pair)?;
        emit(scratch_pair)?;
        if tag == 0 && args.len() > 1 {
            // Riders belong to tag zero only; clear them before any later tag
            // is emitted, even when the next tag positions are skipped NULLs.
            scratch_pair[pair_desc.key_words..sentinel].fill(0);
            if let Some(v_off) = pair_desc.validity {
                scratch_pair[v_off..].fill(0);
            }
        }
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
/// A layout without `flags_word` is a proven non-null identity layout: it has
/// no word to record a SQL `NULL` group key or argument, so either is refused
/// rather than silently folded into the non-null image.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if a null argument lacks `flags_word` +
/// `null_argument_bit` or if `arg.words` exceeds `distinct.argument_words`,
/// and [`DataFusionError::Execution`] if a `NULL` group key reaches a layout
/// without `flags_word`.
fn write_distinct_arg(
    distinct: &DistinctDesc,
    arg_off: usize,
    arg: DistinctArg<'_>,
    group_flags: u64,
    scratch_pair: &mut [u64],
) -> DataFusionResult<()> {
    if group_flags != 0 && distinct.flags_word.is_none() {
        return Err(non_null_layout_violation());
    }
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

/// Returns the error raised when a SQL `NULL` group key or argument reaches a
/// proven non-null identity layout (one without `flags_word`).
#[cold]
#[must_use]
pub(crate) fn non_null_layout_violation() -> DataFusionError {
    DataFusionError::Execution(
        "SQL NULL reached a distinct layout proven non-null by scan statistics".to_owned(),
    )
}

/// Maximum pair stride (in `u64` words) a [`SingleArgPairLayout`] binds.
pub(crate) const SINGLE_ARG_PAIR_MAX_WORDS: usize = 16;

/// Single-argument (`tags == 1`) distinct pair geometry resolved once from a
/// [`FoldDesc`] so tile loops write only the per-row words of each pair.
///
/// Binds nullable records (a `flags_word`) and proven non-null identity
/// records (none), each either with a trailing validity word whose bitmap and
/// `null_seen` byte share one word (so fewer than 56 slots), the shape
/// [`write_tag0_riders`] writes on its single-word path, or without validity
/// when every rider is self-describing (`MinCode`). The record [`Self::write`]
/// produces equals what [`emit_distinct_pairs`] emits for the same row when
/// no ordinary rider was SQL `NULL`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SingleArgPairLayout {
    /// Pair stride in `u64` words.
    words: usize,
    /// Leading group-key words.
    group_words: usize,
    /// Argument words after the group key.
    argument_words: usize,
    /// Null-flags word, absent on proven non-null identity layouts.
    flags_word: Option<usize>,
    /// Bit marking a SQL `NULL` argument inside `flags_word`.
    null_argument_mask: u64,
    /// First rider word (the pair's key width).
    rider_off: usize,
    /// Implicit occupancy sentinel word.
    sentinel: usize,
    /// Trailing validity word, absent when riders carry no validity.
    validity_word: Option<usize>,
    /// Mask of the riding-slot validity bits.
    validity_mask: u64,
}

impl SingleArgPairLayout {
    /// Binds `fold`'s pair geometry, or returns `None` when the pair is not a
    /// single-argument distinct record with at most one trailing validity word
    /// and at most [`SINGLE_ARG_PAIR_MAX_WORDS`] words.
    #[must_use]
    pub(crate) fn bind(fold: &FoldDesc) -> Option<Self> {
        let distinct = fold.distinct.as_ref()?;
        let pair = &fold.record;
        let slots = pair.riding_slots();
        let trailing = pair.validity.unwrap_or(pair.sentinel() + 1);
        if distinct.tags != 1
            || pair.words() != trailing + usize::from(pair.validity.is_some())
            || pair.words() > SINGLE_ARG_PAIR_MAX_WORDS
        {
            return None;
        }
        let null_argument_mask = match (distinct.flags_word, distinct.null_argument_bit) {
            (Some(_), Some(bit)) => 1_u64 << bit,
            (None, None) => 0,
            _ => return None,
        };
        Some(Self {
            words: pair.words(),
            group_words: distinct.group_words,
            argument_words: distinct.argument_words,
            flags_word: distinct.flags_word,
            null_argument_mask,
            rider_off: pair.key_words,
            sentinel: pair.sentinel(),
            validity_word: pair.validity,
            validity_mask: (1_u64 << slots) - 1,
        })
    }

    /// Returns the pair stride in `u64` words.
    #[must_use]
    pub(crate) const fn words(&self) -> usize {
        self.words
    }

    /// Returns a zeroed pair buffer with the occupancy sentinel set, the
    /// starting record every [`Self::write`] call overwrites in place.
    #[must_use]
    pub(crate) fn template(&self) -> [u64; SINGLE_ARG_PAIR_MAX_WORDS] {
        let mut pair = [0_u64; SINGLE_ARG_PAIR_MAX_WORDS];
        pair[self.sentinel] = 1;
        pair
    }

    /// Writes one row's group words, argument (`None` for SQL `NULL`, zeroed
    /// and flagged), group null `group_flags`, complete rider word region, and
    /// rider validity bits into `pair`, a buffer obtained from
    /// [`Self::template`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when a SQL `NULL` group key or
    /// argument reaches a proven non-null identity layout.
    ///
    /// # Panics
    ///
    /// Panics if `group`, `arg`, or `riders` exceed the bound group, argument,
    /// or rider word widths.
    #[inline]
    pub(crate) fn write(
        &self,
        pair: &mut [u64; SINGLE_ARG_PAIR_MAX_WORDS],
        group: &[u64],
        group_flags: u64,
        arg: Option<&[u64]>,
        riders: &[u64],
        valid_bits: u64,
    ) -> DataFusionResult<()> {
        let gw = self.group_words;
        pair[..gw].copy_from_slice(group);
        let arg_words = &mut pair[gw..gw + self.argument_words];
        let flags = if let Some(words) = arg {
            arg_words[..words.len()].copy_from_slice(words);
            arg_words[words.len()..].fill(0);
            group_flags & !self.null_argument_mask
        } else {
            arg_words.fill(0);
            group_flags | self.null_argument_mask
        };
        match self.flags_word {
            Some(fw) => pair[fw] = flags,
            None if flags != 0 || arg.is_none() => return Err(non_null_layout_violation()),
            None => {}
        }
        pair[self.rider_off..self.rider_off + riders.len()].copy_from_slice(riders);
        if let Some(v) = self.validity_word {
            pair[v] = valid_bits & self.validity_mask;
        }
        Ok(())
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

/// Returns `(flags_word_value_with_null_arg_cleared)` for `pair`.
#[inline]
#[must_use]
fn carried_flags_word(pair: &[u64], distinct: &DistinctDesc, fw: usize) -> u64 {
    match distinct.null_argument_bit {
        Some(bit) => pair[fw] & !(1_u64 << bit),
        None => pair[fw],
    }
}

/// Returns `true` when `pair` carries a flagged (`NULL`) single-tag distinct argument.
#[inline]
#[must_use]
fn pair_null_arg_flagged(pair: &[u64], distinct: &DistinctDesc) -> bool {
    match (distinct.flags_word, distinct.null_argument_bit) {
        (Some(fw), Some(bit)) => ((pair[fw] >> bit) & 1) != 0,
        _ => false,
    }
}

/// Returns `true` when `pair_desc` and `acc_desc` match the single-tag
/// `MinCode`-representative-only layout (`1..=4` `MinCode` slots): either
/// both records carry a single validity word, or neither does (the identity
/// layout, whose absent representatives are `MINCODE_NONE`).
#[inline]
#[must_use]
fn is_mincode_only_distinct(
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
) -> bool {
    let riders = pair_desc.riding_slots();
    distinct.tags == 1
        && riders > 0
        && riders <= 4
        && pair_desc.implicit_count
        && pair_desc.validity.is_some() == acc_desc.validity.is_some()
        && pair_desc.slots.len() == riders + 1
        && acc_desc.slots.len() == 2 + riders
        && pair_desc.slots[..riders]
            .iter()
            .all(|s| s.kind == SlotKind::MinCode)
}

/// Returns how many leading accumulator-hash bits direct Round-1 reduction
/// skips when homing `pair_desc` pairs of a leaf whose route hash already
/// consumed `used_bits` bits (`pbits + 3 * depth`).
///
/// An accumulator key of only group words (no carried flags word, whatever
/// flags the pair holds) that is exactly the pair route prefix hashes to the
/// routing [`KeyHash`] itself, so every key in the leaf shares those
/// `used_bits` leading bits and homing on them would pile the leaf into a few
/// clustered slots. Any other accumulator key hashes an independent image
/// whose leading bits stay uniform, so it skips nothing.
#[inline]
#[must_use]
pub(crate) fn acc_home_used_bits(
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    used_bits: u32,
) -> u32 {
    let kw = acc_desc.key_words;
    let routed_hash =
        kw <= distinct.group_words && kw == pair_desc.route_words.min(pair_desc.key_words);
    if routed_hash { used_bits } else { 0 }
}

/// Computes `(route_hash, full_hash)` of `pair`'s projected Round-2
/// accumulator key without copying or allocating an intermediate key buffer.
///
/// # Panics
///
/// Panics if `pair` is shorter than the words the projection reads: its
/// leading `distinct.group_words` group words (`acc_desc.key_words` when
/// fewer) and, with a flags word `fw`, `fw + acc_desc.key_words -
/// distinct.group_words` words. A `pair_desc.words()`-long Round-1 pair of
/// the layout `distinct` and `acc_desc` were compiled from always fits.
#[inline]
#[must_use]
pub(crate) fn acc_key_hashes(
    pair: &[u64],
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
) -> (KeyHash, KeyHash) {
    let kw = acc_desc.key_words;
    let rw = acc_desc.route_words.min(kw);
    if distinct.flags_word.is_none() && kw <= distinct.group_words {
        // Identity accumulators key on the pair's leading group words as-is.
        let full = KeyHash::of(&pair[..kw]);
        let route = if rw >= kw {
            full
        } else {
            KeyHash::of(&pair[..rw])
        };
        return (route, full);
    }
    if rw >= kw {
        if kw == 0 {
            let h = KeyHashStream::new(0).finish();
            return (h, h);
        }
        if let Some(fw) = distinct.flags_word {
            if distinct.group_words == 1 && kw == 2 {
                let mut s = KeyHashStream::new(2);
                s.push(pair[0]);
                s.push(carried_flags_word(pair, distinct, fw));
                let h = s.finish();
                return (h, h);
            }
            if distinct.group_words == 2 && kw == 3 {
                let mut s = KeyHashStream::new(3);
                s.push(pair[0]);
                s.push(pair[1]);
                s.push(carried_flags_word(pair, distinct, fw));
                let h = s.finish();
                return (h, h);
            }
        }
        let mut full = KeyHashStream::new(kw);
        for i in 0..kw {
            full.push(acc_key_word_at(pair, distinct, i));
        }
        let h = full.finish();
        return (h, h);
    }
    let mut full = KeyHashStream::new(kw);
    let mut route = KeyHashStream::new(rw);
    for i in 0..kw {
        let w = acc_key_word_at(pair, distinct, i);
        full.push(w);
        if i < rw {
            route.push(w);
        }
    }
    (route.finish(), full.finish())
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
    if let Some(fw) = distinct.flags_word {
        if distinct.group_words == 1 && kw == 2 {
            return acc_key[0] == pair[0] && acc_key[1] == carried_flags_word(pair, distinct, fw);
        }
        if distinct.group_words == 2 && kw == 3 {
            return acc_key[0] == pair[0]
                && acc_key[1] == pair[1]
                && acc_key[2] == carried_flags_word(pair, distinct, fw);
        }
    }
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
    if let Some(fw) = distinct.flags_word {
        if distinct.group_words == 1 && acc_desc.key_words == 2 {
            key_buf[0] = pair[0];
            key_buf[1] = carried_flags_word(pair, distinct, fw);
            return;
        }
        if distinct.group_words == 2 && acc_desc.key_words == 3 {
            key_buf[0] = pair[0];
            key_buf[1] = pair[1];
            key_buf[2] = carried_flags_word(pair, distinct, fw);
            return;
        }
    }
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
///
/// # Panics
///
/// Panics if `pair` is shorter than `pair_desc.words()`, `acc_dst` is
/// shorter than `acc_desc.words()`, or the descriptors were not compiled
/// together with `distinct` (a count slot, representative slot, flags word,
/// or validity word outside its record). The pair, accumulator, and distinct
/// descriptors of one compiled distinct engine layout always fit.
pub(crate) fn init_distinct_accumulator_in_place(
    pair: &[u64],
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    acc_dst: &mut [u64],
) -> DataFusionResult<()> {
    if distinct.tags == 1 && pair_desc.riding_slots() == 0 {
        let flagged = pair_null_arg_flagged(pair, distinct);
        let acc_kw = acc_desc.key_words;
        copy_accumulator_key_words(pair, acc_desc, distinct, &mut acc_dst[..acc_kw]);
        acc_dst[acc_kw] = 1;
        acc_dst[acc_kw + 1] = u64::from(!flagged);
        if let Some(v_off) = acc_desc.validity {
            acc_dst[acc_kw + 2..].fill(0);
            acc_dst[v_off] = 1 | (u64::from(!flagged) << 1);
        }
        return Ok(());
    }
    if is_mincode_only_distinct(pair_desc, acc_desc, distinct) {
        let flagged = pair_null_arg_flagged(pair, distinct);
        let acc_kw = acc_desc.key_words;
        copy_accumulator_key_words(pair, acc_desc, distinct, &mut acc_dst[..acc_kw]);
        acc_dst[acc_kw] = 1;
        acc_dst[acc_kw + 1] = u64::from(!flagged);
        let (Some(pv_off), Some(av_off)) = (pair_desc.validity, acc_desc.validity) else {
            for j in 0..pair_desc.riding_slots() {
                acc_dst[acc_desc.slots[2 + j].offset] = pair[pair_desc.slots[j].offset];
            }
            return Ok(());
        };
        let pv = pair[pv_off];
        let mut av =
            1_u64 | (u64::from(!flagged) << 1) | if (pv & 0xff00) != 0 { 0x0100 } else { 0 };
        for j in 0..pair_desc.riding_slots() {
            let d_off = acc_desc.slots[2 + j].offset;
            if (pv & (1_u64 << j)) != 0 {
                acc_dst[d_off] = pair[pair_desc.slots[j].offset];
                av |= 1_u64 << (2 + j);
            } else {
                acc_dst[d_off] = 0;
            }
        }
        acc_dst[av_off] = av;
        return Ok(());
    }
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
///
/// # Panics
///
/// Panics if `pair` is shorter than `pair_desc.words()`, `acc_dst` is
/// shorter than `acc_desc.words()`, or the descriptors were not compiled
/// together with `distinct` (a count slot, representative slot, flags word,
/// or validity word outside its record). The pair, accumulator, and distinct
/// descriptors of one compiled distinct engine layout always fit.
pub(crate) fn fold_pair_into_distinct_accumulator(
    pair: &[u64],
    pair_desc: &RecordDesc,
    acc_desc: &RecordDesc,
    distinct: &DistinctDesc,
    acc_dst: &mut [u64],
) -> DataFusionResult<()> {
    if distinct.tags == 1 && pair_desc.riding_slots() == 0 {
        if !pair_null_arg_flagged(pair, distinct) {
            let c_off = acc_desc.slots[1].offset;
            acc_dst[c_off] = acc_dst[c_off].wrapping_add(1);
            if acc_desc.validity.is_some() {
                set_record_valid(acc_desc, acc_dst, 1);
            }
        }
        return Ok(());
    }
    if is_mincode_only_distinct(pair_desc, acc_desc, distinct) {
        let (Some(pv_off), Some(av_off)) = (pair_desc.validity, acc_desc.validity) else {
            if !pair_null_arg_flagged(pair, distinct) {
                let c_off = acc_desc.slots[1].offset;
                acc_dst[c_off] = acc_dst[c_off].wrapping_add(1);
            }
            for j in 0..pair_desc.riding_slots() {
                let d_off = acc_desc.slots[2 + j].offset;
                acc_dst[d_off] = acc_dst[d_off].min(pair[pair_desc.slots[j].offset]);
            }
            return Ok(());
        };
        let pv = pair[pv_off];
        let mut av = acc_dst[av_off];
        if !pair_null_arg_flagged(pair, distinct) {
            let c_off = acc_desc.slots[1].offset;
            acc_dst[c_off] = acc_dst[c_off].wrapping_add(1);
            av |= 2;
        }
        for j in 0..pair_desc.riding_slots() {
            if (pv & (1_u64 << j)) != 0 {
                let p_rep = pair[pair_desc.slots[j].offset];
                let d_off = acc_desc.slots[2 + j].offset;
                let bit = 1_u64 << (2 + j);
                if (av & bit) == 0 || p_rep < acc_dst[d_off] {
                    acc_dst[d_off] = p_rep;
                    av |= bit;
                }
            }
        }
        if (pv & 0xff00) != 0 {
            av |= 0x0100;
        }
        acc_dst[av_off] = av;
        return Ok(());
    }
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

/// Returns `true` when `plan` is eligible for joint Round-1 pair + direct
/// accumulator budgeting inside `slices.table`.
#[inline]
#[must_use]
pub(crate) fn is_joint_direct_eligible(plan: &super::region::OwnerPlan) -> bool {
    plan.is_two_round()
        && plan.dense.is_none()
        && plan
            .fold
            .distinct
            .as_ref()
            .is_some_and(|d| d.group_words > 0 && plan.fold.record.route_words <= d.group_words)
}

/// Computes target accumulator slot capacity for `pair_cap` from prior
/// `(obs_groups, obs_pairs)` observations (equal to `pair_cap` initially).
#[inline]
#[must_use]
pub(crate) fn direct_desired_acc_cap(
    pair_cap: usize,
    obs_groups: usize,
    obs_pairs: usize,
) -> usize {
    let min_cap = pair_cap.max(2);
    if obs_pairs == 0 {
        return min_cap;
    }
    let scaled = pair_cap
        .saturating_mul(obs_groups)
        .saturating_mul(2)
        .div_ceil(obs_pairs)
        .max(2);
    scaled
        .checked_next_power_of_two()
        .unwrap_or(min_cap)
        .clamp(2, min_cap)
}

/// Computes the largest power-of-two Round-1 pair table capacity that fits
/// alongside its desired direct accumulator table inside `table_words`.
#[inline]
#[must_use]
pub(crate) fn joint_direct_pair_fit(
    table_words: usize,
    pair_rw: usize,
    acc_rw: usize,
    obs_groups: usize,
    obs_pairs: usize,
) -> Option<usize> {
    let max_slots = table_words / pair_rw.max(1);
    if max_slots < 2 {
        return None;
    }
    let mut cap = 1_usize << (usize::BITS - 1 - max_slots.leading_zeros());
    while cap >= 2 {
        let acc_cap = direct_desired_acc_cap(cap, obs_groups, obs_pairs);
        let need = cap
            .saturating_mul(pair_rw)
            .saturating_add(acc_cap.saturating_mul(acc_rw));
        if need <= table_words {
            return Some(cap);
        }
        cap /= 2;
    }
    None
}

/// Selects direct accumulator slot capacity (`>= 2`, power of two) from
/// observed `(obs_groups, obs_pairs)` with 2x headroom, or equal to `pair_cap`
/// before the first observation, bounded by `slack_acc_cap`.
#[inline]
#[must_use]
pub(crate) fn select_direct_acc_cap(
    pair_cap: usize,
    occupied_pairs: usize,
    slack_acc_cap: usize,
    obs_groups: usize,
    obs_pairs: usize,
) -> usize {
    if slack_acc_cap < 2 {
        return 0;
    }
    let max_cap = pair_cap.min(slack_acc_cap).max(2);
    if obs_pairs == 0 {
        return max_cap;
    }
    let base = occupied_pairs.max(1);
    let scaled = base
        .saturating_mul(obs_groups)
        .saturating_mul(2)
        .div_ceil(obs_pairs)
        .max(2);
    scaled
        .checked_next_power_of_two()
        .unwrap_or(max_cap)
        .clamp(2, max_cap)
}

/// Computes a two-round region byte budget covering both the Round-1 pair table
/// and an equal-capacity accumulator table when `max_part_records` warrants it.
///
/// # Errors
///
/// Returns [`DataFusionError`] if validating `plan` fails.
pub(crate) fn joint_direct_region_bytes(
    plan: &super::region::OwnerPlan,
    max_part_records: usize,
    base_target_bytes: usize,
) -> DataFusionResult<usize> {
    if !is_joint_direct_eligible(plan) || max_part_records == 0 {
        return Ok(base_target_bytes);
    }
    let pair_bytes = plan.fold.record.bytes().max(1);
    let acc_bytes = plan.fold.accumulator.bytes().max(1);
    let cap_limit = plan.table_cap_override.unwrap_or(16 << 20);
    let target_slots = max_part_records
        .saturating_mul(2)
        .max(64)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX);
    let joint_table_need = super::region::TABLE_HDR_BYTES
        .saturating_add(target_slots.saturating_mul(pair_bytes.saturating_add(acc_bytes)))
        .min(cap_limit);
    let base_layout = super::region::RegionLayout::try_new(base_target_bytes, plan)?;
    if base_layout.table_bytes() >= joint_table_need {
        return Ok(base_target_bytes);
    }
    let mut candidate = base_target_bytes.saturating_add(joint_table_need.saturating_mul(2));
    for _ in 0..16 {
        if let Ok(layout) = super::region::RegionLayout::try_new(candidate, plan)
            && layout.table_bytes() >= joint_table_need
        {
            return Ok(candidate);
        }
        let next = candidate.saturating_mul(2);
        if next == candidate {
            break;
        }
        candidate = next;
    }
    Ok(base_target_bytes)
}

/// Computes the Round-1 pair table capacity fit inside `table_bytes`, sizing
/// jointly with the direct accumulator table when `direct_joint` is active.
#[inline]
#[must_use]
pub(crate) fn round1_table_fit(
    direct_joint: bool,
    table_bytes: usize,
    pair_rw: usize,
    acc_rw: usize,
    obs_groups: usize,
    obs_pairs: usize,
) -> usize {
    let rec_bytes = pair_rw.saturating_mul(8).max(1);
    let max_slots = table_bytes.saturating_sub(super::region::TABLE_HDR_BYTES) / rec_bytes;
    let ord_fit = if max_slots <= 1 {
        1
    } else {
        1_usize << (usize::BITS - 1 - max_slots.leading_zeros())
    };
    if direct_joint {
        joint_direct_pair_fit(table_bytes / 8, pair_rw, acc_rw, obs_groups, obs_pairs)
            .unwrap_or(ord_fit)
    } else {
        ord_fit
    }
}

/// Accumulates observed `(groups, pairs)` counts with overflow-safe halving.
#[inline]
pub(crate) fn accumulate_direct_obs(
    obs_groups: &mut usize,
    obs_pairs: &mut usize,
    groups: usize,
    pairs: usize,
) {
    if pairs == 0 {
        return;
    }
    if *obs_pairs > (usize::MAX / 4) {
        *obs_pairs /= 2;
        *obs_groups /= 2;
    }
    *obs_pairs += pairs;
    *obs_groups += groups;
}

/// Simple deterministic [`super::owner::PartitionInput`] backed by contiguous `u64` blocks.
#[cfg(test)]
pub(crate) struct InMemoryPartitionInput {
    parts: std::collections::BTreeMap<u32, Vec<Vec<u64>>>,
    rec_words: usize,
}

#[cfg(test)]
impl InMemoryPartitionInput {
    /// Creates an empty [`InMemoryPartitionInput`] for records of `rec_words` words.
    pub(crate) fn new(rec_words: usize) -> Self {
        Self {
            parts: std::collections::BTreeMap::new(),
            rec_words,
        }
    }

    /// Appends one block of records to `partition`.
    pub(crate) fn push_block(&mut self, partition: u32, block: Vec<u64>) {
        self.parts.entry(partition).or_default().push(block);
    }
}

#[cfg(test)]
impl super::owner::PartitionInput for InMemoryPartitionInput {
    fn estimated_records(&self, partition: u32) -> usize {
        self.parts.get(&partition).map_or(0, |blocks| {
            blocks.iter().map(|b| b.len() / self.rec_words).sum()
        })
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<std::ops::ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        if let Some(blocks) = self.parts.get(&partition) {
            for block in blocks {
                if matches!(visitor(block)?, std::ops::ControlFlow::Break(())) {
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::oracle::engine::SlotKind;

    #[test]
    fn distinct_fast_paths_match_generic_rider_free_and_mincode() {
        let rf_pair = RecordDesc::try_new(3, 3, &[], None, false).expect("rf pair");
        let rf_acc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::Count], Some(0), false)
            .expect("rf acc");
        let rf_dist = DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: Some(2),
            null_argument_bit: Some(1),
            count_slots: Arc::from([1]),
        };
        let mut dst = vec![0_u64; rf_acc.words()];
        init_distinct_accumulator_in_place(
            &[7, 10, 0b10, 1],
            &rf_pair,
            &rf_acc,
            &rf_dist,
            &mut dst,
        )
        .expect("init null arg");
        assert_eq!(dst, vec![7, 0, 1, 0]);
        fold_pair_into_distinct_accumulator(&[7, 42, 0, 1], &rf_pair, &rf_acc, &rf_dist, &mut dst)
            .expect("fold valid");
        assert_eq!(dst, vec![7, 0, 1, 1]);
        assert!(acc_key_eq(&dst[..2], &[7, 99, 0b10, 1], &rf_acc, &rf_dist));
        assert_eq!(
            acc_key_hashes(&[7, 42, 0, 1], &rf_acc, &rf_dist),
            acc_key_hashes(&[7, 99, 0b10, 1], &rf_acc, &rf_dist)
        );

        let mc_pair = RecordDesc::try_new(4, 2, &[SlotKind::MinCode], None, true).expect("mc pair");
        let mc_acc = RecordDesc::try_new(
            3,
            3,
            &[SlotKind::Count, SlotKind::Count, SlotKind::MinCode],
            Some(0),
            true,
        )
        .expect("mc acc");
        let mc_dist = DistinctDesc {
            group_words: 2,
            argument_words: 1,
            tags: 1,
            flags_word: Some(3),
            null_argument_bit: Some(1),
            count_slots: Arc::from([1]),
        };
        let mut mc_dst = vec![0_u64; mc_acc.words()];
        assert!(is_mincode_only_distinct(&mc_pair, &mc_acc, &mc_dist));
        assert!(!is_mincode_only_distinct(&rf_pair, &rf_acc, &rf_dist));
        init_distinct_accumulator_in_place(
            &[11, 22, 0, 0b10, 0, 1, 0x0100],
            &mc_pair,
            &mc_acc,
            &mc_dist,
            &mut mc_dst,
        )
        .expect("init mincode null");
        assert_eq!(mc_dst, vec![11, 22, 0, 1, 0, 0, 0x0101]);
        for pair in [&[11, 22, 99, 0, 50, 1, 1], &[11, 22, 100, 0, 12, 1, 1]] {
            fold_pair_into_distinct_accumulator(pair, &mc_pair, &mc_acc, &mc_dist, &mut mc_dst)
                .expect("fold mincode");
        }
        assert_eq!(mc_dst, vec![11, 22, 0, 1, 2, 12, 0x0107]);
    }

    /// The Q11 identity layout (`[g, fp lo, fp hi, arg][MinCode][implicit
    /// Count]` pairs, no flags or validity) takes the `MinCode`-only Round-2
    /// path: accumulator hashes equal the word-by-word stream over the
    /// projected key at full and narrower routing, pairs differing only in
    /// the argument share an accumulator, the count adds one per distinct
    /// pair, and the representative keeps the lowest code, ignoring absent
    /// (`MINCODE_NONE`) ones.
    ///
    /// # Errors
    ///
    /// Returns a descriptor validation or fold error.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn identity_mincode_pairs_take_fast_round_two_path() -> DataFusionResult<()> {
        let pair = RecordDesc::try_new(4, 3, &[SlotKind::MinCode], None, false)?;
        let slots = [SlotKind::Count, SlotKind::Count, SlotKind::MinCode];
        let dist = DistinctDesc {
            group_words: 3,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        };
        let p = |arg: u64, rep: u64| [7, 0xA, u64::MAX, arg, rep, 1];
        for route in [3, 1] {
            let acc = RecordDesc::try_new(3, route, &slots, Some(0), false)?;
            assert!(is_mincode_only_distinct(&pair, &acc, &dist));
            let stream = |n: usize| {
                let mut s = KeyHashStream::new(n);
                (0..n).for_each(|i| s.push(acc_key_word_at(&p(1, 0), &dist, i)));
                s.finish()
            };
            let hashes = acc_key_hashes(&p(1, 0), &acc, &dist);
            assert_eq!(hashes, (stream(route), stream(3)), "route={route}");
            assert_eq!(hashes, acc_key_hashes(&p(99, 5), &acc, &dist));

            let mut dst = vec![u64::MAX; acc.words()];
            let opening = p(100, MINCODE_NONE);
            init_distinct_accumulator_in_place(&opening, &pair, &acc, &dist, &mut dst)?;
            assert_eq!(dst, [7, 0xA, u64::MAX, 1, 1, MINCODE_NONE]);
            for (arg, rep) in [
                (200, (1 << 32) | 5),
                (300, 3),
                (400, 9),
                (500, MINCODE_NONE),
            ] {
                assert!(acc_key_eq(&dst[..3], &p(arg, rep), &acc, &dist));
                fold_pair_into_distinct_accumulator(&p(arg, rep), &pair, &acc, &dist, &mut dst)?;
            }
            assert_eq!(dst, [7, 0xA, u64::MAX, 1, 5, 3]);
            assert!(!acc_key_eq(
                &dst[..3],
                &[8, 0xA, u64::MAX, 1, 3, 1],
                &acc,
                &dist
            ));
        }
        Ok(())
    }

    /// A nullable single-argument layout's precomputed fast writer produces
    /// the same pair record as generic emission.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn single_arg_pair_layout_matches_generic_emit() {
        let pair = RecordDesc::try_new(4, 2, &[SlotKind::MinCode], None, true).expect("pair");
        let acc = RecordDesc::try_new(
            3,
            3,
            &[SlotKind::Count, SlotKind::Count, SlotKind::MinCode],
            Some(0),
            true,
        )
        .expect("acc");
        let dist = DistinctDesc {
            group_words: 2,
            argument_words: 1,
            tags: 1,
            flags_word: Some(3),
            null_argument_bit: Some(1),
            count_slots: Arc::from([1]),
        };
        let fold = FoldDesc::try_distinct(pair, acc, dist).expect("fold");
        let layout = SingleArgPairLayout::bind(&fold).expect("bind");
        let mut fast = layout.template();
        let mut generic = vec![0_u64; layout.words()];
        let rows = [
            ([11_u64, 22], 0_u64, Some(7_u64), 30_u64, 1_u64),
            ([0, 0], 1, Some(0), MINCODE_NONE, 0),
            ([11, 22], 0, None, 30, 1),
        ];
        for (group, group_flags, arg, rep, valid) in rows {
            let arg_words = [arg.unwrap_or(0)];
            let args = [DistinctArg {
                words: &arg_words,
                is_null: arg.is_none(),
            }];
            let riders = RiderInput {
                words: &[rep],
                valid_words: &[valid],
                null_seen: false,
            };
            emit_distinct_pairs(
                &fold,
                &group,
                group_flags,
                &args,
                &riders,
                &mut generic,
                |rec| {
                    let want = arg.map(|a| [a]);
                    layout.write(
                        &mut fast,
                        &group,
                        group_flags,
                        want.as_ref().map(|w| &w[..]),
                        &[rep],
                        valid,
                    )?;
                    assert_eq!(&fast[..layout.words()], rec);
                    Ok(())
                },
            )
            .expect("emit");
        }
    }

    /// A proven non-null identity layout (no flags or validity word) writes
    /// the same compact record as generic emission and rejects any NULL
    /// group or argument instead of folding it into a non-null identity.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn identity_pair_layout_matches_generic_emit_and_rejects_nulls() {
        let pair = RecordDesc::try_new(3, 2, &[SlotKind::MinCode], None, false).expect("pair");
        let acc = RecordDesc::try_new(
            2,
            2,
            &[SlotKind::Count, SlotKind::Count, SlotKind::MinCode],
            Some(0),
            false,
        )
        .expect("acc");
        let dist = DistinctDesc {
            group_words: 2,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        };
        let fold = FoldDesc::try_distinct(pair, acc, dist).expect("fold");
        let layout = SingleArgPairLayout::bind(&fold).expect("bind");
        assert_eq!(layout.words(), 5);
        let mut fast = layout.template();
        let mut generic = vec![0_u64; layout.words()];
        let group = [11_u64, 22];
        let valid_arg = [DistinctArg {
            words: &[7],
            is_null: false,
        }];
        let riders = RiderInput {
            words: &[30],
            valid_words: &[1],
            null_seen: false,
        };
        emit_distinct_pairs(&fold, &group, 0, &valid_arg, &riders, &mut generic, |rec| {
            layout.write(&mut fast, &group, 0, Some(&[7]), &[30], 1)?;
            assert_eq!(&fast[..layout.words()], rec);
            assert_eq!(rec, [11, 22, 7, 30, 1]);
            Ok(())
        })
        .expect("emit");
        assert!(
            layout
                .write(&mut fast, &group, 1, Some(&[7]), &[30], 1)
                .is_err()
        );
        assert!(layout.write(&mut fast, &group, 0, None, &[30], 1).is_err());
        let null_arg = [DistinctArg {
            words: &[0],
            is_null: true,
        }];
        let null_emit =
            emit_distinct_pairs(&fold, &group, 0, &null_arg, &riders, &mut generic, |_| {
                Ok(())
            });
        assert!(null_emit.is_err());
        let null_group =
            emit_distinct_pairs(&fold, &group, 1, &valid_arg, &riders, &mut generic, |_| {
                Ok(())
            });
        assert!(null_group.is_err());
    }

    /// Generic emission on a compact (no `flags_word`) multi-tag layout
    /// validates every argument before emitting: a SQL `NULL` at tag 0 or at
    /// a later tag returns the non-null layout violation and emits nothing.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn compact_generic_emit_rejects_null_at_any_tag_before_emitting() {
        let pair = RecordDesc::try_new(3, 1, &[], None, false).expect("pair");
        let acc_slots = [SlotKind::Count, SlotKind::Count, SlotKind::Count];
        let acc = RecordDesc::try_new(1, 1, &acc_slots, Some(0), false).expect("acc");
        let dist = DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 2,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1, 2]),
        };
        let fold = FoldDesc::try_distinct(pair, acc, dist).expect("fold");
        let riders = RiderInput::empty();
        let mut scratch = vec![0_u64; fold.record.words()];
        let valid = DistinctArg {
            words: &[7],
            is_null: false,
        };
        let null = DistinctArg {
            words: &[0],
            is_null: true,
        };
        let mut emitted = Vec::new();
        emit_distinct_pairs(
            &fold,
            &[5],
            0,
            &[valid, valid],
            &riders,
            &mut scratch,
            |rec| {
                emitted.push(rec.to_vec());
                Ok(())
            },
        )
        .expect("valid emit");
        assert_eq!(emitted, vec![vec![5, 0, 7, 1], vec![5, 1, 7, 1]]);
        let expected = non_null_layout_violation().to_string();
        for args in [[null, valid], [valid, null]] {
            let mut calls = 0_usize;
            let err = emit_distinct_pairs(&fold, &[5], 0, &args, &riders, &mut scratch, |_| {
                calls += 1;
                Ok(())
            })
            .expect_err("null on compact layout");
            assert!(matches!(err, DataFusionError::Execution(_)));
            assert_eq!(err.to_string(), expected);
            assert_eq!(calls, 0);
        }
    }

    /// Three distinct arguments with a NULL middle tag: tag zero carries the
    /// floating SUM rider and its validity, and tag two (after the skipped
    /// NULL tag one) emits with cleared rider payload and validity.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an emitted record differs.
    #[test]
    fn null_middle_tag_does_not_leak_tag_zero_riders() {
        let pair = RecordDesc::try_new(4, 1, &[SlotKind::SumF64], None, true).expect("pair");
        let (count, sum) = (SlotKind::Count, SlotKind::SumF64);
        let acc_slots = [count, count, sum, count, count];
        let acc = RecordDesc::try_new(2, 1, &acc_slots, Some(0), true).expect("acc");
        let dist = DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 3,
            flags_word: Some(3),
            null_argument_bit: Some(1),
            count_slots: Arc::from([1, 3, 4]),
        };
        let fold = FoldDesc::try_distinct(pair, acc, dist).expect("fold");
        let mut scratch = vec![0_u64; fold.record.words()];
        let rows = [(1_u64, 7_u64, 1e308_f64), (1, 8, -1e308), (2, 7, 1e308)];
        let mut emitted = Vec::new();
        for (a, c, x) in rows {
            let args = [
                DistinctArg {
                    words: &[a],
                    is_null: false,
                },
                DistinctArg {
                    words: &[0],
                    is_null: true,
                },
                DistinctArg {
                    words: &[c],
                    is_null: false,
                },
            ];
            let riders = RiderInput {
                words: &[x.to_bits()],
                valid_words: &[1],
                null_seen: false,
            };
            emit_distinct_pairs(&fold, &[9], 0, &args, &riders, &mut scratch, |rec| {
                emitted.push(rec.to_vec());
                Ok(())
            })
            .expect("emit");
        }
        let expected: Vec<Vec<u64>> = rows
            .iter()
            .flat_map(|&(a, c, x)| {
                [
                    vec![9, 0, a, 0, x.to_bits(), 1, 1],
                    vec![9, 2, c, 0, 0, 1, 0],
                ]
            })
            .collect();
        assert_eq!(emitted, expected);
    }

    /// Q13-shaped owner fold: proven non-null string-fingerprint groups
    /// (identity layout, pairs routed by both group words) with 1-20 distinct
    /// arguments each, repeated pairs, and fingerprints sharing their low
    /// word, folded by a group-colocated owner whose region cannot hold one
    /// partition's pairs, so it subdivides and reduces each leaf directly.
    /// Every group's emitted `COUNT(DISTINCT)` equals the reference set size
    /// and the pool drains to zero.
    ///
    /// # Errors
    ///
    /// Returns a descriptor, region, or fold error.
    ///
    /// # Panics
    ///
    /// Panics if a group's count differs from the reference, the fold flushes
    /// Round 2 or never subdivides, or the pool does not drain.
    #[test]
    fn q13_identity_colocated_subdivided_direct_reduce_matches_reference() -> DataFusionResult<()> {
        use std::cell::Cell;
        use std::collections::BTreeMap;
        use std::rc::Rc;

        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use tokio_util::sync::CancellationToken;

        use crate::oracle::engine::owner::{OwnerFold, PartitionEntry, owned_result_records};
        use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm};
        use crate::resources::memory::TrackedReservation;

        let pair = RecordDesc::try_new(3, 2, &[], None, false)?;
        let acc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::Count], Some(0), false)?;
        let dist = DistinctDesc {
            group_words: 2,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        };
        let plan = OwnerPlan {
            fold: FoldDesc::try_distinct(pair, acc, dist)?,
            group_key: GroupKeyKind::Bytes,
            groups: 12_000,
            rows: Some(252_000),
            pbits: 2,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        };
        let (mut input, mut want) = (InMemoryPartitionInput::new(4), BTreeMap::new());
        for i in 0..12_000_u64 {
            let g = [i / 3, i.wrapping_mul(0x9E37_79B9_7F4A_7C15)];
            let n = i % 20 + 1;
            want.insert(g.to_vec(), n);
            let block = (0..2 * n).flat_map(|a| [g[0], g[1], a % n, 1]).collect();
            input.push_block(KeyHash::of(&g).partition(2), block);
        }
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let region = OwnerRegion::try_open(TrackedReservation::new("q13", &pool), 2 << 20, &plan)?;
        let sched: Vec<PartitionEntry<'_>> = (0..4)
            .map(|partition| PartitionEntry {
                partition,
                input: &input,
            })
            .collect();
        let token = CancellationToken::new();
        let mut fold = OwnerFold::try_open_group_colocated(plan, region, &sched, None, token)?;
        let depth = Rc::new(Cell::new(0_u8));
        let observed = Rc::clone(&depth);
        fold.set_sub_observer(move |_, _, d, _| observed.set(observed.get().max(d)));
        fold.fold_scheduled()?;
        assert!(!fold.round2_flushed());
        let out = fold.finish()?;
        let (recs, _) = owned_result_records(out.words(), ResultForm::Runs, 4);
        let (rows, rest) = recs.as_chunks::<4>();
        let got: BTreeMap<Vec<u64>, u64> = rows.iter().map(|r| (r[..2].to_vec(), r[3])).collect();
        assert_eq!((rows.len(), rest.len(), got), (want.len(), 0, want));
        assert!(depth.get() >= 1, "region must force nested subdivision");
        drop(out);
        assert_eq!(pool.reserved(), 0);
        Ok(())
    }
}
