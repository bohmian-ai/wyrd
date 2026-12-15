//! Whole-token patterns matched against normalized keys.
//!
//! Patterns use normalized spelling and are never analyzed as prose, except
//! that a prefix or fuzzy operand must analyze to exactly one key. Every
//! pattern matches one complete key or, for a prefix, its first bytes.

use regex::bytes::{Regex, RegexBuilder};

use super::error::SearchError;
use super::query::Span;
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

    /// Returns whether `key` matches `pattern`, pattern `id` of the patterns
    /// this scratch was created for.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `key` is not UTF-8 and
    /// [`SearchError::Resource`] when fuzzy scratch is refused.
    ///
    /// # Panics
    ///
    /// Panics when `pattern` is a regex that [`Self::new`] did not clone,
    /// which only a call with another query's patterns could cause.
    pub(super) fn matches(
        &mut self,
        id: usize,
        pattern: &Pattern,
        key: &[u8],
        operands: Operands<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        match pattern {
            Pattern::Prefix(span) => Ok(key.starts_with(span.of(operands.bytes))),
            Pattern::Regex { .. } => Ok(self.regexes[id]
                .as_ref()
                .expect("Matching::new clones every regex of its patterns")
                .is_match(key)),
            Pattern::Like(span) => Ok(like(span.of(operands.wilds), text(key)?)),
            Pattern::Fuzzy { chars, distance } => within(
                chars.of(operands.chars),
                text(key)?,
                u32::from(*distance),
                &mut self.row,
                work,
            ),
        }
    }
}

/// Reads a stored key as text.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when `key` is not UTF-8.
fn text(key: &[u8]) -> Result<&str, SearchError> {
    std::str::from_utf8(key).map_err(|_| SearchError::corrupt("a stored key is not UTF-8"))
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
/// `operand`, stopping once every alignment exceeds the distance.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] when `row` growth is refused or a
/// length exceeds `u32::MAX`.
fn within(
    operand: &[char],
    text: &str,
    distance: u32,
    row: &mut Charged<u32>,
    work: &mut TextWork,
) -> Result<bool, SearchError> {
    if text.chars().count().abs_diff(operand.len()) > distance as usize {
        return Ok(false);
    }
    row.clear();
    row.reserve_exact(operand.len() + 1, work)?;
    for cost in 0..=operand.len() {
        row.push(super::error::coordinate(cost, "fuzzy operand")?, work)?;
    }
    for (index, c) in text.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = super::error::coordinate(index + 1, "fuzzy candidate")?;
        let mut best = row[0];
        for column in 1..row.len() {
            let above = row[column];
            let substitution = diagonal + u32::from(operand[column - 1] != c);
            row[column] = substitution.min(above + 1).min(row[column - 1] + 1);
            diagonal = above;
            best = best.min(row[column]);
        }
        if best > distance {
            return Ok(false);
        }
    }
    Ok(row[operand.len()] <= distance)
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
                            .matches(0, pattern, key, NO_OPERANDS, &mut work)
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
                let found =
                    matching.matches(0, &patterns[0], key.as_bytes(), NO_OPERANDS, &mut work)?;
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
}
