//! Whole-token patterns matched against normalized keys.
//!
//! Patterns use normalized spelling and are never analyzed as prose, except
//! that a prefix or fuzzy operand must analyze to exactly one key. Every
//! pattern matches one complete key or, for a prefix, its first bytes.

use std::ops::Range;

use regex::bytes::{Regex, RegexBuilder};

use super::error::{SearchError, coordinate};
use super::format::{ProbeNeighborhood, ValidatedKey, check_probe_edges};
use super::query::{Query, Span};
use super::work::{Charge, ChargeKind, Charged, TextWork};

/// Text before a pattern that anchors it at the start of the key.
const ANCHOR_START: &str = "\\A(?:";

/// Text after a pattern that closes its group and anchors the key's end.
///
/// `(?x)` and the newline end an extended-mode line comment the pattern may
/// close with, and are ignored whitespace in every mode, so the group and the
/// anchor always survive.
const ANCHOR_END: &str = "(?x)\n)\\z";

/// Bytes admitted per source byte for one parse of a pattern.
///
/// Parsing and Unicode class translation are not bounded by the library's
/// size limits. The worst constructs measured with the counting allocator,
/// case-insensitive Unicode classes such as `(?i)\pL`, request under 37 KiB
/// in total per source byte, including memory freed during the parse.
const PARSE_BYTES_PER_SOURCE_BYTE: usize = 64 << 10;

/// Compiled NFA ceiling handed to the library for each direction.
const PROGRAM_LIMIT: usize = 512 << 10;

/// Bytes admitted for compiling one anchored pattern beyond its parse.
///
/// The library requests at most about eight times [`PROGRAM_LIMIT`] in
/// total for both NFAs, the one-pass and small DFAs and prefilters,
/// including memory freed during compilation and refused compilations.
const PROGRAM_BYTES: usize = 10 * PROGRAM_LIMIT;

/// Lazy DFA cache capacity handed to the library.
const CACHE_LIMIT: usize = 256 << 10;

/// Bytes admitted per evaluation for one private matcher beyond its NFA
/// simulation tables ([`simulation_bytes`]): the clone, both lazy DFA caches,
/// the backtracking scratch and the simulation's stack.
pub(super) const MATCH_BYTES: usize = 2 << 20;

/// Fewest bytes the library's NFA size limit charges per state: every
/// builder state is counted at its full enum size, 32 bytes on 64-bit
/// targets, so a program within [`PROGRAM_LIMIT`] has at most
/// `PROGRAM_LIMIT / NFA_STATE_BYTES` states.
const NFA_STATE_BYTES: usize = 32;

/// Returns the bytes one matcher's NFA simulation tables can hold for
/// `regex`, whatever the haystack.
///
/// The library sizes them from the capturing NFA when a matcher's cache is
/// created, before any engine runs: two active-state sets, each a sparse set
/// of two 4-byte entries per state plus a table of 8-byte capture slots,
/// two per group, for every state and once more as search scratch. The
/// state count is bounded by [`PROGRAM_LIMIT`] alone, so the bound holds
/// for every program the compile admission accepted.
fn simulation_bytes(regex: &Regex) -> usize {
    let states = PROGRAM_LIMIT / NFA_STATE_BYTES;
    let slots = regex.captures_len().saturating_mul(2);
    let per_set = states
        .saturating_mul(slots.saturating_add(1))
        .saturating_add(slots.max(2))
        .saturating_mul(8);
    per_set.saturating_mul(2)
}

/// Returns the bytes admitted for one private matcher of `regex`.
fn matcher_bytes(regex: &Regex) -> usize {
    MATCH_BYTES.saturating_add(simulation_bytes(regex))
}

/// Returns the bytes one parse of `source_bytes` of pattern may request.
const fn parse_bytes(source_bytes: usize) -> usize {
    source_bytes.saturating_mul(PARSE_BYTES_PER_SOURCE_BYTE)
}

/// Parses the bare `pattern` once, so a pattern that only parses inside the
/// anchoring group is rejected; its compilation stops at an empty program.
///
/// The caller admits [`parse_bytes`] of the pattern first.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] when the bare pattern has invalid syntax.
fn check_syntax(pattern: &str) -> Result<(), SearchError> {
    match RegexBuilder::new(pattern).size_limit(0).build() {
        Err(regex::Error::Syntax(detail)) => {
            Err(SearchError::invalid(format!("invalid regex: {detail}")))
        }
        _ => Ok(()),
    }
}

/// One element of a parsed wildcard pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wild {
    /// `%`: zero or more Unicode scalars.
    Any,
    /// `_`: exactly one Unicode scalar.
    One,
    /// A literal scalar, possibly escaped with `\`.
    Char(char),
}

/// A compiled whole-token pattern.
#[derive(Debug)]
pub(super) enum Pattern {
    /// Keys starting with the bytes of one analyzed key.
    Prefix(Span),
    /// Keys matching wildcard items stored in the query's wildcard arena.
    Like(Span),
    /// Keys fully matching a regular expression.
    Regex {
        /// Anchored program over normalized key bytes; evaluations match
        /// through private clones so its own cache pool stays empty.
        regex: Regex,
        /// Admission for the parse and the program, held until the pattern
        /// drops.
        _admission: Charge,
    },
    /// Keys within a Levenshtein distance of one analyzed key's scalars.
    Fuzzy {
        /// Scalars of the operand in the query's scalar arena.
        chars: Span,
        /// Maximum edits, one or two.
        distance: u8,
    },
}

/// Query arenas a pattern reads its operand from.
#[derive(Debug, Clone, Copy)]
pub(super) struct Operands<'q> {
    /// Analyzed operand key bytes.
    pub(super) bytes: &'q [u8],
    /// Parsed wildcard items.
    pub(super) wilds: &'q [Wild],
    /// Operand scalars for fuzzy matching.
    pub(super) chars: &'q [char],
}

impl Pattern {
    /// Compiles `pattern` as a regular expression over whole normalized keys.
    ///
    /// Nothing is parsed before it is admitted: the anchored source is
    /// charged as scratch, then one parse of the bare pattern is charged and
    /// its syntax checked on its own, so a pattern cannot escape the
    /// anchoring group. The charge then grows by one parse of the anchored
    /// source plus [`PROGRAM_BYTES`] before compilation, so it covers every
    /// byte the library requests, including memory freed along the way.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for an empty pattern or invalid
    /// syntax, and [`SearchError::Resource`] when an admission is refused or
    /// the program exceeds [`PROGRAM_LIMIT`].
    pub(super) fn regex(pattern: &str, work: &mut TextWork) -> Result<Self, SearchError> {
        if pattern.is_empty() {
            return Err(SearchError::invalid("a regex pattern is empty"));
        }
        let length = pattern
            .len()
            .saturating_add(ANCHOR_START.len() + ANCHOR_END.len());
        let mut anchored = Charged::with_capacity(length, work, ChargeKind::Scratch)?;
        anchored.extend_from_slice(ANCHOR_START.as_bytes(), work)?;
        anchored.extend_from_slice(pattern.as_bytes(), work)?;
        anchored.extend_from_slice(ANCHOR_END.as_bytes(), work)?;
        let mut charge = work.charge(ChargeKind::Compile);
        work.grow(&mut charge, parse_bytes(pattern.len()))?;
        check_syntax(pattern)?;
        work.grow(
            &mut charge,
            parse_bytes(length).saturating_add(PROGRAM_BYTES),
        )?;
        let source = std::str::from_utf8(&anchored)
            .map_err(|_| SearchError::invalid("the regex is not UTF-8"))?;
        let regex = RegexBuilder::new(source)
            .size_limit(PROGRAM_LIMIT)
            .dfa_size_limit(CACHE_LIMIT)
            .build()
            .map_err(|error| match error {
                regex::Error::CompiledTooBig(limit) => SearchError::resource(format!(
                    "the regex exceeds its admitted {limit} byte program"
                )),
                other => SearchError::invalid(format!("invalid regex: {other}")),
            })?;
        Ok(Self::Regex {
            regex,
            _admission: charge,
        })
    }

    /// Parses a wildcard pattern into `wilds` and returns its span.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for an empty pattern or a trailing
    /// escape, and [`SearchError::Resource`] when the arena is refused.
    pub(super) fn like(
        pattern: &str,
        wilds: &mut Charged<Wild>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        if pattern.is_empty() {
            return Err(SearchError::invalid("a token wildcard pattern is empty"));
        }
        let start = super::error::coordinate(wilds.len(), "wildcard items")?;
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            let item = match c {
                '%' if wilds.last() == Some(&Wild::Any) && wilds.len() > start as usize => {
                    continue;
                }
                '%' => Wild::Any,
                '_' => Wild::One,
                '\\' => Wild::Char(chars.next().ok_or_else(|| {
                    SearchError::invalid("a token wildcard pattern ends with an escape")
                })?),
                other => Wild::Char(other),
            };
            wilds.push(item, work)?;
        }
        let end = super::error::coordinate(wilds.len(), "wildcard items")?;
        Ok(Self::Like(Span { start, end }))
    }

    /// Returns the prefix bytes when this pattern selects a key range.
    pub(super) fn prefix<'q>(&self, operands: Operands<'q>) -> Option<&'q [u8]> {
        match self {
            Self::Prefix(span) => Some(span.of(operands.bytes)),
            _ => None,
        }
    }
}

/// Pattern matching scratch owned by one evaluation.
///
/// Each regex matches through a private clone whose lazily built cache is
/// admitted as [`matcher_bytes`] before the clone exists and is freed with
/// it, so no matching cache outlives or escapes the evaluation's charge.
#[derive(Debug)]
pub(super) struct Matching {
    /// Reusable fuzzy distance row.
    row: Charged<u32>,
    /// Private matcher of each regex pattern, by pattern id.
    regexes: Charged<Option<Regex>>,
    /// Admission for every private matcher and its cache.
    _matchers: Charge,
}

impl Matching {
    /// Admits and clones a private matcher for every regex in `patterns`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the admission is refused;
    /// nothing is cloned in that case.
    pub(super) fn new(patterns: &[Pattern], work: &mut TextWork) -> Result<Self, SearchError> {
        let bytes = patterns
            .iter()
            .filter_map(|pattern| match pattern {
                Pattern::Regex { regex, .. } => Some(matcher_bytes(regex)),
                _ => None,
            })
            .fold(0, usize::saturating_add);
        let mut matchers = work.charge(ChargeKind::Scratch);
        work.grow(&mut matchers, bytes)?;
        let mut regexes = Charged::new(work, ChargeKind::Scratch);
        if bytes > 0 {
            regexes.reserve_exact(patterns.len(), work)?;
            for pattern in patterns {
                let private = match pattern {
                    Pattern::Regex { regex, .. } => Some(regex.clone()),
                    _ => None,
                };
                regexes.push(private, work)?;
            }
        }
        Ok(Self {
            row: Charged::new(work, ChargeKind::Scratch),
            regexes,
            _matchers: matchers,
        })
    }

    /// Returns whether validated UTF-8 `key` matches `pattern`, pattern `id` of
    /// the patterns this scratch was created for.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when fuzzy scratch is refused and
    /// propagates interruptions observed while metering fuzzy input bytes.
    ///
    /// # Panics
    ///
    /// Panics when `pattern` is a regex that [`Self::new`] did not clone,
    /// which only a call with another query's patterns could cause.
    pub(super) fn matches(
        &mut self,
        id: usize,
        pattern: &Pattern,
        key: &str,
        operands: Operands<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        match pattern {
            Pattern::Prefix(span) => Ok(key.as_bytes().starts_with(span.of(operands.bytes))),
            Pattern::Regex { .. } => Ok(self.regexes[id]
                .as_ref()
                .expect("Matching::new clones every regex of its patterns")
                .is_match(key.as_bytes())),
            Pattern::Like(span) => Ok(like(span.of(operands.wilds), key)),
            Pattern::Fuzzy { chars, distance } => within(
                chars.of(operands.chars),
                key,
                u32::from(*distance),
                &mut self.row,
                work,
            ),
        }
    }
}

/// Matches whole `text` against wildcard items, backtracking only to the
/// latest `%`.
fn like(items: &[Wild], text: &str) -> bool {
    let (mut item, mut at) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        let rest = &text[at..];
        let step = match items.get(item) {
            Some(Wild::Any) => {
                star = Some((item, at));
                item += 1;
                continue;
            }
            Some(Wild::One) => rest.chars().next().map(char::len_utf8),
            Some(Wild::Char(c)) => rest.starts_with(*c).then(|| c.len_utf8()),
            None if rest.is_empty() => return true,
            None => None,
        };
        if let Some(width) = step {
            item += 1;
            at += width;
            continue;
        }
        let Some((star_item, star_at)) = star else {
            return false;
        };
        let Some(skipped) = text[star_at..].chars().next() else {
            return false;
        };
        let resumed = star_at + skipped.len_utf8();
        star = Some((star_item, resumed));
        item = star_item + 1;
        at = resumed;
    }
}

/// Returns whether `text` is within `distance` Levenshtein edits of
/// `operand`, banding DP columns around the diagonal and metering input bytes
/// through `work`.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] when `row` growth is refused or a
/// length exceeds `u32::MAX`, and [`SearchError::Cancelled`] or
/// [`SearchError::Deadline`] observed at an input work check.
fn within(
    operand: &[char],
    text: &str,
    distance: u32,
    row: &mut Charged<u32>,
    work: &mut TextWork,
) -> Result<bool, SearchError> {
    let d = distance as usize;
    let max_chars = operand.len().saturating_add(d);
    let min_chars = operand.len().saturating_sub(d);
    if text.len() < min_chars || text.len() > max_chars.saturating_mul(4) {
        return Ok(false);
    }
    let band = d.saturating_mul(2).saturating_add(1).min(operand.len() + 1);
    let inf = distance.saturating_add(1);
    row.clear();
    row.reserve_exact(band, work)?;
    for cost in 0..=d.min(operand.len()) {
        row.push(super::error::coordinate(cost, "fuzzy operand")?, work)?;
    }
    while row.len() < band {
        row.push(inf, work)?;
    }
    let mut prev_col_end = d.min(operand.len());
    let mut base = 0_usize;
    let mut count = 0_usize;
    for (index, c) in text.chars().enumerate() {
        work.consume_input(c.len_utf8())?;
        let i = index + 1;
        count = i;
        if i > max_chars {
            return Ok(false);
        }
        let col_start = i.saturating_sub(d).max(1);
        let col_end = i.saturating_add(d).min(operand.len());
        let new_base = i.saturating_sub(d);
        let (mut diagonal, mut left) = if i <= d {
            let diag = row[0];
            let boundary = super::error::coordinate(i, "fuzzy candidate")?;
            row[0] = boundary;
            (diag, boundary)
        } else {
            (row[0], inf)
        };
        let mut best = if i <= d { row[0] } else { inf };
        for col in col_start..=col_end {
            let k = col - new_base;
            let above = if col <= prev_col_end {
                row[col - base]
            } else {
                inf
            };
            let substitution = diagonal.saturating_add(u32::from(operand[col - 1] != c));
            let cell = substitution
                .min(above.saturating_add(1))
                .min(left.saturating_add(1));
            row[k] = cell;
            diagonal = above;
            left = cell;
            best = best.min(cell);
        }
        if best > distance {
            return Ok(false);
        }
        prev_col_end = col_end;
        base = new_base;
    }
    if count < min_chars {
        return Ok(false);
    }
    Ok(row[operand.len() - base] <= distance)
}

/// Dictionary and posting-collection target shared by in-memory and detached
/// pattern expansion.
pub(super) trait PatternDictionary {
    /// Total number of terms in the dictionary.
    fn term_count(&self) -> usize;

    /// Returns the `(ordinal, key)` neighborhood around `id` for binary-search
    /// probing, validating local dictionary integrity and metering actual key
    /// accesses against [`WorkUnit::Terms`](super::work::WorkUnit::Terms).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the stored key or its local
    /// ordering violates dictionary invariants, plus interruptions observed at
    /// [`WorkUnit::Terms`](super::work::WorkUnit::Terms) checks.
    fn probe_key(&self, id: u32, work: &mut TextWork)
    -> Result<ProbeNeighborhood<'_>, SearchError>;

    /// Returns the validated UTF-8 key at `id` during sequential expansion,
    /// metering the actual key access against [`WorkUnit::Terms`](super::work::WorkUnit::Terms).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if the stored key is invalid, plus
    /// interruptions observed at
    /// [`WorkUnit::Terms`](super::work::WorkUnit::Terms) checks.
    fn scan_key(&self, id: u32, work: &mut TextWork) -> Result<ValidatedKey<'_>, SearchError>;

    /// Collects all postings of dictionary `term` into `slot`.
    ///
    /// # Errors
    ///
    /// Propagates posting decode, corruption, resource, and interruption
    /// errors.
    fn collect_term(
        &mut self,
        term: u32,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError>;
}

/// Finds the half-open dictionary term range starting with `prefix`, enforcing
/// consistent ordering bounds across probes and retained search edges while
/// metering every examined dictionary key against
/// [`WorkUnit::Terms`](super::work::WorkUnit::Terms).
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if any probed dictionary key is malformed or
/// violates strict ascending ordering bounds, [`SearchError::Invalid`] if term
/// coordinates exceed `u32`, and interruptions observed at
/// [`WorkUnit::Terms`](super::work::WorkUnit::Terms) checks.
pub(super) fn bounded_prefix_range(
    dict: &impl PatternDictionary,
    prefix: &[u8],
    work: &mut TextWork,
) -> Result<Range<usize>, SearchError> {
    let lower_bound = |inclusive_prefix: bool, work: &mut TextWork| -> Result<usize, SearchError> {
        let mut low = 0usize;
        let mut high = dict.term_count();
        let mut low_edge: Option<(u32, ValidatedKey<'_>)> = None;
        let mut high_edge: Option<(u32, ValidatedKey<'_>)> = None;
        while low < high {
            let middle = low + (high - low) / 2;
            let id = coordinate(middle, "dictionary terms")?;
            let probe = dict.probe_key(id, work)?;
            check_probe_edges(
                &probe,
                low_edge.as_ref().map(|(ord, k)| (*ord, k.as_str())),
                high_edge.as_ref().map(|(ord, k)| (*ord, k.as_str())),
            )?;
            let below = if inclusive_prefix {
                probe.mid.1.raw_bytes() < prefix || probe.mid.1.raw_bytes().starts_with(prefix)
            } else {
                probe.mid.1.raw_bytes() < prefix
            };
            if below {
                low_edge = Some(probe.right.unwrap_or(probe.mid));
                low = middle + 1;
            } else {
                high_edge = Some(probe.left.unwrap_or(probe.mid));
                high = middle;
            }
        }
        Ok(low)
    };
    let start = lower_bound(false, work)?;
    let end = lower_bound(true, work)?;
    Ok(start..end)
}

/// Expands every pattern node in `query` over `dict`, buffering matched term
/// IDs and flushing in bounded batches while checking
/// [`WorkUnit::Terms`](super::work::WorkUnit::Terms).
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] if an examined dictionary key is invalid or
/// out of strict ascending order, [`SearchError::Resource`] when scratch or
/// matcher growth is refused, [`SearchError::Invalid`] on coordinate overflow,
/// and interruptions observed at
/// [`WorkUnit::Terms`](super::work::WorkUnit::Terms) or fuzzy input checks.
pub(super) fn expand_patterns(
    dict: &mut impl PatternDictionary,
    query: &Query,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    let capacity = work.expansion_terms();
    let mut buffer = Charged::with_capacity(capacity, work, ChargeKind::Scratch)?;
    let mut prev_key = Charged::<u8>::new(work, ChargeKind::Scratch);
    let mut matching = Matching::new(query.patterns(), work)?;
    for (pattern, compiled) in query.patterns().iter().enumerate() {
        let slot = query.term_count() + coordinate(pattern, "patterns")?;
        work.record(|probe| &mut probe.dictionary_lookups, 1);
        let range = match compiled.prefix(query.operands()) {
            Some(prefix) => bounded_prefix_range(dict, prefix, work)?,
            None => 0..dict.term_count(),
        };
        let mut next = range.start;
        prev_key.clear();
        while next < range.end {
            while next < range.end && buffer.len() < capacity {
                let id = coordinate(next, "dictionary terms")?;
                let key = dict.scan_key(id, work)?;
                if !prev_key.is_empty() && &prev_key[..] >= key.raw_bytes() {
                    return Err(SearchError::corrupt(
                        "dictionary keys are not strictly ascending",
                    ));
                }
                prev_key.clear();
                prev_key.extend_from_slice(key.raw_bytes(), work)?;
                next += 1;
                if matching.matches(pattern, compiled, key.as_str(), query.operands(), work)? {
                    buffer.push(id, work)?;
                }
            }
            if buffer.len() == capacity {
                flush_expansion(dict, &mut buffer, slot, work)?;
            }
        }
        flush_expansion(dict, &mut buffer, slot, work)?;
    }
    Ok(())
}

/// Flushes buffered expansion term IDs through `dict` and clears `buffer`.
///
/// # Errors
///
/// Propagates posting collection errors from `dict`.
fn flush_expansion(
    dict: &mut impl PatternDictionary,
    buffer: &mut Charged<u32>,
    slot: u32,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if buffer.is_empty() {
        return Ok(());
    }
    work.record(|probe| &mut probe.expansion_batches, 1);
    work.record(|probe| &mut probe.expansion_terms, buffer.len());
    let buffered = buffer.len();
    if let Some(probe) = work.probe() {
        let grown = buffered.saturating_sub(probe.max_buffered_terms);
        super::probe::Observations::add(&mut probe.max_buffered_terms, grown);
    }
    for &term in buffer.iter() {
        dict.collect_term(term, slot, work)?;
    }
    buffer.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, StringArray};
    use arrow::record_batch::RecordBatch;

    use super::{
        ANCHOR_END, ANCHOR_START, MATCH_BYTES, Matching, Operands, Pattern, Wild, check_syntax,
        like, parse_bytes,
    };
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::vortex::text::{BatchText, Predicate, SearchError, TextWork};

    /// Returns every byte the global allocator was asked for by `operation`,
    /// including memory freed before it returns.
    fn requested<R>(operation: impl FnOnce() -> R) -> (R, usize) {
        let (result, stats) = count_thread_allocation_stats(operation);
        (result, stats.allocated_bytes + stats.reallocated_bytes)
    }

    /// Operands of a query without literal, wildcard or fuzzy operands.
    const NO_OPERANDS: Operands<'static> = Operands {
        bytes: &[],
        wilds: &[],
        chars: &[],
    };

    /// Parses ASCII wildcard text for the matcher without query arenas.
    fn items(pattern: &str) -> Vec<Wild> {
        pattern
            .chars()
            .map(|c| match c {
                '%' => Wild::Any,
                '_' => Wild::One,
                other => Wild::Char(other),
            })
            .collect()
    }

    /// `%` backtracks to its latest occurrence and `_` needs one scalar.
    #[test]
    fn like_backtracks_to_the_latest_wildcard() {
        assert!(like(&items("%a%b"), "xaxxb"));
        assert!(like(&items("a%"), "a"));
        assert!(!like(&items("%a%b"), "xaxx"));
        assert!(like(&items("_é"), "xé"));
        assert!(!like(&items("_"), ""));
    }

    /// An empty regex is invalid before anything is admitted, and an
    /// extended-mode trailing comment keeps whole-key anchoring in both
    /// readers while an escaping pattern stays invalid.
    #[test]
    fn regex_operands_keep_whole_key_anchoring() {
        let mut work = TextWork::observed(1 << 20);
        assert!(matches!(
            Pattern::regex("", &mut work),
            Err(SearchError::Invalid { .. })
        ));
        let probe = work.observations().expect("probe");
        assert_eq!((probe.admissions, work.held_bytes()), (0, 0));
        assert!(matches!(
            Pattern::regex("a)|(b", &mut work),
            Err(SearchError::Invalid { .. })
        ));
        let column: ArrayRef = Arc::new(StringArray::from(vec!["cache", "cached", "xcache"]));
        let batch = RecordBatch::try_from_iter([("detail", column)]).expect("one column");
        let expected = [Some(true), Some(false), Some(false)];
        for pattern in ["(?x)cache # comment", "(?x) c a c h e", "c.che"] {
            let mut work = TextWork::observed(64 << 20);
            let query = BatchText::bind(&batch, "detail", Predicate::Regex(pattern), &mut work)
                .expect("valid regex");
            let index = query.build(&mut work).expect("postings");
            let exact = query.exact(None, &mut work).expect("exact");
            let indexed = query.indexed(&index, None, &mut work).expect("indexed");
            assert_eq!(exact.truth(), expected, "{pattern}");
            assert_eq!(indexed.matches(), exact.matches(), "{pattern}");
        }
    }

    /// A grant covering only the anchored source refuses before the
    /// library parses anything.
    #[test]
    fn regex_admission_refuses_before_parsing() {
        let pattern = "(?i)\\pL+";
        let anchored = pattern.len() + ANCHOR_START.len() + ANCHOR_END.len();
        let mut work = TextWork::observed(anchored);
        let (result, refused) = requested(|| Pattern::regex(pattern, &mut work));
        assert!(matches!(result, Err(SearchError::Resource { .. })));
        let probe = work.observations().expect("probe");
        assert_eq!((probe.admissions, probe.refusals), (1, 1));
        assert_eq!(work.held_bytes(), 0);
        let mut work = TextWork::observed(64 << 20);
        let (result, admitted) = requested(|| Pattern::regex(pattern, &mut work));
        assert!(result.is_ok());
        // The source copy and the refusal messages are all that was
        // requested; one parse of this pattern requests over 100 KiB.
        assert!(refused < anchored + 1024, "{refused} bytes before refusal");
        assert!(admitted > 64 * refused, "{admitted} bytes when admitted");
    }

    /// The bare syntax parse fits the one parse admitted before it, everything
    /// the library requests while parsing and compiling, even for refused
    /// programs, fits the compile admission, and every evaluation's private
    /// matcher with its first matches fits its own.
    #[test]
    fn regex_allocations_stay_within_admission() {
        let keys: Vec<Vec<u8>> = vec![
            b"cache".to_vec(),
            "日本語テキストé".repeat(64).into_bytes(),
            vec![b'a'; 4096],
            "ßssiσς".repeat(256).into_bytes(),
        ];
        for pattern in [
            "c.che",
            "(?i)\\pL+",
            "(?i)\\pL\\pL\\pL\\pL\\pL\\pL\\pL\\pL",
            "\\W+\\w+",
            "(?:\\w|\\d|\\s){10}",
            "(?:a+?b*?){300}",
            "(?s:.){100}x",
            "\\w{50}",
        ] {
            let (parsed, parsing) = requested(|| check_syntax(pattern));
            assert!(parsed.is_ok(), "{pattern}");
            let parse = parse_bytes(pattern.len());
            assert!(
                parsing <= parse,
                "{pattern}: {parsing} > {parse} bare parse"
            );
            let mut work = TextWork::observed(64 << 20);
            let (compiled, compiling) = requested(|| Pattern::regex(pattern, &mut work));
            let peak = work.observations().expect("probe").peak_bytes;
            assert!(compiling <= peak, "{pattern}: {compiling} > {peak}");
            let Ok(compiled) = compiled else {
                assert!(matches!(compiled, Err(SearchError::Resource { .. })));
                assert_eq!(work.held_bytes(), 0);
                continue;
            };
            let program = work.held_bytes();
            let patterns = [compiled];
            let (matching, matched) = requested(|| {
                let mut matching = Matching::new(&patterns, &mut work).expect("admitted");
                for _ in 0..16 {
                    for key in &keys {
                        let pattern = &patterns[0];
                        matching
                            .matches(
                                0,
                                pattern,
                                std::str::from_utf8(key).expect("utf8 key"),
                                NO_OPERANDS,
                                &mut work,
                            )
                            .expect("match");
                    }
                }
                matching
            });
            let admitted = work.held_bytes() - program;
            assert!(admitted >= MATCH_BYTES);
            assert!(matched <= admitted, "{pattern}: {matched} > {admitted}");
            drop((matching, patterns));
            assert_eq!(work.held_bytes(), 0);
        }
    }

    /// A capture-heavy program whose match falls back to NFA simulation is
    /// admitted for its capture-slot tables before the matcher exists: a
    /// 2.5 MiB evaluation grant refuses it before the library grows anything,
    /// and a grant that admits it covers every byte the match requests.
    #[test]
    fn capture_slot_tables_are_admitted_before_matching() {
        let source = format!(r"\bé{}a{{1500}}", "(a)".repeat(64));
        let key = format!("é{}", "a".repeat(1564));
        let mut compile = TextWork::observed(64 << 20);
        let patterns = [Pattern::regex(&source, &mut compile).expect("admitted program")];
        for (grant, admits) in [(5 << 19, false), (256 << 20, true)] {
            let mut work = TextWork::observed(grant);
            let (outcome, matched) = requested(|| {
                let mut matching = Matching::new(&patterns, &mut work)?;
                let found = matching.matches(0, &patterns[0], &key, NO_OPERANDS, &mut work)?;
                Ok::<_, SearchError>((matching, found))
            });
            let probe = work.observations().expect("probe");
            assert_eq!(probe.unadmitted_growths, 0);
            match (admits, outcome) {
                (false, Err(SearchError::Resource { .. })) => {
                    assert_eq!((probe.admissions, work.held_bytes()), (0, 0));
                    assert!(matched < 4096, "{matched} bytes before refusal");
                }
                (true, Ok((matching, found))) => {
                    assert!(found);
                    let admitted = work.held_bytes();
                    assert!(matched <= admitted, "{matched} > {admitted}");
                    drop(matching);
                    assert_eq!(work.held_bytes(), 0);
                }
                (_, other) => panic!("grant {grant}: unexpected {other:?}"),
            }
        }
    }

    /// Banded fuzzy matching handles edits at distance 0..=2, rejects distance 3,
    /// finishes 70,000-scalar inputs quickly, and observes cancellation and
    /// deadline expiry inside a long key.
    #[test]
    fn fuzzy_within_is_banded_and_interruptible() {
        use super::within;
        use crate::vortex::text::work::{ChargeKind, Charged, WorkUnit};

        let mut work = TextWork::observed(1 << 20);
        let mut row = Charged::new(&work, ChargeKind::Scratch);
        let abc: Vec<char> = "abc".chars().collect();
        assert!(within(&abc, "abc", 1, &mut row, &mut work).expect("d0"));
        assert!(within(&abc, "axc", 1, &mut row, &mut work).expect("sub1"));
        assert!(within(&abc, "abxc", 1, &mut row, &mut work).expect("ins1"));
        assert!(within(&abc, "ac", 1, &mut row, &mut work).expect("del1"));
        assert!(within(&abc, "bc", 1, &mut row, &mut work).expect("head del1"));
        assert!(!within(&abc, "bac", 1, &mut row, &mut work).expect("swap needs 2"));
        assert!(within(&abc, "bac", 2, &mut row, &mut work).expect("swap d2"));
        assert!(within(&abc, "axbcy", 2, &mut row, &mut work).expect("2 ins"));
        assert!(within(&abc, "c", 2, &mut row, &mut work).expect("2 del"));
        assert!(!within(&abc, "xyz", 2, &mut row, &mut work).expect("d3 miss"));
        assert!(!within(&abc, "abcdef", 2, &mut row, &mut work).expect("len3 miss"));

        let long: Vec<char> = vec!['a'; 70_000];
        let same = "a".repeat(70_000);
        let two_edits = format!("{}bb", "a".repeat(69_998));
        let three_edits = format!("{}bbb", "a".repeat(69_997));
        assert!(within(&long, &same, 2, &mut row, &mut work).expect("70k identical"));
        assert!(within(&long, &two_edits, 2, &mut row, &mut work).expect("70k 2 edits"));
        assert!(!within(&long, &three_edits, 2, &mut row, &mut work).expect("70k 3 edits"));

        let column: ArrayRef = Arc::new(StringArray::from(vec![
            same.as_str(),
            two_edits.as_str(),
            three_edits.as_str(),
        ]));
        let batch = RecordBatch::try_from_iter([("detail", column)]).expect("one column");
        let mut batch_work = TextWork::observed(64 << 20);
        let query = BatchText::bind(
            &batch,
            "detail",
            Predicate::Fuzzy(&same, 2),
            &mut batch_work,
        )
        .expect("bind 70k fuzzy");
        let postings = query.build(&mut batch_work).expect("build 70k fuzzy");
        let exact = query.exact(None, &mut batch_work).expect("exact 70k fuzzy");
        let indexed = query
            .indexed(&postings, None, &mut batch_work)
            .expect("indexed 70k fuzzy");
        assert_eq!(exact.truth(), &[Some(true), Some(true), Some(false)]);
        assert_eq!(indexed.truth(), exact.truth());
        drop((exact, indexed, postings, query));
        assert_eq!(batch_work.held_bytes(), 0);
        drop(row);
        assert_eq!(work.held_bytes(), 0);

        for deadline in [false, true] {
            let mut work = TextWork::observed(1 << 20);
            let mut row = Charged::new(&work, ChargeKind::Scratch);
            if deadline {
                work.expire_after_first_unit_for_test(WorkUnit::InputBytes);
            } else {
                work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
            }
            let result = within(&long, &same, 2, &mut row, &mut work);
            match result {
                Err(SearchError::Deadline { .. }) if deadline => {}
                Err(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected interruption, got {other:?}"),
            }
            let probe = work.observations().expect("probe");
            assert!(
                probe.completed_units(WorkUnit::InputBytes) <= WorkUnit::InputBytes.limit(),
                "exceeded input bound: {}",
                probe.completed_units(WorkUnit::InputBytes)
            );
            drop(row);
            assert_eq!(work.held_bytes(), 0);
        }
    }
}
