//! Whole-token patterns matched against normalized keys.
//!
//! Patterns use normalized spelling and are never analyzed as prose, except
//! that a prefix or fuzzy operand must analyze to exactly one key. Every
//! pattern matches one complete key or, for a prefix, its first bytes.

use regex::bytes::{Regex, RegexBuilder};

use super::error::SearchError;
use super::query::Span;
use super::work::{Charge, ChargeKind, Charged, TextWork};

/// Default compiled-program and lazy-DFA cache ceilings of the `regex`
/// crate (10 MiB and 2 MiB), admitted before compilation.
const REGEX_COMPILE_BYTES: usize = 12 << 20;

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
        /// Anchored program over normalized key bytes.
        regex: Regex,
        /// Admission for the program and its matching cache, held until the
        /// pattern drops.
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
    /// The syntax is checked on its own before it is anchored, so a pattern
    /// cannot escape the anchoring group. Compilation is admitted first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for invalid syntax and
    /// [`SearchError::Resource`] when admission is refused or the program
    /// exceeds the admitted size.
    pub(super) fn regex(pattern: &str, work: &mut TextWork) -> Result<Self, SearchError> {
        let mut anchored = Charged::new(work, ChargeKind::Scratch);
        anchored.reserve_exact(pattern.len().saturating_add(6), work)?;
        anchored.extend_from_slice(b"^(?:", work)?;
        anchored.extend_from_slice(pattern.as_bytes(), work)?;
        anchored.extend_from_slice(b")$", work)?;
        if let Err(regex::Error::Syntax(detail)) = RegexBuilder::new(pattern).size_limit(0).build()
        {
            return Err(SearchError::invalid(format!("invalid regex: {detail}")));
        }
        let mut charge = work.charge(ChargeKind::Compile);
        let budget = REGEX_COMPILE_BYTES.min(work.grant_bytes().saturating_sub(work.held_bytes()));
        work.grow(&mut charge, budget)?;
        let source = std::str::from_utf8(&anchored)
            .map_err(|_| SearchError::invalid("the regex is not UTF-8"))?;
        let regex = RegexBuilder::new(source)
            .size_limit(budget / 6 * 5)
            .dfa_size_limit(budget / 6)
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

    /// Returns whether `key` matches.
    ///
    /// `row` is reusable fuzzy scratch.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when `key` is not UTF-8 and
    /// [`SearchError::Resource`] when fuzzy scratch is refused.
    pub(super) fn matches(
        &self,
        key: &[u8],
        operands: Operands<'_>,
        row: &mut Charged<u32>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        match self {
            Self::Prefix(span) => Ok(key.starts_with(span.of(operands.bytes))),
            Self::Regex { regex, .. } => Ok(regex.is_match(key)),
            Self::Like(span) => Ok(like(span.of(operands.wilds), text(key)?)),
            Self::Fuzzy { chars, distance } => within(
                chars.of(operands.chars),
                text(key)?,
                u32::from(*distance),
                row,
                work,
            ),
        }
    }
}

/// Reads a stored key as text.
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
    use super::{Wild, like};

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

    #[test]
    fn like_backtracks_to_the_latest_wildcard() {
        assert!(like(&items("%a%b"), "xaxxb"));
        assert!(like(&items("a%"), "a"));
        assert!(!like(&items("%a%b"), "xaxx"));
        assert!(like(&items("_é"), "xé"));
        assert!(!like(&items("_"), ""));
    }
}
