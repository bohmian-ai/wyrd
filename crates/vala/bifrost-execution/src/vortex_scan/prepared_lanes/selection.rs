//! Granule selection, fitted gather-vs-whole cost evaluation, and late-lane
//! materialization tracking for 1,024-row prepared scan lanes.

use super::GRANULE_ROWS;

/// Rows sampled before deciding whether a granule is selective (`1,024`).
pub(crate) const SAMPLE_ROWS: usize = 1_024;

/// Maximum surviving fraction denominator (`1 / 8`).
pub(crate) const SELECT_DIV: usize = 8;

/// Rows per FastLanes / prepared frame (`1,024`).
pub(crate) const FRAME_VALUES: usize = 1_024;

/// Number of `u64` words in a granule validity/done bitset (`8,192 / 64 = 128`).
pub(crate) const VALIDITY_WORDS: usize = GRANULE_ROWS / 64;

/// Fitted per-invocation overhead (relative ns units) for sparse gather calls.
const GATHER_CALL_COST: f64 = 25.0;
/// Fitted per-row gather cost for power-of-two `ByteFor` widths (`1, 2, 4, 8`).
const GATHER_BYTE_FOR_ROW_COST: f64 = 0.82;
/// Fitted per-row gather cost for non-power-of-two masked `ByteFor` widths.
const GATHER_BYTE_FOR_MASKED_ROW_COST: f64 = 1.03;
/// Fitted per-row gather cost for `Verbatim`, `Ffor`, `DeltaFor`, and `Other`.
const GATHER_SEL_ROW_COST: f64 = 1.42;
/// Fitted per-frame decode overhead for unpacking an `FFOR` 1,024-row frame.
const GATHER_FFOR_FRAME_COST: f64 = 370.0;
/// Fitted per-frame decode overhead for unpacking a `DeltaFor` 1,024-row frame.
const GATHER_DELTA_FOR_FRAME_COST: f64 = 631.0;

/// Fitted per-byte whole-granule scan cost for power-of-two `ByteFor` lanes.
const WHOLE_BYTE_FOR_BYTE_COST: f64 = 0.0150;
/// Fitted per-row whole-granule scan cost for masked `ByteFor` lanes.
const WHOLE_BYTE_FOR_MASKED_ROW_COST: f64 = 0.275;
/// Fitted per-byte whole-granule scan cost for uncompressed `Verbatim` lanes.
const WHOLE_VERBATIM_BYTE_COST: f64 = 0.0129;
/// Fitted per-row whole-granule decode cost for `FFOR` streams.
const WHOLE_FFOR_ROW_COST: f64 = 0.418;
/// Fitted per-row whole-granule decode cost for `DeltaFor` streams.
const WHOLE_DELTA_FOR_ROW_COST: f64 = 0.690;

/// Distinguishes unselective full-granule evaluation from a selective subset.
///
/// An empty selection (`Selected(&[])`) is distinct from `All`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowSelection<'a> {
    /// No selective subset was admitted; consume every row in the granule.
    All,
    /// Only the listed ascending granule-local row positions survived.
    Selected(&'a [u32]),
}

/// Fitted physical stream representation for gather-vs-whole cost decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FittedCodecKind {
    /// `ByteFor` encoding at physical `lane_bytes` (2, 4, or 8) and `delta` width (1..=8).
    ByteFor { delta: u8, lane_bytes: u8 },
    /// Uncompressed verbatim stream at physical `lane_bytes`.
    Verbatim { lane_bytes: u8 },
    /// Interleaved FastLanes frame bit-packed stream (`FFOR`).
    Ffor,
    /// Delta-encoded frame stream (`DeltaFor`).
    DeltaFor,
    /// Unmeasured representation using the `survivors * 8 <= rows` fallback.
    Other,
}

impl FittedCodecKind {
    /// Returns the estimated gather cost for `calls` gather invocations,
    /// `frames` touched frames, and `survivors` rows.
    #[must_use]
    pub(crate) fn gather_cost(self, calls: u64, frames: u64, survivors: u64) -> f64 {
        let (row_cost, frame_cost) = match self {
            Self::ByteFor {
                delta: 1 | 2 | 4 | 8,
                ..
            } => (GATHER_BYTE_FOR_ROW_COST, 0.0),
            Self::ByteFor { .. } => (GATHER_BYTE_FOR_MASKED_ROW_COST, 0.0),
            Self::Verbatim { .. } | Self::Other => (GATHER_SEL_ROW_COST, 0.0),
            Self::Ffor => (GATHER_SEL_ROW_COST, GATHER_FFOR_FRAME_COST),
            Self::DeltaFor => (GATHER_SEL_ROW_COST, GATHER_DELTA_FOR_FRAME_COST),
        };
        (calls as f64) * GATHER_CALL_COST
            + (frames as f64) * frame_cost
            + (survivors as f64) * row_cost
    }

    /// Returns the estimated whole-decode cost for `rows` rows.
    #[must_use]
    pub(crate) fn whole_cost(self, rows: u64) -> f64 {
        let per_row = match self {
            Self::ByteFor {
                delta: 1 | 2 | 4 | 8,
                lane_bytes,
            } => WHOLE_BYTE_FOR_BYTE_COST * f64::from(lane_bytes),
            Self::ByteFor { .. } => WHOLE_BYTE_FOR_MASKED_ROW_COST,
            Self::Verbatim { lane_bytes } => WHOLE_VERBATIM_BYTE_COST * f64::from(lane_bytes),
            Self::Ffor => WHOLE_FFOR_ROW_COST,
            Self::DeltaFor => WHOLE_DELTA_FOR_ROW_COST,
            Self::Other => return 0.0,
        };
        (rows as f64) * per_row
    }
}

/// Estimates touched 1,024-row frames for a non-empty ascending `selection`.
#[inline]
#[must_use]
pub(crate) fn estimate_touched_frames(selection: &[u32]) -> u64 {
    let Some(&first) = selection.first() else {
        return 0;
    };
    let last = *selection.last().unwrap_or(&first);
    let span_frames = u64::from(last / 1_024 - first / 1_024) + 1;
    span_frames.min(selection.len() as u64)
}

/// Returns `true` when gathering `survivors` rows across `frames` frames is
/// strictly cheaper than whole-decoding `rows` rows (equality takes whole).
///
/// Zero survivors and unmeasured representations fall back to the selective
/// decode bar (`survivors * SELECT_DIV <= rows`).
#[must_use]
pub(crate) fn gather_pays(codec: FittedCodecKind, rows: u64, survivors: u64, frames: u64) -> bool {
    if survivors == 0 || matches!(codec, FittedCodecKind::Other) {
        return survivors.saturating_mul(SELECT_DIV as u64) <= rows;
    }
    if rows == 0 {
        return false;
    }
    codec.gather_cost(1, frames, survivors) < codec.whole_cost(rows)
}

/// Pre-allocated reusable selection buffers owned outside tile/granule loops.
pub(crate) struct PreparedSelectionScratch {
    /// Granule-local surviving bitmask (`VALIDITY_WORDS` words).
    pub(crate) mask: [u64; VALIDITY_WORDS],
    /// Ascending surviving row positions (`capacity >= GRANULE_ROWS`).
    pub(crate) selected: Vec<u32>,
    /// Whether the selection is exact over all active predicates.
    pub(crate) exact: bool,
}

impl Default for PreparedSelectionScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl PreparedSelectionScratch {
    /// Allocates reusable granule selection scratch once outside tile loops.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            mask: [0_u64; VALIDITY_WORDS],
            selected: Vec::with_capacity(GRANULE_ROWS),
            exact: false,
        }
    }

    /// Returns conservative heap bytes retained by this selection scratch.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.selected.capacity().saturating_mul(size_of::<u32>())
    }

    /// Evaluates `pred` across `rows <= GRANULE_ROWS`, applying the 1,024-row
    /// `<= 1/8` sample gate and full-granule `<= 1/8` gate with zero heap
    /// allocations.
    pub(crate) fn evaluate_granule(
        &mut self,
        rows: usize,
        exact_predicates: bool,
        pred: impl Fn(usize) -> bool,
    ) -> RowSelection<'_> {
        let clamped_rows = rows.min(GRANULE_ROWS);
        self.selected.clear();
        self.exact = false;
        if clamped_rows == 0 {
            return RowSelection::Selected(&self.selected);
        }
        let words = clamped_rows.div_ceil(64);
        self.mask[..words].fill(0);

        let sample_rows = clamped_rows.min(SAMPLE_ROWS);
        let sample_kept = self.eval_range(0, sample_rows, &pred);
        if sample_kept.saturating_mul(SELECT_DIV) > sample_rows {
            return RowSelection::All;
        }
        let total_kept = if sample_rows < clamped_rows {
            sample_kept + self.eval_range(sample_rows, clamped_rows, &pred)
        } else {
            sample_kept
        };
        if total_kept.saturating_mul(SELECT_DIV) > clamped_rows {
            return RowSelection::All;
        }

        for (word_idx, &word) in self.mask[..words].iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let row = word_idx * 64 + bit;
                if let Ok(row_u32) = u32::try_from(row) {
                    self.selected.push(row_u32);
                }
                bits &= bits - 1;
            }
        }
        self.exact = exact_predicates;
        RowSelection::Selected(&self.selected)
    }

    /// Evaluates `pred` over `start..end` and records surviving bits in `mask`.
    fn eval_range(&mut self, start: usize, end: usize, pred: &impl Fn(usize) -> bool) -> usize {
        let mut kept = 0_usize;
        for row in start..end {
            if pred(row) {
                self.mask[row / 64] |= 1_u64 << (row % 64);
                kept += 1;
            }
        }
        kept
    }
}

/// Disposition of a late-materialization fill request on a granule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LateFillAction {
    /// All requested rows were already decoded (or out of bounds); no decode needed.
    AlreadyFilled,
    /// Decode only the newly needed positions listed in `needed`.
    DecodeSparse,
    /// Crossover threshold reached; decode the granule whole once and cache it.
    ConvertToWhole,
}

/// Per-granule late-materialization tracker preventing duplicate decodes and
/// converting sparse fills to whole-granule decodes once cumulative gather
/// cost meets whole-granule decode cost.
#[derive(Clone, Debug)]
pub(crate) struct LateLaneState {
    /// Cumulative newly requested positions.
    pub(crate) requested: u32,
    /// Furthest requested local row position + 1.
    pub(crate) reach: u32,
    /// Cumulative gather calls that unpacked at least one new frame.
    pub(crate) calls: u32,
    /// Cumulative newly unpacked 1,024-row frames.
    pub(crate) frames: u32,
    /// Per-row completion bitmask (`VALIDITY_WORDS` words).
    pub(crate) done: [u64; VALIDITY_WORDS],
    /// Whether this granule has converted to whole-granule decode or retired
    /// after decoding every row.
    pub(crate) whole_converted: bool,
    /// Cumulative freshly decoded rows in `0..granule_rows`.
    pub(crate) decoded_rows: usize,
    /// Reusable scratch holding newly needed positions for sparse fills.
    needed: Vec<u32>,
}

impl Default for LateLaneState {
    fn default() -> Self {
        Self::new()
    }
}

impl LateLaneState {
    /// Creates a fresh zeroed [`LateLaneState`] with pre-allocated sparse scratch.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            requested: 0,
            reach: 0,
            calls: 0,
            frames: 0,
            done: [0_u64; VALIDITY_WORDS],
            whole_converted: false,
            decoded_rows: 0,
            needed: Vec::with_capacity(GRANULE_ROWS),
        }
    }

    /// Resets this state for a new granule while retaining `needed` capacity.
    pub(crate) fn reset(&mut self) {
        self.requested = 0;
        self.reach = 0;
        self.calls = 0;
        self.frames = 0;
        self.done.fill(0);
        self.whole_converted = false;
        self.decoded_rows = 0;
        self.needed.clear();
    }

    /// Returns the newly needed local row positions populated by the last
    /// [`Self::plan_fill`] call returning [`LateFillAction::DecodeSparse`].
    #[must_use]
    pub(crate) fn needed_positions(&self) -> &[u32] {
        &self.needed
    }

    /// Plans a late fill for `positions` inside a granule of `granule_rows`
    /// encoded with `codec`, updating `done` and deciding sparse vs whole decode.
    ///
    /// An empty `positions` slice requests whole-granule decoding unless this
    /// granule has already converted to whole decode. Repeated requests touching
    /// already-decoded frames still accumulate demand and reach before deciding
    /// whole conversion, while decode call count increments only when at least
    /// one fresh frame is unpacked.
    pub(crate) fn plan_fill(
        &mut self,
        positions: &[u32],
        granule_rows: usize,
        codec: FittedCodecKind,
    ) -> LateFillAction {
        if self.whole_converted {
            self.needed.clear();
            return LateFillAction::AlreadyFilled;
        }
        let clamped_rows = granule_rows.min(GRANULE_ROWS);
        if clamped_rows == 0 {
            self.whole_converted = true;
            self.needed.clear();
            return LateFillAction::AlreadyFilled;
        }
        if positions.is_empty() {
            self.mark_all_done(clamped_rows);
            self.decoded_rows = clamped_rows;
            self.whole_converted = true;
            self.needed.clear();
            return LateFillAction::ConvertToWhole;
        }
        let mut need_words = [0_u64; VALIDITY_WORDS];
        let mut lo_word = VALIDITY_WORDS;
        let mut hi_word = 0_usize;
        let mut asked = 0_u32;
        for &pos in positions {
            let idx = pos as usize;
            if idx < clamped_rows {
                let w = idx / 64;
                need_words[w] |= 1_u64 << (idx % 64);
                lo_word = lo_word.min(w);
                hi_word = hi_word.max(w);
                asked = asked.saturating_add(1);
            }
        }
        if asked == 0 {
            self.needed.clear();
            return LateFillAction::AlreadyFilled;
        }

        let frames_per_word = FRAME_VALUES / 64;
        let mut new_frames = 0_u32;
        for f in (lo_word / frames_per_word)..=(hi_word / frames_per_word) {
            let f_start = f * frames_per_word;
            let f_end = ((f + 1) * frames_per_word).min(VALIDITY_WORDS);
            if (f_start..f_end).any(|w| (need_words[w] & !self.done[w]) != 0) {
                new_frames = new_frames.saturating_add(1);
            }
        }

        let top_bit = 64 - need_words[hi_word].leading_zeros() as usize;
        let call_reach = u32::try_from(hi_word * 64 + top_bit).unwrap_or(u32::MAX);
        self.requested = self.requested.saturating_add(asked);
        self.reach = self.reach.max(call_reach);
        if new_frames != 0 {
            self.calls = self.calls.saturating_add(1);
        }
        self.frames = self.frames.saturating_add(new_frames);

        if self.should_convert_to_whole(clamped_rows, codec) {
            self.mark_all_done(clamped_rows);
            self.decoded_rows = clamped_rows;
            self.whole_converted = true;
            self.needed.clear();
            return LateFillAction::ConvertToWhole;
        }
        if new_frames == 0 {
            self.needed.clear();
            return LateFillAction::AlreadyFilled;
        }

        if matches!(codec, FittedCodecKind::DeltaFor) {
            for f in (lo_word / frames_per_word)..=(hi_word / frames_per_word) {
                let f_start = f * frames_per_word;
                let f_end = ((f + 1) * frames_per_word).min(VALIDITY_WORDS);
                if need_words[f_start..f_end].iter().any(|&w| w != 0) {
                    need_words[f_start..f_end].fill(u64::MAX);
                }
            }
            lo_word = (lo_word / frames_per_word) * frames_per_word;
            hi_word = ((hi_word / frames_per_word + 1) * frames_per_word)
                .min(VALIDITY_WORDS)
                .saturating_sub(1);
        }

        self.collect_needed(lo_word, hi_word, clamped_rows, &need_words);
        self.decoded_rows = self.decoded_rows.saturating_add(self.needed.len());
        if self.decoded_rows >= clamped_rows {
            self.whole_converted = true;
        }
        if self.needed.is_empty() {
            LateFillAction::AlreadyFilled
        } else {
            LateFillAction::DecodeSparse
        }
    }

    /// Returns `true` when cumulative sparse fills reach `SAMPLE_ROWS` and
    /// their gather cost equals or exceeds whole-granule decode cost.
    fn should_convert_to_whole(&self, granule_rows: usize, codec: FittedCodecKind) -> bool {
        let span = self.reach as usize;
        if span < SAMPLE_ROWS {
            return false;
        }
        match codec {
            FittedCodecKind::Other => (self.requested as usize).saturating_mul(SELECT_DIV) > span,
            FittedCodecKind::Ffor | FittedCodecKind::DeltaFor => {
                let whole_rows = span.next_multiple_of(FRAME_VALUES).min(granule_rows) as u64;
                codec.gather_cost(
                    u64::from(self.calls),
                    u64::from(self.frames),
                    u64::from(self.requested),
                ) >= codec.whole_cost(whole_rows)
            }
            _ => {
                codec.gather_cost(
                    u64::from(self.calls),
                    u64::from(self.frames),
                    u64::from(self.requested),
                ) >= codec.whole_cost(span as u64)
            }
        }
    }

    /// Marks every valid row in `0..granule_rows` as done.
    fn mark_all_done(&mut self, granule_rows: usize) {
        for (w, slot) in self.done.iter_mut().enumerate() {
            let rem = granule_rows.saturating_sub(w * 64);
            *slot = match rem {
                0 => 0,
                r if r >= 64 => u64::MAX,
                r => (1_u64 << r) - 1,
            };
        }
    }

    /// Populates `self.needed` from `need_words & !done` across `lo_word..=hi_word`.
    fn collect_needed(
        &mut self,
        lo_word: usize,
        hi_word: usize,
        granule_rows: usize,
        need_words: &[u64; VALIDITY_WORDS],
    ) {
        self.needed.clear();
        for (w, &raw) in need_words
            .iter()
            .enumerate()
            .take(hi_word + 1)
            .skip(lo_word)
        {
            let rem = granule_rows.saturating_sub(w * 64);
            let live = match rem {
                0 => 0,
                r if r >= 64 => u64::MAX,
                r => (1_u64 << r) - 1,
            };
            let fresh = raw & live & !self.done[w];
            self.done[w] |= fresh;
            let mut bits = fresh;
            while bits != 0 {
                let r = w * 64 + bits.trailing_zeros() as usize;
                if let Ok(r_u32) = u32::try_from(r) {
                    self.needed.push(r_u32);
                }
                bits &= bits - 1;
            }
        }
    }
}
