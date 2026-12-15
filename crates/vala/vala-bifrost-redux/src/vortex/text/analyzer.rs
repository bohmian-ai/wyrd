//! The one versioned word analyzer shared by query analysis, exact scans and
//! index construction.
//!
//! Profile `wyrd-text-1` pins Unicode 17.0.0: UAX #29 word boundaries from
//! `unicode-segmentation`, canonical decomposition and composition from
//! `unicode-normalization`, and default (non-Turkic) full case folding from
//! ICU4X `icu_casemap`. A key is `NFC(fold(NFD(word)))` with the curly
//! apostrophe U+2019 mapped to `'`, so straight and curly internal apostrophes
//! produce one key.
//!
//! Tailoring: every ASCII character that is neither alphanumeric nor one of
//! the UAX #29 joiners `'`, `:`, `,`, `;` and `"` separates words and never
//! belongs to one, so underscores, periods, slashes and hyphens split words
//! even between digits. Text between those separators is segmented by UAX #29;
//! a segment containing a letter or digit is a word. Each word advances the
//! position by one, separators add none, and every word keeps its original
//! UTF-8 byte range.
//!
//! Pure ASCII runs take a byte loop with identical boundaries and no
//! temporary strings. A run that meets a non-ASCII character is handed to the
//! segmenter from its last settled boundary. Both loops consume input in
//! windows no larger than the remaining [`WorkUnit::InputBytes`] room, so the
//! work meter checks cancellation and the deadline inside a single long word.
//! A Unicode window that ends inside a word settles only boundaries with two
//! following non-ignorable characters in the window and restarts the
//! segmenter four non-ignorable characters back, which preserves UAX #29's
//! left and right context exactly.
//!
//! Known limit: the key of one non-ASCII word is normalized in a single step
//! after its bytes were metered, so a non-ASCII word longer than 64 KiB is
//! normalized without an intermediate check.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use icu_casemap::CaseMapper;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use super::error::SearchError;
use super::work::{Charge, ChargeKind, Charged, TextWork, WorkUnit};

/// The analyzer revision every key and position belongs to.
pub const ANALYZER_PROFILE: &str = "wyrd-text-1/unicode-17.0.0";

/// Pinned Unicode version of every analyzer table.
const UNICODE_VERSION: (u8, u8, u8) = (17, 0, 0);

/// Folds the profile requires, including mappings first defined in Unicode
/// 17 and full (F) expansions that simple folding cannot produce.
const FOLD_SENTINELS: [(&str, &str); 7] = [
    ("\u{A7CE}", "\u{A7CF}"),
    ("\u{16EA0}", "\u{16EBB}"),
    ("\u{16EB8}", "\u{16ED3}"),
    ("\u{DF}", "ss"),
    ("\u{1E9E}", "ss"),
    ("\u{130}", "i\u{307}"),
    ("\u{390}", "\u{3B9}\u{308}\u{301}"),
];

/// Upper bound on fold output capacity per input byte.
///
/// Full case folding expands UTF-8 at most threefold (U+0390 and U+03B0), and
/// the fold writer's doubling growth can at most double that capacity.
const FOLD_CAPACITY_PER_BYTE: usize = 6;

/// Smallest capacity a growing `String` allocates, which bounds the fold
/// output of words shorter than two bytes after decomposition.
const FOLD_MINIMUM_CAPACITY: usize = 8;

/// Result of checking the linked Unicode data once per process.
static PROFILE: LazyLock<Result<(), String>> = LazyLock::new(check_profile);

/// Confirms the linked tables match [`ANALYZER_PROFILE`].
///
/// # Errors
///
/// Returns [`SearchError::Profile`] when a table reports another Unicode
/// version or a required fold differs.
pub(super) fn verify_profile() -> Result<(), SearchError> {
    PROFILE.as_ref().map_or_else(
        |detail| {
            Err(SearchError::Profile {
                detail: format!("{ANALYZER_PROFILE}: {detail}"),
            })
        },
        |()| Ok(()),
    )
}

/// Compares every pinned property of the linked Unicode data.
fn check_profile() -> Result<(), String> {
    let (major, minor, update) = unicode_segmentation::UNICODE_VERSION;
    if (major, minor, update) != (17, 0, 0) {
        return Err(format!(
            "word boundaries use Unicode {major}.{minor}.{update}"
        ));
    }
    if unicode_normalization::UNICODE_VERSION != UNICODE_VERSION {
        return Err(format!(
            "normalization uses Unicode {:?}",
            unicode_normalization::UNICODE_VERSION
        ));
    }
    let mapper = CaseMapper::new();
    for (source, folded) in FOLD_SENTINELS {
        if mapper.fold_string(source) != folded {
            return Err(format!("case folding of {source:?} is not {folded:?}"));
        }
    }
    Ok(())
}

/// Receives each analyzed word in order.
pub(super) trait Tokens {
    /// Accepts one word's normalized key, original byte range and position.
    ///
    /// # Errors
    ///
    /// Returns the receiver's reservation or validation failure, which stops
    /// the analysis.
    fn token(
        &mut self,
        key: &[u8],
        source: Range<usize>,
        position: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError>;
}

/// How an ASCII joiner relates the characters around it.
enum Join {
    /// The joiner continues the current word.
    Yes,
    /// The word ends before the joiner.
    No,
    /// The decision needs a non-ASCII character.
    Unknown,
}

/// Returns whether `byte` always separates words and ends a Unicode run.
const fn is_separator(byte: u8) -> bool {
    byte.is_ascii()
        && !byte.is_ascii_alphanumeric()
        && !matches!(byte, b'\'' | b':' | b',' | b';' | b'"')
}

/// Applies UAX #29 rules WB6, WB7, WB11 and WB12 to an ASCII joiner.
fn join(previous: u8, byte: u8, next: Option<u8>) -> Join {
    let letters = matches!(byte, b'\'' | b':') && previous.is_ascii_alphabetic();
    let digits = matches!(byte, b'\'' | b',' | b';') && previous.is_ascii_digit();
    if !letters && !digits {
        return Join::No;
    }
    match next {
        Some(next) if !next.is_ascii() => Join::Unknown,
        Some(next)
            if (letters && next.is_ascii_alphabetic()) || (digits && next.is_ascii_digit()) =>
        {
            Join::Yes
        }
        _ => Join::No,
    }
}

/// Returns whether UAX #29 rule WB4 skips `c` (Extend, Format or ZWJ).
///
/// The pinned segmenter attaches exactly those characters to a preceding
/// period, so a two-character probe answers without its private tables.
fn is_ignorable(c: char) -> bool {
    if c.is_ascii() {
        return false;
    }
    let mut probe = [0_u8; 5];
    probe[0] = b'.';
    let width = c.encode_utf8(&mut probe[1..]).len();
    std::str::from_utf8(&probe[..=width])
        .is_ok_and(|pair| pair.split_word_bounds().nth(1).is_none())
}

/// Finds the settled boundary limit and restart point of an unfinished window.
///
/// Returns the start of the second-to-last and fourth-to-last non-ignorable
/// characters in `text[feed..end]`, or `None` when the window cannot settle a
/// boundary after `floor`.
fn settle(text: &str, floor: usize, feed: usize, end: usize) -> Option<(usize, usize)> {
    let mut starts = [0_usize; 4];
    let mut found = 0;
    for (offset, c) in text[feed..end].char_indices().rev() {
        if is_ignorable(c) {
            continue;
        }
        starts[found] = feed + offset;
        found += 1;
        if found == starts.len() {
            break;
        }
    }
    (found == starts.len() && starts[1] > floor).then_some((starts[1], starts[3]))
}

/// Appends one character's UTF-8 bytes to a charged key buffer.
fn push_char(buffer: &mut Charged<u8>, c: char, work: &mut TextWork) -> Result<(), SearchError> {
    let mut bytes = [0_u8; 4];
    buffer.extend_from_slice(c.encode_utf8(&mut bytes).as_bytes(), work)
}

/// Reusable analyzer scratch for one operation.
#[derive(Debug)]
pub(super) struct Tokenizer {
    /// Key of the word being emitted.
    key: Charged<u8>,
    /// Canonical decomposition of a non-ASCII word.
    decomposed: Charged<u8>,
    /// Admission for the case mapper's transient output.
    fold: Charge,
}

impl Tokenizer {
    /// Creates scratch that reserves nothing until a word needs it.
    pub(super) fn new(work: &TextWork) -> Self {
        Self {
            key: Charged::new(work, ChargeKind::Scratch),
            decomposed: Charged::new(work, ChargeKind::Scratch),
            fold: work.charge(ChargeKind::Scratch),
        }
    }

    /// Analyzes `text` into `out` and returns its word count.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] from a
    /// work check, [`SearchError::Resource`] when scratch is refused or a
    /// boundary needs more than one input window of context, and any error
    /// `out` raises.
    pub(super) fn analyze(
        &mut self,
        text: &str,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        let mut position = 0;
        let mut at = 0;
        while at < text.len() {
            at = self.ascii(text, at, &mut position, out, work)?;
            if at < text.len() {
                at = self.unicode(text, at, &mut position, out, work)?;
            }
        }
        Ok(position)
    }

    /// Meters `bytes` of consumed input.
    fn consume(bytes: usize, work: &mut TextWork) -> Result<(), SearchError> {
        work.record(|probe| &mut probe.analyzed_bytes, bytes);
        work.advance(WorkUnit::InputBytes, bytes)
    }

    /// Runs the ASCII loop from `start`; returns the end of `text` or the
    /// settled boundary where the Unicode loop must take over.
    fn ascii(
        &mut self,
        text: &str,
        start: usize,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<usize, SearchError> {
        let bytes = text.as_bytes();
        let mut word: Option<usize> = None;
        let mut metered = start;
        let mut at = start;
        loop {
            if at - metered == work.room(WorkUnit::InputBytes) {
                Self::consume(at - metered, work)?;
                metered = at;
            }
            let Some(&byte) = bytes.get(at) else {
                Self::consume(at - metered, work)?;
                if let Some(begin) = word {
                    self.emit(begin..at, position, out, work)?;
                }
                return Ok(at);
            };
            if !byte.is_ascii() {
                Self::consume(at - metered, work)?;
                return Ok(word.unwrap_or(at));
            }
            if byte.is_ascii_alphanumeric() {
                if word.is_none() {
                    word = Some(at);
                    self.key.clear();
                }
                self.key.push(byte.to_ascii_lowercase(), work)?;
                at += 1;
                continue;
            }
            if let Some(begin) = word {
                match join(bytes[at - 1], byte, bytes.get(at + 1).copied()) {
                    Join::Yes => {
                        self.key.push(byte, work)?;
                        at += 1;
                        continue;
                    }
                    Join::Unknown => {
                        Self::consume(at - metered, work)?;
                        return Ok(begin);
                    }
                    Join::No => {
                        self.emit(begin..at, position, out, work)?;
                        word = None;
                    }
                }
            }
            at += 1;
        }
    }

    /// Segments the run from the settled boundary `start` to the next ASCII
    /// separator and returns where that run ends.
    fn unicode(
        &mut self,
        text: &str,
        start: usize,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<usize, SearchError> {
        let bytes = text.as_bytes();
        let mut segment = start;
        let mut feed = start;
        let mut floor = start;
        loop {
            let room = work.room(WorkUnit::InputBytes);
            let mut end = text.floor_char_boundary(feed.saturating_add(room).min(text.len()));
            let separator = bytes[feed..end].iter().position(|&byte| is_separator(byte));
            let last = separator.is_some() || end == text.len();
            if let Some(offset) = separator {
                end = feed + offset;
            }
            let limits = if last {
                Some((end, end))
            } else {
                settle(text, floor, feed, end)
            };
            let Some((settled, resume)) = limits else {
                Self::consume(end - feed, work)?;
                if room == WorkUnit::InputBytes.limit() {
                    return Err(SearchError::resource(
                        "a word boundary needs more context than one 64 KiB analysis window",
                    ));
                }
                if end - feed < room {
                    work.check()?;
                }
                continue;
            };
            for (offset, _) in text[feed..end].split_word_bound_indices() {
                let boundary = feed + offset;
                if boundary > floor && boundary <= settled && boundary > segment {
                    self.segment(text, segment..boundary, position, out, work)?;
                    segment = boundary;
                }
            }
            Self::consume(end - feed, work)?;
            if last {
                if end > segment {
                    self.segment(text, segment..end, position, out, work)?;
                }
                return Ok(end);
            }
            floor = settled;
            feed = resume;
        }
    }

    /// Emits one UAX #29 segment when it contains a letter or digit.
    fn segment(
        &mut self,
        text: &str,
        source: Range<usize>,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let word = &text[source.clone()];
        let wordlike = word.bytes().any(|byte| byte.is_ascii_alphanumeric())
            || word.unicode_words().next().is_some();
        if !wordlike {
            return Ok(());
        }
        self.normalize(word, work)?;
        self.emit(source, position, out, work)
    }

    /// Writes `NFC(fold(NFD(word)))` with U+2019 mapped to `'` into the key.
    fn normalize(&mut self, word: &str, work: &mut TextWork) -> Result<(), SearchError> {
        self.decomposed.clear();
        for c in word.nfd() {
            push_char(&mut self.decomposed, c, work)?;
        }
        let decomposed = std::str::from_utf8(&self.decomposed)
            .map_err(|_| SearchError::corrupt("canonical decomposition produced invalid UTF-8"))?;
        let bound = decomposed
            .len()
            .saturating_mul(FOLD_CAPACITY_PER_BYTE)
            .max(FOLD_MINIMUM_CAPACITY);
        let held = self.fold.bytes();
        work.grow(&mut self.fold, bound.saturating_sub(held))?;
        let folded = CaseMapper::new().fold_string(decomposed);
        if let Cow::Owned(owned) = &folded {
            work.observe_capacity(0, owned.capacity(), self.fold.bytes());
        }
        self.key.clear();
        for c in folded.nfc() {
            push_char(&mut self.key, if c == '\u{2019}' { '\'' } else { c }, work)?;
        }
        Ok(())
    }

    /// Hands the current key to `out` and advances the position.
    fn emit(
        &self,
        source: Range<usize>,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        out.token(&self.key, source, *position, work)?;
        *position = position
            .checked_add(1)
            .ok_or_else(|| SearchError::invalid("a value has more than u32::MAX words"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ops::Range;

    use icu_casemap::CaseMapper;
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;

    use super::{Tokenizer, Tokens, is_separator, verify_profile};
    use crate::vortex::text::error::SearchError;
    use crate::vortex::text::work::{TextWork, WorkUnit};

    /// Status C and F mappings of Unicode 17.0.0 `CaseFolding.txt`.
    const CASE_FOLDING: &str = include_str!("casefold-17.0.0.txt");

    /// One analyzed word: key, original byte range and position.
    type Word = (String, Range<usize>, u32);

    /// Collects every analyzed word.
    struct Collect(Vec<Word>);

    impl Tokens for Collect {
        fn token(
            &mut self,
            key: &[u8],
            source: Range<usize>,
            position: u32,
            _work: &mut TextWork,
        ) -> Result<(), SearchError> {
            let key = String::from_utf8(key.to_vec()).expect("analyzer keys are UTF-8");
            self.0.push((key, source, position));
            Ok(())
        }
    }

    /// Analyzes `text` with only `room` input bytes left before the first check.
    fn analyze(text: &str, room: usize) -> Vec<Word> {
        let mut work = TextWork::bounded(64 << 20);
        let limit = WorkUnit::InputBytes.limit();
        work.advance(WorkUnit::InputBytes, limit - room)
            .expect("no check below the limit");
        let mut tokenizer = Tokenizer::new(&work);
        let mut words = Collect(Vec::new());
        tokenizer
            .analyze(text, &mut words, &mut work)
            .expect("analysis");
        words.0
    }

    /// The profile's key, computed independently of the analyzer's buffers.
    fn key(word: &str) -> String {
        let decomposed: String = word.nfd().collect();
        let folded = CaseMapper::new().fold_string(&decomposed).into_owned();
        folded
            .nfc()
            .map(|c| if c == '\u{2019}' { '\'' } else { c })
            .collect()
    }

    /// Whole-string UAX #29 segmentation between tailored separators.
    fn reference(text: &str) -> Vec<Word> {
        let mut words = Vec::new();
        let mut position = 0;
        let mut start = 0;
        let bytes = text.as_bytes();
        for end in (0..=bytes.len()).filter(|&at| at == bytes.len() || is_separator(bytes[at])) {
            for (offset, segment) in text[start..end].split_word_bound_indices() {
                let wordlike = segment.bytes().any(|byte| byte.is_ascii_alphanumeric())
                    || segment.unicode_words().next().is_some();
                if wordlike {
                    let source = start + offset..start + offset + segment.len();
                    words.push((key(segment), source, position));
                    position += 1;
                }
            }
            start = end + 1;
        }
        words
    }

    /// Builds the Unicode 17.0.0 C and F folding table from the fixture.
    fn folding() -> HashMap<char, String> {
        let header = CASE_FOLDING.lines().next().expect("fixture header");
        assert!(header.starts_with("# CaseFolding-17.0.0.txt"));
        let scalar =
            |hex: &str| char::from_u32(u32::from_str_radix(hex, 16).expect("hex")).expect("scalar");
        CASE_FOLDING
            .lines()
            .skip(1)
            .map(|line| {
                let fields: Vec<_> = line.split("; ").collect();
                assert!(matches!(fields[1], "C" | "F"), "{line}");
                (
                    scalar(fields[0]),
                    fields[2].split(' ').map(scalar).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn keys_follow_unicode_17_full_case_folding() {
        verify_profile().expect("pinned profile");
        let table = folding();
        assert_eq!(table.len(), 1585);
        for &source in table.keys() {
            let word = format!("a{source}");
            let folded: String = word
                .nfd()
                .map(|c| table.get(&c).cloned().unwrap_or_else(|| c.to_string()))
                .collect();
            let expected: String = folded.nfc().collect();
            let words = analyze(&word, WorkUnit::InputBytes.limit());
            assert_eq!(words.len(), 1, "{word:?}");
            assert_eq!(words[0].0, expected, "U+{:04X}", u32::from(source));
        }
    }

    #[test]
    fn tailored_words_keep_original_ranges() {
        let words = analyze("HTTP/2 503 payment_failed", WorkUnit::InputBytes.limit());
        let keys: Vec<_> = words.iter().map(|(key, _, _)| key.as_str()).collect();
        assert_eq!(keys, ["http", "2", "503", "payment", "failed"]);
        let words = analyze(
            "Straße STRASSE İ i can’t can't",
            WorkUnit::InputBytes.limit(),
        );
        assert_eq!(words[0].0, words[1].0);
        assert_eq!(words[0].1, 0..7);
        assert_ne!(words[2].0, words[3].0);
        assert_eq!(words[4].0, words[5].0);
        assert_eq!(words[4].0, "can't");
    }

    #[test]
    fn bounded_windows_match_whole_string_segmentation() {
        let samples = [
            "HTTP/2 503 payment_failed Straße_PAY-MENT/01.02",
            "can’t won't l'été 3,141;59 a:b 1:2 \"q\" x\"y 1'2 a'1",
            "e\u{301}\u{301}x a\u{200d}b 👍🏽ok 日本語テキスト 한국어 ﬁx ΣΑΣ İi",
            "a'\u{301}b 1'\u{301}2 x\u{200b}y 👩\u{200d}👩\u{200d}👧 family",
        ];
        for text in samples {
            let expected = reference(text);
            for room in [1, 2, 3, 5, 8, 13, WorkUnit::InputBytes.limit()] {
                assert_eq!(analyze(text, room), expected, "{text:?} with room {room}");
            }
        }
        let long = "日本語、ｶﾀｶﾅ\u{301}テキスト、".repeat(4_000);
        assert!(long.len() > 2 * WorkUnit::InputBytes.limit());
        assert_eq!(analyze(&long, 7), reference(&long));
        let word = "e\u{301}".repeat(30_000);
        let words = analyze(&word, WorkUnit::InputBytes.limit());
        assert_eq!(words, reference(&word));
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].0, "é".repeat(30_000));
    }
}
