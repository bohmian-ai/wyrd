//! In-memory positional postings for one whole text field.
//!
//! The index is built from every value of the selected field in supplied
//! order, independent of any query. Its dictionary holds each distinct key
//! once in byte order. Each term's postings list the rows containing it, the
//! first row absolute and later rows as positive deltas; each posting entry
//! owns that row's ascending positions and their original byte ranges.
//! Readers validate every decoded row and position against the stored row
//! count and lengths and report [`SearchError::Corrupt`] on any violation.

use std::ops::Range;

use super::analyzer::{Tokenizer, Tokens};
use super::answer::Hit;
use super::column::TextColumn;
use super::error::{SearchError, coordinate};
use super::query::Span;
use super::work::{ChargeKind, Charged, TextWork, WorkUnit};

/// Posting entries decoded per block.
pub(super) const BLOCK: usize = 128;

/// One analyzed word awaiting dictionary order during a build.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Key bytes in the build's key arena.
    key: Span,
    /// Row of the word.
    row: u32,
    /// The word.
    hit: Hit,
}

/// Collects one row's words during a build.
struct Collector<'b> {
    /// Words of the field so far.
    entries: &'b mut Charged<Entry>,
    /// Their key bytes.
    keys: &'b mut Charged<u8>,
    /// Current row.
    row: u32,
}

impl Tokens for Collector<'_> {
    /// Appends one word and its key.
    fn token(
        &mut self,
        key: &[u8],
        source: Range<usize>,
        position: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let start = coordinate(self.keys.len(), "index key bytes")?;
        self.keys.extend_from_slice(key, work)?;
        let end = coordinate(self.keys.len(), "index key bytes")?;
        self.entries.push(
            Entry {
                key: Span { start, end },
                row: self.row,
                hit: Hit {
                    position,
                    start: coordinate(source.start, "source offsets")?,
                    end: coordinate(source.end, "source offsets")?,
                },
            },
            work,
        )
    }
}

/// Positional postings of one field; every buffer is an output reservation.
#[derive(Debug)]
pub struct Postings {
    /// Rows indexed.
    rows: u32,
    /// Distinct keys concatenated in byte order.
    dictionary: Charged<u8>,
    /// End offset of each term's key in `dictionary`.
    term_ends: Charged<u32>,
    /// Per-term offsets into `deltas`; one more than terms.
    term_entries: Charged<u32>,
    /// Row of each posting entry: absolute first per term, then deltas.
    deltas: Charged<u32>,
    /// Per-entry offsets into `positions`; one more than entries.
    entry_positions: Charged<u32>,
    /// Ascending word positions per entry.
    positions: Charged<u32>,
    /// Original byte range of each position.
    sources: Charged<[u32; 2]>,
    /// Exact token count per row.
    lengths: Charged<u32>,
    /// Whether each row is null.
    nulls: Charged<bool>,
}

impl Postings {
    /// Indexes every value of `column`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch or output is refused,
    /// [`SearchError::Invalid`] when a coordinate exceeds `u32`, and
    /// interruptions observed during analysis.
    pub(super) fn build(column: TextColumn<'_>, work: &mut TextWork) -> Result<Self, SearchError> {
        work.check()?;
        let rows = column.len();
        let mut lengths = Charged::with_capacity(rows, work, ChargeKind::Output)?;
        let mut nulls = Charged::with_capacity(rows, work, ChargeKind::Output)?;
        let mut entries = Charged::new(work, ChargeKind::Scratch);
        let mut keys = Charged::new(work, ChargeKind::Scratch);
        let mut tokenizer = Tokenizer::new(work);
        for row in 0..rows {
            let Some(text) = column.value(row) else {
                lengths.push(0, work)?;
                nulls.push(true, work)?;
                continue;
            };
            work.record(|probe| &mut probe.body_decodes, 1);
            work.record(|probe| &mut probe.analyzed_rows, 1);
            let mut collector = Collector {
                entries: &mut entries,
                keys: &mut keys,
                row: coordinate(row, "rows")?,
            };
            let length = tokenizer.analyze(text, &mut collector, work)?;
            lengths.push(length, work)?;
            nulls.push(false, work)?;
        }
        drop(tokenizer);
        entries.sort_unstable_by(|a, b| {
            a.key
                .of(&keys)
                .cmp(b.key.of(&keys))
                .then(a.row.cmp(&b.row))
                .then(a.hit.position.cmp(&b.hit.position))
        });
        let (mut terms, mut postings, mut bytes) = (0, 0, 0);
        for (index, entry) in entries.iter().enumerate() {
            let previous = index.checked_sub(1).map(|before| entries[before]);
            let new_term =
                previous.is_none_or(|before| before.key.of(&keys) != entry.key.of(&keys));
            if new_term {
                terms += 1;
                bytes += entry.key.range().len();
            }
            if new_term || previous.is_some_and(|before| before.row != entry.row) {
                postings += 1;
            }
        }
        let mut index = Self {
            rows: coordinate(rows, "rows")?,
            dictionary: Charged::with_capacity(bytes, work, ChargeKind::Output)?,
            term_ends: Charged::with_capacity(terms, work, ChargeKind::Output)?,
            term_entries: Charged::with_capacity(terms + 1, work, ChargeKind::Output)?,
            deltas: Charged::with_capacity(postings, work, ChargeKind::Output)?,
            entry_positions: Charged::with_capacity(postings + 1, work, ChargeKind::Output)?,
            positions: Charged::with_capacity(entries.len(), work, ChargeKind::Output)?,
            sources: Charged::with_capacity(entries.len(), work, ChargeKind::Output)?,
            lengths,
            nulls,
        };
        index.term_entries.push(0, work)?;
        index.entry_positions.push(0, work)?;
        let mut first_row: Option<u32> = None;
        for (at, entry) in entries.iter().enumerate() {
            let previous = at.checked_sub(1).map(|before| entries[before]);
            let new_term =
                previous.is_none_or(|before| before.key.of(&keys) != entry.key.of(&keys));
            let new_entry = new_term || previous.is_some_and(|before| before.row != entry.row);
            if previous.is_some() && new_entry {
                index.close_entry(work)?;
            }
            if previous.is_some() && new_term {
                index.close_term(work)?;
            }
            if new_term {
                index
                    .dictionary
                    .extend_from_slice(entry.key.of(&keys), work)?;
                let end = coordinate(index.dictionary.len(), "dictionary bytes")?;
                index.term_ends.push(end, work)?;
                first_row = None;
            }
            if new_entry {
                let delta = first_row.map_or(entry.row, |row| entry.row - row);
                index.deltas.push(delta, work)?;
                first_row = Some(entry.row);
            }
            index.positions.push(entry.hit.position, work)?;
            index.sources.push([entry.hit.start, entry.hit.end], work)?;
        }
        if !entries.is_empty() {
            index.close_entry(work)?;
            index.close_term(work)?;
        }
        Ok(index)
    }

    /// Closes the current posting entry.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when the position count exceeds
    /// `u32::MAX` and [`SearchError::Resource`] when the offset's growth is
    /// refused.
    fn close_entry(&mut self, work: &mut TextWork) -> Result<(), SearchError> {
        let end = coordinate(self.positions.len(), "positions")?;
        self.entry_positions.push(end, work)
    }

    /// Closes the current term after its last entry was closed.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when the posting count exceeds
    /// `u32::MAX` and [`SearchError::Resource`] when the offset's growth is
    /// refused.
    fn close_term(&mut self, work: &mut TextWork) -> Result<(), SearchError> {
        let end = coordinate(self.deltas.len(), "postings")?;
        self.term_entries.push(end, work)
    }

    /// Returns the number of indexed rows.
    pub(super) const fn rows(&self) -> u32 {
        self.rows
    }

    /// Returns the number of dictionary terms.
    pub(super) fn term_count(&self) -> usize {
        self.term_ends.len()
    }

    /// Returns the key of dictionary term `id`.
    pub(super) fn term_key(&self, id: u32) -> &[u8] {
        self.key_at(id as usize)
    }

    /// Returns the key of the dictionary term at index `id`.
    fn key_at(&self, id: usize) -> &[u8] {
        let start = if id == 0 {
            0
        } else {
            self.term_ends[id - 1] as usize
        };
        &self.dictionary[start..self.term_ends[id] as usize]
    }

    /// Finds the dictionary id of `key`.
    pub(super) fn find(&self, key: &[u8]) -> Option<u32> {
        let mut low = 0;
        let mut high = self.term_count();
        while low < high {
            let middle = low + (high - low) / 2;
            match self.key_at(middle).cmp(key) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return u32::try_from(middle).ok(),
            }
        }
        None
    }

    /// Returns the dictionary id range of keys starting with `prefix`.
    pub(super) fn prefix_range(&self, prefix: &[u8]) -> Range<usize> {
        let ids = |below: &dyn Fn(&[u8]) -> bool| {
            let (mut low, mut high) = (0, self.term_count());
            while low < high {
                let middle = low + (high - low) / 2;
                if below(self.key_at(middle)) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            low
        };
        let start = ids(&|key| key < prefix);
        let end = ids(&|key| key < prefix || key.starts_with(prefix));
        start..end
    }

    /// Returns whether `row` is null.
    pub(super) fn is_null(&self, row: usize) -> bool {
        self.nulls[row]
    }

    /// Returns the token count of `row`.
    pub(super) fn length(&self, row: usize) -> u32 {
        self.lengths[row]
    }

    /// Returns the validated position index range of posting `entry`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when the stored offsets are out of
    /// order or out of bounds.
    pub(super) fn entry_range(&self, entry: usize) -> Result<Range<usize>, SearchError> {
        let start = self.entry_positions[entry] as usize;
        let end = self.entry_positions[entry + 1] as usize;
        if start >= end || end > self.positions.len() {
            return Err(SearchError::corrupt(format!(
                "posting entry {entry} has position offsets {start}..{end}"
            )));
        }
        Ok(start..end)
    }

    /// Returns stored position `index` with its source range.
    pub(super) fn hit(&self, index: usize) -> Hit {
        let [start, end] = self.sources[index];
        Hit {
            position: self.positions[index],
            start,
            end,
        }
    }

    /// Opens a block reader over the postings of the normalized `key`.
    ///
    /// When the key is present, its block buffer is admitted here so decoding
    /// allocates nothing; an absent key reserves no block buffer.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the block buffer is refused and
    /// interruptions observed at the entry check.
    pub fn reader<'p, 'w>(
        &'p self,
        key: &str,
        work: &'w mut TextWork,
    ) -> Result<PostingReader<'p, 'w>, SearchError> {
        work.check()?;
        work.record(|probe| &mut probe.dictionary_lookups, 1);
        let cursor = self
            .find(key.as_bytes())
            .map(|term| Cursor::new(self, term));
        let block = cursor
            .is_some()
            .then(|| Charged::with_capacity(BLOCK, work, ChargeKind::Scratch))
            .transpose()?;
        Ok(PostingReader {
            postings: self,
            work,
            cursor,
            block,
        })
    }

    /// Overwrites the stored `position` of `row` with an impossible value.
    ///
    /// # Panics
    ///
    /// Panics when no term records `position` in `row`.
    #[cfg(test)]
    pub(crate) fn invalidate_position_for_test(&mut self, row: u32, position: u32) {
        for term in 0..self.term_count() {
            let mut current: Option<u32> = None;
            let entries = self.term_entries[term] as usize..self.term_entries[term + 1] as usize;
            for entry in entries {
                let delta = self.deltas[entry];
                let absolute = current.map_or(delta, |previous| previous + delta);
                current = Some(absolute);
                if absolute != row {
                    continue;
                }
                let stored =
                    self.entry_positions[entry] as usize..self.entry_positions[entry + 1] as usize;
                if let Some(slot) = stored
                    .into_iter()
                    .find(|index| self.positions[*index] == position)
                {
                    self.positions[slot] = u32::MAX;
                    return;
                }
            }
        }
        panic!("row {row} records no position {position}");
    }
}

/// Decoding state over one term's posting entries.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cursor {
    /// Next entry index.
    next: usize,
    /// One past the term's last entry.
    end: usize,
    /// Row of the previously decoded entry.
    previous: Option<u32>,
}

impl Cursor {
    /// Starts at the first entry of dictionary term `term`.
    pub(super) fn new(postings: &Postings, term: u32) -> Self {
        let term = term as usize;
        Self {
            next: postings.term_entries[term] as usize,
            end: postings.term_entries[term + 1] as usize,
            previous: None,
        }
    }

    /// Decodes the next block of rows into `block` and returns the entry
    /// index of its first row, or `None` when the term is exhausted.
    ///
    /// A block holds at most [`BLOCK`] rows and never more than the
    /// remaining posting room before the next check. `block` must already
    /// hold [`BLOCK`] elements of capacity, so decoding allocates nothing.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when a row is out of range or not
    /// strictly ascending, and interruptions observed at the posting check.
    pub(super) fn decode(
        &mut self,
        postings: &Postings,
        block: &mut Charged<u32>,
        work: &mut TextWork,
    ) -> Result<Option<usize>, SearchError> {
        if self.next == self.end {
            return Ok(None);
        }
        let take = BLOCK
            .min(self.end - self.next)
            .min(work.room(WorkUnit::Postings));
        block.clear();
        for &delta in &postings.deltas[self.next..self.next + take] {
            let row = match self.previous {
                None => Some(delta),
                Some(previous) if delta > 0 => previous.checked_add(delta),
                Some(_) => None,
            }
            .filter(|row| *row < postings.rows)
            .ok_or_else(|| SearchError::corrupt("a posting row is out of order or range"))?;
            block.push(row, work)?;
            self.previous = Some(row);
        }
        let first = self.next;
        work.record(|probe| &mut probe.postings_read, take);
        work.advance(WorkUnit::Postings, take)?;
        self.next += take;
        Ok(Some(first))
    }
}

/// Block reader over one term's posting rows; borrows the work context.
#[derive(Debug)]
pub struct PostingReader<'p, 'w> {
    /// The postings read.
    postings: &'p Postings,
    /// The operation's work context.
    work: &'w mut TextWork,
    /// Position in the term's entries; `None` for an absent, exhausted, or failed reader.
    cursor: Option<Cursor>,
    /// Admitted block buffer; `None` when absent, exhausted, or failed.
    block: Option<Charged<u32>>,
}

impl PostingReader<'_, '_> {
    /// Returns the next block of ascending row ids, or `None` when done.
    ///
    /// Both normal exhaustion (`Ok(None)`) and any decode error are terminal:
    /// the reader clears its cursor and releases its block scratch immediately
    /// without allocating, so subsequent calls return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for an invalid stored row and
    /// interruptions observed at the posting check.
    pub fn next_block(&mut self) -> Result<Option<&[u32]>, SearchError> {
        let (Some(cursor), Some(block)) = (self.cursor.as_mut(), self.block.as_mut()) else {
            return Ok(None);
        };
        match cursor.decode(self.postings, block, self.work) {
            Ok(Some(_)) => Ok(self.block.as_deref()),
            Ok(None) => {
                self.cursor = None;
                self.block = None;
                Ok(None)
            }
            Err(error) => {
                self.cursor = None;
                self.block = None;
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, StringArray};
    use arrow::record_batch::RecordBatch;

    use crate::vortex::text::{BatchText, Predicate, SearchError, TextWork, WorkUnit};

    /// Builds postings over `rows` identical `"dense"` values.
    fn dense_postings(rows: usize) -> super::Postings {
        let column: ArrayRef = Arc::new(StringArray::from(vec!["dense"; rows]));
        let batch = RecordBatch::try_from_iter([("detail", column)]).expect("one column");
        let mut work = TextWork::bounded(64 << 20);
        let query =
            BatchText::bind(&batch, "detail", Predicate::Token("dense"), &mut work).expect("bind");
        query.build(&mut work).expect("postings")
    }

    /// A decode error from cancellation, deadline expiry, or corruption makes
    /// `PostingReader` terminal (`Ok(None)` afterwards) and releases its block
    /// scratch immediately without waiting for drop.
    #[test]
    fn posting_reader_is_terminal_and_releases_block_on_decode_error() {
        let mut postings = dense_postings(8_320);

        for deadline in [false, true] {
            let mut work = TextWork::observed(1 << 20);
            if deadline {
                work.expire_after_first_unit_for_test(WorkUnit::Postings);
            } else {
                work.cancel_after_first_unit_for_test(WorkUnit::Postings);
            }
            let mut reader = postings.reader("dense", &mut work).expect("reader");
            assert!(reader.work.scratch_held_bytes() > 0);
            let mut interrupted = None;
            while let Some(block) = match reader.next_block() {
                Ok(block) => block,
                Err(error) => {
                    interrupted = Some(error);
                    None
                }
            } {
                assert!(!block.is_empty());
            }
            match interrupted {
                Some(SearchError::Deadline { .. }) if deadline => {}
                Some(SearchError::Cancelled { .. }) if !deadline => {}
                other => panic!("expected interruption, got {other:?}"),
            }
            assert!(matches!(reader.next_block(), Ok(None)));
            assert_eq!(work.scratch_held_bytes(), 0);
            assert_eq!(work.held_bytes(), 0);
        }

        // Corrupt the first posting delta so it exceeds `postings.rows`.
        postings.deltas[0] = postings.rows;
        let mut work = TextWork::observed(1 << 20);
        let mut reader = postings.reader("dense", &mut work).expect("reader");
        assert!(reader.work.scratch_held_bytes() > 0);
        assert!(matches!(
            reader.next_block(),
            Err(SearchError::Corrupt { .. })
        ));
        assert!(matches!(reader.next_block(), Ok(None)));
        assert_eq!(work.scratch_held_bytes(), 0);
        assert_eq!(work.held_bytes(), 0);
    }

    /// Absent dictionary keys reserve no block scratch, and normal exhaustion
    /// releases block scratch immediately on `Ok(None)` before the reader drops.
    #[test]
    fn posting_reader_releases_block_on_absent_and_exhausted_key() {
        let postings = dense_postings(3);
        let mut work = TextWork::observed(1 << 20);

        let mut absent = postings
            .reader("missing", &mut work)
            .expect("absent reader");
        assert_eq!(absent.work.scratch_held_bytes(), 0);
        assert_eq!(absent.work.held_bytes(), 0);
        assert!(matches!(absent.next_block(), Ok(None)));
        assert_eq!(absent.work.scratch_held_bytes(), 0);
        assert_eq!(absent.work.held_bytes(), 0);
        drop(absent);

        let mut present = postings.reader("dense", &mut work).expect("present reader");
        assert!(present.work.scratch_held_bytes() > 0);
        assert_eq!(
            present.next_block().expect("first block"),
            Some(&[0, 1, 2][..])
        );
        assert!(matches!(present.next_block(), Ok(None)));
        assert_eq!(present.work.scratch_held_bytes(), 0);
        assert_eq!(present.work.held_bytes(), 0);
        drop(present);
    }
}
