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
//! a segment containing a Unicode letter or decimal digit is a word. Each word
//! advances the position by one, separators add none, and every word keeps its
//! original UTF-8 byte range.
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
//! A non-ASCII word is classified, decomposed, folded and recomposed in
//! passes that meter input as they consume it, a character or a window that
//! no nested pass shares, so the checks bound the combined work of every
//! pass of a word of any length. Decomposition reorders combining marks and
//! composition holds blocked marks in charged buffers, never in a library's
//! internal storage; the passes reproduce `unicode-normalization`'s
//! `nfd` and `nfc` exactly from its per-character tables. Ranges always come
//! from the original text, never from a normalized buffer.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use icu_casemap::CaseMapper;
use icu_casemap::provider::Baked;
use icu_casemap::provider::data::{CaseMapDataKind, CaseType};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use unicode_normalization::char::{canonical_combining_class, compose, decompose_canonical};
use unicode_segmentation::UnicodeSegmentation;

use super::error::SearchError;
use super::work::{Charge, ChargeKind, Charged, ChargedString, TextWork, WorkUnit};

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

/// Upper bound on fold output capacity per input byte of one window.
///
/// Full case folding expands UTF-8 at most threefold (U+0390 and U+03B0), and
/// the fold writer's doubling growth can at most double that capacity.
const FOLD_CAPACITY_PER_BYTE: usize = 6;

/// Smallest capacity a growing `String` allocates, which bounds the fold
/// output of windows shorter than two bytes.
const FOLD_MINIMUM_CAPACITY: usize = 8;

/// Result of checking the linked Unicode data once per process.
static PROFILE: LazyLock<Result<(), &'static str>> = LazyLock::new(check_profile);

/// Confirms the linked tables match [`ANALYZER_PROFILE`] without heap allocations.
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

/// Stack-only comparator verifying that streamed full case-fold slices equal
/// `expected` byte-for-byte with zero heap allocations.
struct FoldMatch<'a> {
    /// Unmatched tail of the expected folded output.
    remaining: &'a str,
    /// Set once an emitted slice disagrees with `remaining`.
    mismatch: bool,
}

impl FoldMatch<'_> {
    /// Advances `remaining` by `slice`, marking mismatch on any divergence.
    fn push_str(&mut self, slice: &str) {
        if self.mismatch {
            return;
        }
        if let Some(rest) = self.remaining.strip_prefix(slice) {
            self.remaining = rest;
        } else {
            self.mismatch = true;
        }
    }

    /// Encodes `ch` to a 4-byte stack buffer and checks it against `remaining`.
    fn push_char(&mut self, ch: char) {
        let mut buf = [0_u8; 4];
        self.push_str(ch.encode_utf8(&mut buf));
    }
}

/// Streams the locale-independent default full Unicode case folding (root locale,
/// non-Turkic C+F mappings matching `CaseMapper::new().fold_string`) of `ch` into
/// `sink` directly from [`Baked::SINGLETON_CASE_MAP_V1`] without allocating.
fn fold_char_root(ch: char, sink: &mut FoldMatch<'_>) {
    // Full root-locale special cases hardcoded in ICU4X `CaseMap::full_fold_special_case`.
    match ch {
        '\u{49}' => {
            sink.push_char('\u{69}');
            return;
        }
        '\u{130}' => {
            sink.push_str("i\u{307}");
            return;
        }
        _ => {}
    }

    let cm = Baked::SINGLETON_CASE_MAP_V1;
    let data = cm.trie.get(ch);
    match data.kind {
        CaseMapDataKind::Delta(_, case_type, delta) => {
            if matches!(case_type, CaseType::Upper | CaseType::Title) {
                let mapped = u32::from(ch)
                    .checked_add_signed(i32::from(delta))
                    .and_then(char::from_u32)
                    .unwrap_or(ch);
                sink.push_char(mapped);
            } else {
                sink.push_char(ch);
            }
        }
        CaseMapDataKind::Uncased(_) => sink.push_char(ch),
        CaseMapDataKind::Exception(case_type, idx) => {
            let ex = cm.exceptions.get(idx).decode();
            if let Some(full) = &ex.full {
                let folded = full[1].as_ref();
                if !folded.is_empty() {
                    sink.push_str(folded);
                    return;
                }
            }
            if ex.bits.no_simple_case_folding {
                sink.push_char(ch);
                return;
            }
            if matches!(case_type, Some(CaseType::Upper | CaseType::Title))
                && let Some(delta) = ex.simple_case_delta
            {
                let next_cp = if ex.bits.negative_delta {
                    u32::from(ch).checked_sub(delta)
                } else {
                    u32::from(ch).checked_add(delta)
                };
                let mapped = next_cp.and_then(char::from_u32).unwrap_or(ch);
                sink.push_char(mapped);
                return;
            }
            let mapped = ex.casefold.or(ex.lowercase).unwrap_or(ch);
            sink.push_char(mapped);
        }
    }
}

/// Compares every pinned property of the linked Unicode data without allocating.
///
/// # Errors
///
/// Returns a static description of the first table whose Unicode version or
/// required fold differs from the profile.
fn check_profile() -> Result<(), &'static str> {
    let expected_unicode = (
        u64::from(UNICODE_VERSION.0),
        u64::from(UNICODE_VERSION.1),
        u64::from(UNICODE_VERSION.2),
    );
    if unicode_segmentation::UNICODE_VERSION != expected_unicode {
        return Err("word boundaries use mismatched Unicode version");
    }
    if unicode_normalization::UNICODE_VERSION != UNICODE_VERSION {
        return Err("normalization uses mismatched Unicode version");
    }
    for (source, folded) in FOLD_SENTINELS {
        let mut sink = FoldMatch {
            remaining: folded,
            mismatch: false,
        };
        for ch in source.chars() {
            fold_char_root(ch, &mut sink);
        }
        if sink.mismatch || !sink.remaining.is_empty() {
            return Err("case folding sentinel mismatch");
        }
    }
    let categories = CodePointMapData::<GeneralCategory>::new();
    for (character, expected) in [
        ('\u{A7CE}', GeneralCategory::UppercaseLetter),
        ('\u{16EA0}', GeneralCategory::UppercaseLetter),
        ('\u{0345}', GeneralCategory::NonspacingMark),
        ('\u{00B2}', GeneralCategory::OtherNumber),
        ('\u{0660}', GeneralCategory::DecimalNumber),
    ] {
        let actual = categories.get(character);
        if actual != expected {
            return Err("general category sentinel mismatch");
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
        key: &str,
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

/// Appends one character's UTF-8 bytes to a charged buffer.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] when growth is refused.
fn push_char(buffer: &mut Charged<u8>, c: char, work: &mut TextWork) -> Result<(), SearchError> {
    let mut bytes = [0_u8; 4];
    buffer.extend_from_slice(c.encode_utf8(&mut bytes).as_bytes(), work)
}

/// Returns the end of the next metered window of `text` from `at`: at most
/// the remaining input room and always at least one whole scalar.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] when an
/// early check observes either.
fn window(text: &str, at: usize, work: &mut TextWork) -> Result<usize, SearchError> {
    let scalar = text[at..].chars().next().map_or(0, char::len_utf8);
    let room = work.input_room(scalar)?;
    Ok(text.floor_char_boundary(at.saturating_add(room).min(text.len())))
}

/// Returns the next metered window of the UTF-8 `bytes` from `at` as text:
/// at most the remaining input room and always at least one whole scalar.
///
/// Validation reads only the window, so it is metered with the window
/// instead of running over a whole buffer between checks.
///
/// # Errors
///
/// Returns [`SearchError::Corrupt`] when the window is empty or not UTF-8,
/// and [`SearchError::Cancelled`] or [`SearchError::Deadline`] when an early
/// check observes either.
fn utf8_window<'b>(
    bytes: &'b [u8],
    at: usize,
    work: &mut TextWork,
) -> Result<&'b str, SearchError> {
    let scalar = bytes.get(at).map_or(0, |byte| match byte.leading_ones() {
        width @ 2..=4 => width as usize,
        _ => 1,
    });
    let room = work.input_room(scalar)?;
    let mut end = at.saturating_add(room).min(bytes.len());
    while end > at && bytes.get(end).is_some_and(|&byte| byte & 0xC0 == 0x80) {
        end -= 1;
    }
    std::str::from_utf8(&bytes[at..end])
        .ok()
        .filter(|piece| !piece.is_empty())
        .ok_or_else(|| SearchError::corrupt("canonical decomposition produced invalid UTF-8"))
}

/// Returns whether `c` is a Unicode letter or decimal digit under the pinned
/// Unicode 17.0.0 profile.
fn alphanumeric(c: char) -> bool {
    if c.is_ascii_alphanumeric() {
        return true;
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter.contains(category) || category == GeneralCategory::DecimalNumber
}

/// Returns whether `segment` contains a letter or digit, metering the bytes
/// read up to the first one.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] from a
/// work check.
fn wordlike(segment: &str, work: &mut TextWork) -> Result<bool, SearchError> {
    let mut at = 0;
    while at < segment.len() {
        let end = window(segment, at, work)?;
        let found = segment[at..end]
            .char_indices()
            .find(|&(_, c)| alphanumeric(c))
            .map(|(offset, c)| at + offset + c.len_utf8());
        Tokenizer::consume(found.unwrap_or(end) - at, work)?;
        if found.is_some() {
            return Ok(true);
        }
        at = end;
    }
    Ok(false)
}

/// Pending non-starters of one combining sequence, grouped by canonical
/// combining class with each class in arrival order.
///
/// Releasing walks the classes in ascending order, which is the stable sort
/// `unicode-normalization`'s `nfd` performs, in linear time with one work
/// unit per emitted byte, so a sequence of any length is reordered between
/// work checks instead of in one unchecked sort.
#[derive(Debug)]
struct Marks {
    /// Each pending mark and the index of the next mark of its class; the
    /// link of a class's last mark is unused.
    links: Charged<(char, u32)>,
    /// First and last index of each class in `links`, valid while its bit
    /// in `used` is set.
    ends: [(u32, u32); 256],
    /// Bit `class` is set while that class holds a pending mark.
    used: [u64; 4],
}

impl Marks {
    /// Creates an empty sequence that reserves nothing until a mark arrives.
    fn new(work: &TextWork) -> Self {
        Self {
            links: Charged::new(work, ChargeKind::Scratch),
            ends: [(0, 0); 256],
            used: [0; 4],
        }
    }

    /// Drops every pending mark, so a sequence an error interrupted never
    /// reaches the next word.
    fn clear(&mut self) {
        self.links.clear();
        self.used = [0; 4];
    }

    /// Writes the canonical decomposition of `text` to `emit` in canonical
    /// order, metering each character before decomposing it and each mark
    /// it releases; marks still pending at the end wait for more text or
    /// [`Self::release`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when mark growth is refused,
    /// interruptions from a work check, and any error `emit` raises.
    fn decompose(
        &mut self,
        text: &str,
        work: &mut TextWork,
        emit: &mut impl FnMut(char, &mut TextWork) -> Result<(), SearchError>,
    ) -> Result<(), SearchError> {
        for c in text.chars() {
            Tokenizer::consume(c.len_utf8(), work)?;
            let mut outcome = Ok(());
            decompose_canonical(c, |part| {
                if outcome.is_ok() {
                    outcome = self.arrange(part, work, emit);
                }
            });
            outcome?;
        }
        Ok(())
    }

    /// Holds one decomposed non-starter, or releases the pending marks and
    /// then the starter `part`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when mark growth is refused or more
    /// than `u32::MAX` marks are pending, interruptions from a work check,
    /// and any error `emit` raises.
    fn arrange(
        &mut self,
        part: char,
        work: &mut TextWork,
        emit: &mut impl FnMut(char, &mut TextWork) -> Result<(), SearchError>,
    ) -> Result<(), SearchError> {
        let class = canonical_combining_class(part);
        if class == 0 {
            self.release(work, emit)?;
            return emit(part, work);
        }
        let index = u32::try_from(self.links.len())
            .map_err(|_| SearchError::resource("a combining sequence exceeds u32::MAX marks"))?;
        self.links.push((part, 0), work)?;
        let (word, bit) = (usize::from(class / 64), 1u64 << (class % 64));
        let ends = &mut self.ends[usize::from(class)];
        if self.used[word] & bit == 0 {
            self.used[word] |= bit;
            *ends = (index, index);
        } else {
            self.links[ends.1 as usize].1 = index;
            ends.1 = index;
        }
        Ok(())
    }

    /// Emits the pending marks stably ordered by combining class and clears
    /// them, metering each emitted mark.
    ///
    /// # Errors
    ///
    /// Returns interruptions from a work check and any error `emit` raises.
    fn release(
        &mut self,
        work: &mut TextWork,
        emit: &mut impl FnMut(char, &mut TextWork) -> Result<(), SearchError>,
    ) -> Result<(), SearchError> {
        for word in 0..self.used.len() {
            while self.used[word] != 0 {
                let class = word * 64 + self.used[word].trailing_zeros() as usize;
                self.used[word] &= self.used[word] - 1;
                let (mut at, last) = self.ends[class];
                loop {
                    let (mark, next) = self.links[at as usize];
                    work.consume_input(mark.len_utf8())?;
                    emit(mark, work)?;
                    if at == last {
                        break;
                    }
                    at = next;
                }
            }
        }
        self.links.clear();
        Ok(())
    }
}

/// Appends a finished key character, mapping U+2019 to `'`.
///
/// # Errors
///
/// Returns [`SearchError::Resource`] when key growth is refused.
fn put(key: &mut ChargedString, c: char, work: &mut TextWork) -> Result<(), SearchError> {
    key.push(if c == '\u{2019}' { '\'' } else { c }, work)
}

/// Canonical composition of a decomposed character stream into a key.
///
/// The state machine is `unicode-normalization`'s `nfc` recomposition; its
/// blocked marks live in a caller-charged buffer.
#[derive(Debug, Default)]
struct Composer {
    /// Starter that later characters may still compose with.
    composee: Option<char>,
    /// Combining class of the latest blocked mark.
    last: Option<u8>,
}

impl Composer {
    /// Composes `c` with the pending starter or writes finished characters.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when `blocked` or `key` growth is
    /// refused.
    fn push(
        &mut self,
        c: char,
        blocked: &mut Charged<char>,
        key: &mut ChargedString,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let class = canonical_combining_class(c);
        let Some(starter) = self.composee else {
            if class != 0 {
                return put(key, c, work);
            }
            self.composee = Some(c);
            return Ok(());
        };
        if let Some(last) = self.last
            && last >= class
        {
            if class == 0 {
                self.flush(blocked, key, work)?;
                self.composee = Some(c);
                return Ok(());
            }
            self.last = Some(class);
            return blocked.push(c, work);
        }
        if let Some(composed) = compose(starter, c) {
            self.composee = Some(composed);
            return Ok(());
        }
        if class == 0 {
            // No mark is blocked here: `last` is set whenever one is.
            put(key, starter, work)?;
            self.composee = Some(c);
            return Ok(());
        }
        self.last = Some(class);
        blocked.push(c, work)
    }

    /// Writes the pending starter, then every blocked mark, and resets;
    /// each blocked mark is one metered unit per byte.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when key growth is refused and
    /// interruptions from a work check.
    fn flush(
        &mut self,
        blocked: &mut Charged<char>,
        key: &mut ChargedString,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if let Some(starter) = self.composee.take() {
            put(key, starter, work)?;
        }
        for &mark in blocked.iter() {
            work.consume_input(mark.len_utf8())?;
            put(key, mark, work)?;
        }
        blocked.clear();
        self.last = None;
        Ok(())
    }
}

/// Reusable analyzer scratch for one operation.
#[derive(Debug)]
pub(super) struct Tokenizer {
    /// Key of the word being emitted.
    key: ChargedString,
    /// Canonical decomposition of a non-ASCII word.
    decomposed: Charged<u8>,
    /// Pending non-starters of the combining sequence being decomposed.
    marks: Marks,
    /// Marks blocked from composing with the pending starter.
    blocked: Charged<char>,
    /// Admission for the case mapper's transient output of one window.
    fold: Charge,
}

impl Tokenizer {
    /// Creates scratch that reserves nothing until a word needs it.
    pub(super) fn new(work: &TextWork) -> Self {
        Self {
            key: ChargedString::new(work, ChargeKind::Scratch),
            decomposed: Charged::new(work, ChargeKind::Scratch),
            marks: Marks::new(work),
            blocked: Charged::new(work, ChargeKind::Scratch),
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

    /// Meters `bytes` of consumed input, at most one window.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] when
    /// the early check or the check at the bound observes either.
    fn consume(bytes: usize, work: &mut TextWork) -> Result<(), SearchError> {
        work.record(|probe| &mut probe.analyzed_bytes, bytes);
        work.consume_input(bytes)
    }

    /// Runs the ASCII loop from `start`; returns the end of `text` or the
    /// settled boundary where the Unicode loop must take over.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when key growth is refused,
    /// interruptions from a work check, and any error `out` raises.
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
            if at - metered >= work.room(WorkUnit::InputBytes) {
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
                self.key.push(char::from(byte.to_ascii_lowercase()), work)?;
                at += 1;
                continue;
            }
            if let Some(begin) = word {
                match join(bytes[at - 1], byte, bytes.get(at + 1).copied()) {
                    Join::Yes => {
                        self.key.push(char::from(byte), work)?;
                        at += 1;
                        continue;
                    }
                    Join::Unknown => {
                        Self::consume(at - metered, work)?;
                        return Ok(begin);
                    }
                    Join::No => {
                        if at > metered {
                            Self::consume(at - metered, work)?;
                            metered = at;
                        }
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
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused or a
    /// boundary needs more than one input window of context, interruptions
    /// from a work check, and any error `out` raises.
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
        // Separator discovery resumes at `scanned` and keeps the separator
        // it finds, so a window narrowed or restarted by nested work never
        // inspects a byte twice or past the room a window claimed.
        let mut scanned = start;
        let mut separator = None;
        loop {
            let scalar = text[feed..].chars().next().map_or(0, char::len_utf8);
            let room = work.input_room(scalar)?;
            let mut end = text.floor_char_boundary(feed.saturating_add(room).min(text.len()));
            if separator.is_none() && scanned < end {
                separator = bytes[scanned..end]
                    .iter()
                    .position(|&byte| is_separator(byte))
                    .map(|offset| scanned + offset);
                #[cfg(test)]
                tests::SEPARATOR_BYTES.with(|inspected| {
                    inspected.set(inspected.get() + separator.map_or(end, |at| at + 1) - scanned);
                });
                scanned = end;
            }
            let last = match separator {
                Some(at) if at <= end => {
                    end = at;
                    true
                }
                _ => end == text.len(),
            };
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
            // The segmenter has read a whole word before yielding its start,
            // so charge through that word's end before nested work runs.
            let mut charged = feed;
            let mut restart = None;
            for (offset, word) in text[feed..end].split_word_bound_indices() {
                let boundary = feed + offset;
                if boundary > floor && boundary <= settled && boundary > segment {
                    let scanned = boundary + word.len();
                    Self::consume(scanned - charged, work)?;
                    charged = scanned;
                    self.segment(text, segment..boundary, position, out, work)?;
                    segment = boundary;
                    // Nested work spent room this window claimed; scanning
                    // on would pass the bound, so segment the rest again
                    // from the same two characters of context a settled
                    // window keeps before its floor.
                    if end - charged > work.room(WorkUnit::InputBytes) {
                        restart = Some(
                            text[feed..segment]
                                .char_indices()
                                .rev()
                                .filter(|&(_, c)| !is_ignorable(c))
                                .nth(1)
                                .map_or(feed, |(offset, _)| feed + offset),
                        );
                        break;
                    }
                }
            }
            if let Some(context) = restart {
                floor = segment;
                feed = context;
                continue;
            }
            Self::consume(end - charged, work)?;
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
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused,
    /// interruptions from a work check, and any error `out` raises.
    fn segment(
        &mut self,
        text: &str,
        source: Range<usize>,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let word = &text[source.clone()];
        if !wordlike(word, work)? {
            return Ok(());
        }
        self.normalize(word, work)?;
        self.emit(source, position, out, work)
    }

    /// Writes `NFC(fold(NFD(word)))` with U+2019 mapped to `'` into the key.
    ///
    /// Decomposition meters each character before its marks move. Folding
    /// reads metered windows of the decomposition, validating only the
    /// window, and charges each window before its folded text is decomposed
    /// again and composed character by character, so nested work never
    /// spends input room an outer window already claimed. Every buffer a
    /// pass grows, including combining-sequence scratch, is charged first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused,
    /// [`SearchError::Corrupt`] if decomposition produced invalid UTF-8, and
    /// interruptions from a work check.
    fn normalize(&mut self, word: &str, work: &mut TextWork) -> Result<(), SearchError> {
        let Self {
            key,
            decomposed,
            marks,
            blocked,
            fold,
        } = self;
        decomposed.clear();
        marks.clear();
        let mut emit = |c, work: &mut TextWork| push_char(decomposed, c, work);
        marks.decompose(word, work, &mut emit)?;
        marks.release(work, &mut emit)?;
        key.clear();
        blocked.clear();
        let mut composer = Composer::default();
        let mut compose = |c, work: &mut TextWork| composer.push(c, blocked, key, work);
        let mut at = 0;
        while at < decomposed.len() {
            let piece = utf8_window(decomposed, at, work)?;
            let bound = piece
                .len()
                .saturating_mul(FOLD_CAPACITY_PER_BYTE)
                .max(FOLD_MINIMUM_CAPACITY);
            work.grow(fold, bound.saturating_sub(fold.bytes()))?;
            let mapped = CaseMapper::new().fold_string(piece);
            if let Cow::Owned(owned) = &mapped {
                work.observe_capacity(0, owned.capacity(), fold.bytes());
            }
            Self::consume(piece.len(), work)?;
            marks.decompose(&mapped, work, &mut compose)?;
            at += piece.len();
        }
        marks.release(work, &mut compose)?;
        composer.flush(blocked, key, work)
    }

    /// Hands the current key to `out` and advances the position.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] past `u32::MAX` words and any error
    /// `out` raises.
    fn emit(
        &self,
        source: Range<usize>,
        position: &mut u32,
        out: &mut impl Tokens,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        out.token(self.key.as_str(), source, *position, work)?;
        *position = position
            .checked_add(1)
            .ok_or_else(|| SearchError::invalid("a value has more than u32::MAX words"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::ops::Range;
    use std::time::{Duration, Instant};

    use icu_casemap::CaseMapper;
    use icu_properties::CodePointMapData;
    use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
    use tokio_util::sync::CancellationToken;
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;

    use super::{Composer, Marks, Tokenizer, Tokens, is_separator, verify_profile};
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::resources::bounded_memory_pool;
    use crate::vortex::text::error::SearchError;
    use crate::vortex::text::work::{ChargeKind, Charged, ChargedString, TextWork, WorkUnit};

    /// Status C and F mappings of Unicode 17.0.0 `CaseFolding.txt`.
    const CASE_FOLDING: &str = include_str!("casefold-17.0.0.txt");

    /// One analyzed word: key, original byte range and position.
    type Word = (String, Range<usize>, u32);

    thread_local! {
        /// Bytes separator discovery inspected on this thread.
        pub(super) static SEPARATOR_BYTES: Cell<usize> = const { Cell::new(0) };
    }

    /// Collects every analyzed word.
    struct Collect(Vec<Word>);

    impl Tokens for Collect {
        /// Copies the word.
        fn token(
            &mut self,
            key: &str,
            source: Range<usize>,
            position: u32,
            _work: &mut TextWork,
        ) -> Result<(), SearchError> {
            self.0.push((key.to_owned(), source, position));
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
        let categories = CodePointMapData::<GeneralCategory>::new();
        for end in (0..=bytes.len()).filter(|&at| at == bytes.len() || is_separator(bytes[at])) {
            for (offset, segment) in text[start..end].split_word_bound_indices() {
                let wordlike = segment.chars().any(|c| {
                    c.is_ascii_alphanumeric()
                        || GeneralCategoryGroup::Letter.contains(categories.get(c))
                        || categories.get(c) == GeneralCategory::DecimalNumber
                });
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

    /// The borrowed mapper's raw fold of every Unicode 17 C and F source
    /// equals the fixture mapping before any normalization.
    #[test]
    fn raw_folds_match_unicode_17_case_folding() {
        let mapper = CaseMapper::new();
        let table = folding();
        assert_eq!(table.len(), 1585);
        for (source, folded) in &table {
            let mut bytes = [0; 4];
            let raw = mapper.fold_string(source.encode_utf8(&mut bytes));
            assert_eq!(raw, folded.as_str(), "U+{:04X}", u32::from(*source));
        }
    }

    /// Confirms that zero-allocation `fold_char_root` produces the exact same
    /// root-locale C+F fold output as ICU4X `CaseMapper::new().fold_string` for all
    /// 1,585 Unicode 17 case-folding entries, all `FOLD_SENTINELS`, and `'I'`.
    ///
    /// # Panics
    ///
    /// Panics if any character's `fold_char_root` output diverges from the
    /// expected ICU4X full-fold output.
    #[test]
    fn zero_alloc_fold_char_root_matches_icu_full_case_folding() {
        use super::{FOLD_SENTINELS, FoldMatch, fold_char_root};

        let mapper = CaseMapper::new();
        let table = folding();
        for (&source, expected) in &table {
            let mut sink = FoldMatch {
                remaining: expected.as_str(),
                mismatch: false,
            };
            fold_char_root(source, &mut sink);
            assert!(
                !sink.mismatch && sink.remaining.is_empty(),
                "zero-alloc fold mismatch for U+{:04X}",
                u32::from(source)
            );
        }
        for (source, expected) in FOLD_SENTINELS {
            let actual = mapper.fold_string(source);
            assert_eq!(actual, expected);
            let mut sink = FoldMatch {
                remaining: expected,
                mismatch: false,
            };
            for ch in source.chars() {
                fold_char_root(ch, &mut sink);
            }
            assert!(!sink.mismatch && sink.remaining.is_empty());
        }
        let mut sink_i = FoldMatch {
            remaining: "i",
            mismatch: false,
        };
        fold_char_root('I', &mut sink_i);
        assert!(!sink_i.mismatch && sink_i.remaining.is_empty());
    }

    /// Keys of every C and F source equal NFC of the fixture fold of NFD.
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

    /// Tailored separators split words that keep their original ranges.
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

    /// Every window size reproduces whole-string segmentation and keys.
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

    /// Checks every word against one expected key without allocating.
    struct Expect<'e> {
        /// The expected key.
        key: &'e [u8],
        /// Words seen.
        words: usize,
        /// Range of the latest word.
        source: Range<usize>,
    }

    impl Tokens for Expect<'_> {
        /// Compares the word with the expected key and keeps its range.
        fn token(
            &mut self,
            key: &str,
            source: Range<usize>,
            _position: u32,
            _work: &mut TextWork,
        ) -> Result<(), SearchError> {
            assert!(
                key.as_bytes() == self.key,
                "unexpected key of {} bytes",
                key.len()
            );
            self.words += 1;
            self.source = source;
            Ok(())
        }
    }

    /// A non-ASCII word longer than one input window stops at the first
    /// check inside normalization with a typed error and releases its
    /// scratch; a fresh analysis keeps the original range.
    #[test]
    fn long_non_ascii_word_is_interrupted_during_normalization() {
        let word = "É".repeat(40_000);
        assert!(word.len() > WorkUnit::InputBytes.limit());
        for deadline in [false, true] {
            let mut work = TextWork::observed(64 << 20);
            let mut tokenizer = Tokenizer::new(&work);
            if deadline {
                work.expire_after_first_unit_for_test(WorkUnit::InputBytes);
            } else {
                work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
            }
            match tokenizer.normalize(&word, &mut work) {
                Err(SearchError::Deadline { .. }) if deadline => {}
                Err(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected the armed interruption, got {other:?}"),
            }
            let probe = work.observations().expect("probe");
            assert_eq!(probe.injected_after(WorkUnit::InputBytes), Some(2));
            let intervals = probe.intervals_including_exit(WorkUnit::InputBytes);
            assert_eq!(intervals, [WorkUnit::InputBytes.limit(), 0]);
            assert_eq!(probe.unadmitted_growths, 0);
            drop(tokenizer);
            assert_eq!(work.held_bytes(), 0);
        }
        let words = analyze(&word, WorkUnit::InputBytes.limit());
        assert_eq!(words, reference(&word));
        assert_eq!(words[0].1, 0..word.len());
        assert_eq!(words[0].0, "é".repeat(40_000));
    }

    /// A long combining sequence is reordered and composed in charged
    /// scratch: every heap allocation of the analysis is a growth the probe
    /// matched to a live charge.
    #[test]
    fn long_combining_sequence_stays_in_charged_scratch() {
        let word = format!("e{}", "\u{301}\u{323}\u{31b}".repeat(6_000));
        let expected = key(&word);
        let mut work = TextWork::observed(64 << 20);
        let mut tokenizer = Tokenizer::new(&work);
        let mut out = Expect {
            key: expected.as_bytes(),
            words: 0,
            source: 0..0,
        };
        let (result, stats) =
            count_thread_allocation_stats(|| tokenizer.analyze(&word, &mut out, &mut work));
        assert_eq!(result.expect("analysis"), 1);
        assert_eq!((out.words, out.source), (1, 0..word.len()));
        let probe = work.observations().expect("probe");
        assert!(probe.growths > 0);
        assert_eq!(probe.unadmitted_growths, 0);
        assert_eq!(stats.total_calls(), probe.growths);
        drop(tokenizer);
        assert_eq!(work.held_bytes(), 0);
    }

    /// Reordering and flushing a combining sequence several input windows
    /// long checks the work meter as marks leave: no stretch between two
    /// checks emits more than one interval, and the order still matches
    /// `nfd` and `nfc`.
    #[test]
    fn long_combining_sequences_are_checked_while_released() {
        let limit = WorkUnit::InputBytes.limit();
        let text = format!("e{}", "\u{301}\u{323}".repeat(limit));
        let mut work = TextWork::observed(64 << 20);
        let mut marks = Marks::new(&work);
        let (mut polls, mut since, mut emitted) = (0, 0, String::new());
        let mut emit = |c: char, work: &mut TextWork| {
            let now = work.observations().expect("probe").polls;
            if now != polls {
                (polls, since) = (now, 0);
            }
            since += c.len_utf8();
            assert!(since <= limit, "{since} bytes emitted without a check");
            emitted.push(c);
            Ok(())
        };
        marks
            .decompose(&text, &mut work, &mut emit)
            .expect("decomposition");
        marks.release(&mut work, &mut emit).expect("release");
        assert_eq!(emitted, text.nfd().collect::<String>());

        let text = format!("a{}", "\u{301}".repeat(limit));
        let mut composer = Composer::default();
        let mut blocked = Charged::new(&work, ChargeKind::Scratch);
        let mut key = ChargedString::new(&work, ChargeKind::Scratch);
        for c in text.chars() {
            composer
                .push(c, &mut blocked, &mut key, &mut work)
                .expect("composition");
        }
        let before = work.observations().expect("probe").polls;
        composer
            .flush(&mut blocked, &mut key, &mut work)
            .expect("flush");
        assert!(work.observations().expect("probe").polls - before >= 1);
        assert_eq!(key.as_str(), text.nfc().collect::<String>());
    }

    /// Interrupts the analysis of `text` after its first input unit, by
    /// cancellation and by deadline, and requires every interval through
    /// exit to stay within one input bound, the typed error, and released
    /// scratch; a fresh analysis then reproduces the whole-string words.
    fn interrupted_within_one_interval(text: &str) {
        let limit = WorkUnit::InputBytes.limit();
        for deadline in [false, true] {
            let mut work = TextWork::observed(64 << 20);
            let mut tokenizer = Tokenizer::new(&work);
            if deadline {
                work.expire_after_first_unit_for_test(WorkUnit::InputBytes);
            } else {
                work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
            }
            let mut words = Collect(Vec::new());
            match tokenizer.analyze(text, &mut words, &mut work) {
                Err(SearchError::Deadline { .. }) if deadline => {}
                Err(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected the armed interruption, got {other:?}"),
            }
            let probe = work.observations().expect("probe");
            assert!(probe.injected_after(WorkUnit::InputBytes).is_some());
            let intervals = probe.intervals_including_exit(WorkUnit::InputBytes);
            let widest = intervals.iter().max().copied().unwrap_or(0);
            assert!(widest <= limit, "{widest} input bytes between checks");
            assert_eq!(
                intervals.iter().sum::<usize>(),
                probe.completed_units(WorkUnit::InputBytes)
            );
            assert_eq!(probe.unadmitted_growths, 0);
            drop(tokenizer);
            assert_eq!(work.held_bytes(), 0);
        }
        assert_eq!(analyze(text, WorkUnit::InputBytes.limit()), reference(text));
    }

    /// Releasing each pending combining mark while a decomposition window
    /// is open spends the same input room as the window: twenty thousand
    /// decomposable capitals still check within one bound.
    #[test]
    fn nested_mark_release_stays_within_one_interval() {
        interrupted_within_one_interval(&"É".repeat(20_000));
    }

    /// Normalizing each segmented word while a segmentation window is open
    /// spends the same input room as the window: 4,600 ideographs, each its
    /// own word, still check within one bound.
    #[test]
    fn nested_word_processing_stays_within_one_interval() {
        interrupted_within_one_interval(&"中".repeat(4_600));
    }

    /// Segmentation scans a whole word before yielding its start, so the
    /// scanned word is charged before the previous word is normalized: a
    /// 4,000-katakana word followed by a 53,000-letter word still checks
    /// within one bound.
    #[test]
    fn scanned_word_is_charged_before_nested_processing() {
        struct Polls(Vec<usize>);

        impl Tokens for Polls {
            /// Records the checks run before each word arrives.
            fn token(
                &mut self,
                _key: &str,
                _source: Range<usize>,
                _position: u32,
                work: &mut TextWork,
            ) -> Result<(), SearchError> {
                self.0.push(work.observations().expect("probe").polls);
                Ok(())
            }
        }

        let text = format!("{}{}", "カ".repeat(4_000), "a".repeat(53_000));
        let mut work = TextWork::observed(64 << 20);
        let mut tokenizer = Tokenizer::new(&work);
        let mut polls = Polls(Vec::new());
        tokenizer
            .analyze(&text, &mut polls, &mut work)
            .expect("analysis");
        assert_eq!(polls.0.len(), 2);
        assert!(
            polls.0[0] >= 1,
            "the 65,000 scanned bytes and the first word's normalization ran without a check"
        );
        drop(tokenizer);
        assert_eq!(work.held_bytes(), 0);
        interrupted_within_one_interval(&text);
    }

    /// Normalizing a word spends room the open segmentation window claimed,
    /// so the rest of the run is segmented again within what remains: a
    /// 1,000-katakana word, an ideograph and a 62,000-letter word analyze at
    /// most one input bound before the first check observes cancellation or
    /// the deadline.
    #[test]
    fn nested_processing_narrows_the_open_segmentation_window() {
        let limit = WorkUnit::InputBytes.limit();
        let text = format!("{}中{}", "カ".repeat(1_000), "a".repeat(62_000));
        for deadline in [false, true] {
            let cancel = CancellationToken::new();
            let expiry = if deadline {
                Instant::now()
            } else {
                cancel.cancel();
                Instant::now() + Duration::from_secs(3600)
            };
            let mut work = TextWork::new(bounded_memory_pool(64 << 20), 64 << 20, cancel, expiry)
                .with_observations();
            let mut tokenizer = Tokenizer::new(&work);
            let mut words = Collect(Vec::new());
            match tokenizer.analyze(&text, &mut words, &mut work) {
                Err(SearchError::Deadline { .. }) if deadline => {}
                Err(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected the first check to interrupt, got {other:?}"),
            }
            let probe = work.observations().expect("probe");
            assert_eq!(probe.polls, 1);
            assert!(
                probe.analyzed_bytes <= limit,
                "{} input bytes analyzed before the first check",
                probe.analyzed_bytes
            );
            drop(tokenizer);
            assert_eq!(work.held_bytes(), 0);
        }
        assert_eq!(analyze(&text, limit), reference(&text));
        interrupted_within_one_interval(&text);
    }

    /// Separator discovery resumes where it stopped when nested work
    /// narrows the open window, so 25,000 ideographs, each its own word and
    /// none followed by a separator, inspect at most one input bound before
    /// the first check observes cancellation or the deadline.
    #[test]
    fn narrowed_window_never_rescans_for_a_separator() {
        let limit = WorkUnit::InputBytes.limit();
        let text = "中".repeat(25_000);
        for deadline in [false, true] {
            let cancel = CancellationToken::new();
            let expiry = if deadline {
                Instant::now()
            } else {
                cancel.cancel();
                Instant::now() + Duration::from_secs(3600)
            };
            let mut work = TextWork::new(bounded_memory_pool(64 << 20), 64 << 20, cancel, expiry)
                .with_observations();
            let mut tokenizer = Tokenizer::new(&work);
            let mut words = Collect(Vec::new());
            SEPARATOR_BYTES.set(0);
            match tokenizer.analyze(&text, &mut words, &mut work) {
                Err(SearchError::Deadline { .. }) if deadline => {}
                Err(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected the first check to interrupt, got {other:?}"),
            }
            let inspected = SEPARATOR_BYTES.get();
            assert!(
                inspected <= limit,
                "{inspected} bytes inspected for a separator before the first check"
            );
            let probe = work.observations().expect("probe");
            assert_eq!(probe.polls, 1);
            assert!(probe.analyzed_bytes <= limit);
            drop(tokenizer);
            assert_eq!(work.held_bytes(), 0);
        }
        assert_eq!(analyze(&text, limit), reference(&text));
        assert_eq!(analyze(&text, 7), reference(&text));
        interrupted_within_one_interval(&text);
    }

    /// Standalone combining marks and nondecimal numbers produce no tokens,
    /// while attached combining marks on letters and non-ASCII decimal digits
    /// remain eligible across both exact evaluation and postings.
    #[test]
    fn standalone_marks_and_nondecimal_numbers_are_excluded() {
        use std::sync::Arc;

        use arrow::array::{ArrayRef, StringArray};
        use arrow::record_batch::RecordBatch;

        use crate::vortex::text::{BatchText, FieldStats, Predicate};

        assert!(analyze("\u{0345}", WorkUnit::InputBytes.limit()).is_empty());
        assert!(analyze("\u{00B2}", WorkUnit::InputBytes.limit()).is_empty());

        let attached = analyze("α\u{0345}", WorkUnit::InputBytes.limit());
        assert_eq!(attached, [("αι".to_owned(), 0.."α\u{0345}".len(), 0)]);

        let digits = analyze("٠١٢", WorkUnit::InputBytes.limit());
        assert_eq!(digits, [("٠١٢".to_owned(), 0.."٠١٢".len(), 0)]);

        let values = [
            Some("\u{0345}"),
            Some("α\u{0345}"),
            Some("\u{00B2}"),
            Some("٠١٢"),
            Some("α\u{0345} \u{0345} \u{00B2}"),
        ];
        let column: ArrayRef = Arc::new(StringArray::from(values.to_vec()));
        let batch = RecordBatch::try_from_iter([("detail", column)]).expect("one column");
        let mut work = TextWork::bounded(1 << 20);
        let postings = BatchText::bind(&batch, "detail", Predicate::Token("αι"), &mut work)
            .expect("bind")
            .build(&mut work)
            .expect("build");
        assert_eq!(postings.length(0), 0);
        assert_eq!(postings.length(1), 1);
        assert_eq!(postings.length(2), 0);
        assert_eq!(postings.length(3), 1);
        assert_eq!(postings.length(4), 1);

        let stats = FieldStats::try_new(3, 3, &[("αι", 2), ("٠١٢", 1)]).expect("stats");
        for (predicate, expected_truth, expected_pos_row) in [
            (
                Predicate::Token("ι"),
                [
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(false),
                ],
                None,
            ),
            (
                Predicate::Token("αι"),
                [
                    Some(false),
                    Some(true),
                    Some(false),
                    Some(false),
                    Some(true),
                ],
                Some(1),
            ),
            (
                Predicate::Token("٠١٢"),
                [
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(true),
                    Some(false),
                ],
                Some(3),
            ),
            (
                Predicate::Like("%"),
                [Some(false), Some(true), Some(false), Some(true), Some(true)],
                Some(1),
            ),
        ] {
            let query = BatchText::bind(&batch, "detail", predicate, &mut work).expect("bind");
            let exact = query.exact(Some(&stats), &mut work).expect("exact");
            let indexed = query
                .indexed(&postings, Some(&stats), &mut work)
                .expect("indexed");
            assert_eq!(exact.truth(), expected_truth);
            assert_eq!(indexed.truth(), expected_truth);
            assert_eq!(exact.scores(), indexed.scores());
            if let Some(row) = expected_pos_row {
                assert_eq!(exact.positions(row), &[0]);
                assert_eq!(indexed.positions(row), &[0]);
            }
        }
        // Row 4 has one eligible word ("α\u{0345}"), so its score must equal row 1's (L = 1).
        let query =
            BatchText::bind(&batch, "detail", Predicate::Token("αι"), &mut work).expect("bind");
        let exact = query.exact(Some(&stats), &mut work).expect("exact");
        let indexed = query
            .indexed(&postings, Some(&stats), &mut work)
            .expect("indexed");
        let exact_scores = exact.scores().expect("exact scores");
        let indexed_scores = indexed.scores().expect("indexed scores");
        assert_eq!(exact_scores[1], exact_scores[4]);
        assert_eq!(indexed_scores[1], indexed_scores[4]);
    }
}
