//! Interning of declared arrays into one shared region.
//!
//! A part's bytes are stored once per binding and security class; a binding fixes the field, the
//! path and the encoding. An element is an ordered list of parts plus the envelope around them,
//! so equal elements share only when their part boundaries and classes agree. Each row keeps its
//! own ordered references.

use std::ops::Range;

use super::budget::{Budget, Meter, Stop};
use super::frames::{FRAME_BYTES, Frame, FrameEncoder, Span, compressed_bytes};
use super::index::{HashIndex, NONE, hash, to_u32};
use super::json::{JsonArray, Step};
use super::native::{
    Canonical, Container, Cuts, Growing, Hole, Kind, Node, SHORT_STRING_MAX, Source, put_number,
};
use super::ordinary::Column;
use super::{HistoryBinding, HistoryClass, HistoryEncoding, HistoryError, HistoryPart};

/// Marks a row reference to the text between JSON elements instead of to an element.
pub(super) const GAP: u32 = 1 << 31;

/// Unique bytes of one security class, uncompressed until the region closes.
#[derive(Debug)]
struct Staged {
    /// The class.
    class: HistoryClass,
    /// Its interned byte strings back to back, in id order.
    bytes: Vec<u8>,
}

/// One interned byte string.
#[derive(Clone, Copy, Debug)]
struct Blob {
    /// Binding it may be shared within.
    owner: u32,
    /// Its class, as a position in [`OpenRegion::staged`].
    staged: u32,
    /// First byte in that class.
    start: usize,
    /// Length.
    len: usize,
}

/// Sizes to return to when tentative work is undone.
#[derive(Clone, Copy, Debug)]
struct Mark {
    /// Interned byte strings.
    blobs: usize,
    /// Interned elements.
    elements: usize,
    /// Row references.
    uses: usize,
    /// Exact reuses.
    reused: usize,
}

/// One declared value that may be shared.
struct Candidate<'a> {
    /// Its cell.
    source: Source<'a>,
    /// The value at the declared path.
    node: Node,
    /// Parts the caller supplied for it, in source order.
    parts: &'a [HistoryPart],
    /// Its binding.
    binding: usize,
    /// The encoding the source declared.
    encoding: HistoryEncoding,
}

/// The input and declarations a region is built from.
pub(super) struct RowInput<'a> {
    /// Input columns.
    pub(super) columns: &'a [Column<'a>],
    /// Declared bindings.
    pub(super) bindings: &'a [HistoryBinding],
    /// Position in `columns` of each binding's column.
    pub(super) binding_columns: &'a [usize],
}

/// Buffers reused by every value a region interns.
#[derive(Debug, Default)]
struct Scratch {
    /// One part's canonical bytes.
    part: Vec<u8>,
    /// One element's envelope.
    envelope: Vec<u8>,
    /// Dictionary entries already named in a canonical stream.
    seen: Vec<(u32, u32)>,
}

/// A region still accepting rows.
#[derive(Debug, Default)]
pub(super) struct OpenRegion {
    /// Rows admitted.
    pub(super) rows: usize,
    /// Exact reuses of parts and elements.
    pub(super) reused: usize,
    /// Applied to every hash; tests clear it to force collisions.
    hash_mask: u64,
    /// Unique bytes per class.
    staged: Vec<Staged>,
    /// Interned byte strings by id.
    blobs: Vec<Blob>,
    /// Finds byte strings by content.
    blob_index: HashIndex,
    /// For each element, its envelope or [`NONE`], then its parts, all as blob ids.
    pieces: Vec<u32>,
    /// One past each element's last piece.
    element_ends: Vec<u32>,
    /// Binding of each element.
    element_owners: Vec<u32>,
    /// Finds elements by pieces.
    element_index: HashIndex,
    /// For each shared value, its element ids; an embedded JSON array also has a [`GAP`]
    /// reference before each element and after the last.
    uses: Vec<u32>,
    /// One past the last use, by row then binding.
    use_ends: Vec<u32>,
    /// Position of each shared array in its cell or [`NONE`], by row then binding.
    arrays: Vec<u32>,
    /// Reused buffers.
    scratch: Scratch,
}

impl OpenRegion {
    /// An empty region.
    pub(super) fn new(hash_mask: u64) -> Self {
        Self {
            hash_mask,
            ..Self::default()
        }
    }

    /// An empty region under the same hash mask.
    pub(super) fn successor(&self) -> Self {
        Self::new(self.hash_mask)
    }

    /// Current sizes.
    fn mark(&self) -> Mark {
        Mark {
            blobs: self.blobs.len(),
            elements: self.element_ends.len(),
            uses: self.uses.len(),
            reused: self.reused,
        }
    }

    /// Remove everything added since `mark`, keeping its backing.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    fn undo(&mut self, mark: Mark, meter: &mut Meter<'_>) -> Result<(), HistoryError> {
        while self.blobs.len() > mark.blobs {
            meter.entries(1)?;
            if let Some(blob) = self.blobs.pop() {
                self.staged[blob.staged as usize].bytes.truncate(blob.start);
            }
        }
        self.blob_index.truncate(mark.blobs, meter)?;
        self.element_ends.truncate(mark.elements);
        self.element_owners.truncate(mark.elements);
        self.element_index.truncate(mark.elements, meter)?;
        self.pieces.truncate(self.pieces_end());
        self.uses.truncate(mark.uses);
        self.reused = mark.reused;
        Ok(())
    }

    /// One past the last piece of the last element.
    fn pieces_end(&self) -> usize {
        self.element_ends.last().map_or(0, |end| *end as usize)
    }

    /// Add one row, all of it or nothing.
    ///
    /// A non-empty region refuses the row when any binding does not fit. An empty region has no
    /// earlier rows to blame, so it takes the bindings that fit in declaration order and leaves
    /// the others in the row's residual.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`], leaving the region as it was, when the row does not fit, and
    /// [`Stop::Fail`] on cancellation or invalid supplied parts.
    pub(super) fn admit(
        &mut self,
        input: &RowInput<'_>,
        sources: &[Option<Source<'_>>],
        mut parts: &[HistoryPart],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let bindings = input.bindings.len();
        budget.reserve(&mut self.use_ends, bindings, meter)?;
        budget.reserve(&mut self.arrays, bindings, meter)?;
        let row = self.mark();
        for (binding, declared) in input.bindings.iter().enumerate() {
            meter.entries(1)?;
            let split = parts.partition_point(|part| part.binding <= binding);
            let (own, rest) = parts.split_at(split);
            parts = rest;
            let mut array = NONE;
            if let Some(source) = sources[input.binding_columns[binding]]
                && let Some(node) = source.find(&declared.path, meter)?
            {
                let mark = self.mark();
                let candidate = Candidate {
                    source,
                    node,
                    parts: own,
                    binding,
                    encoding: declared.encoding,
                };
                match self.share(&candidate, budget, meter) {
                    Ok(true) => array = to_u32(node.at)?,
                    Ok(false) => self.undo(mark, meter)?,
                    Err(Stop::Full) if self.rows == 0 => self.undo(mark, meter)?,
                    Err(Stop::Full) => {
                        self.undo(row, meter)?;
                        self.use_ends.truncate(self.rows * bindings);
                        self.arrays.truncate(self.rows * bindings);
                        return Err(Stop::Full);
                    }
                    Err(stop) => return Err(stop),
                }
            }
            // Both lists have room for the whole row, and `use_of` keeps the count in range.
            self.use_ends.push(to_u32(self.uses.len())?);
            self.arrays.push(array);
        }
        self.rows += 1;
        Ok(())
    }

    /// Intern one declared value, returning whether it is an eligible non-empty array.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit and [`Stop::Fail`] on cancellation or
    /// invalid supplied parts. The caller undoes partial work.
    fn share(
        &mut self,
        candidate: &Candidate<'_>,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<bool, Stop> {
        // The buffers leave `self` so interning can borrow both.
        let mut scratch = std::mem::take(&mut self.scratch);
        let node = &candidate.node;
        let shared = match (candidate.encoding, node.kind) {
            (HistoryEncoding::Native, Kind::List(container)) if container.count > 0 => self
                .share_native(candidate, &container, &mut scratch, budget, meter)
                .map(|()| true),
            // Replay writes the shortest header, so a short text under a long header is left
            // alone rather than changed.
            (HistoryEncoding::JsonText, Kind::Text(text))
                if text == node.at + 1 || node.end - text > SHORT_STRING_MAX =>
            {
                self.share_json(candidate, text..node.end, &mut scratch, budget, meter)
            }
            _ => Ok(false),
        };
        self.scratch = scratch;
        shared
    }

    /// Intern the elements of a native array.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn share_native(
        &mut self,
        candidate: &Candidate<'_>,
        container: &Container,
        scratch: &mut Scratch,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let owner = to_u32(candidate.binding)?;
        let mut parts = candidate.parts;
        let Scratch {
            part: part_bytes,
            envelope,
            seen,
        } = scratch;
        let mut canonical = Canonical::new(candidate.source, seen, budget, meter)?;
        for index in 0..container.count {
            meter.entries(1)?;
            let element = candidate.source.child(&candidate.node, container, index)?;
            let whole = [HistoryPart::whole(element.at..element.end)];
            let own = take_parts(&mut parts, &(element.at..element.end))?;
            let own = if own.is_empty() { &whole } else { own };
            let start = self.pieces.len();
            if own[0].range == (element.at..element.end) {
                self.piece(NONE, budget, meter)?;
            } else {
                envelope.clear();
                let mut sink = Growing {
                    out: envelope,
                    budget,
                };
                canonical.write(&element, Cuts::Parts(own), &mut sink, meter)?;
                let blob = self.blob(owner, HistoryClass::RESTRICTED, envelope, budget, meter)?;
                self.piece(blob.0, budget, meter)?;
            }
            for part in own {
                let node = candidate
                    .source
                    .node(part.range.start, part.range.end)
                    .map_err(|_| HistoryError::InvalidParts)?;
                part_bytes.clear();
                let mut sink = Growing {
                    out: part_bytes,
                    budget,
                };
                canonical.write(&node, Cuts::Parts(&[]), &mut sink, meter)?;
                self.part_piece(owner, part.class, part_bytes, budget, meter)?;
            }
            let element = self.element(owner, start, budget, meter)?;
            self.use_of(element, budget, meter)?;
        }
        if parts.is_empty() {
            Ok(())
        } else {
            Err(HistoryError::InvalidParts.into())
        }
    }

    /// Intern the elements of an embedded JSON array whose text is at `text` in the cell,
    /// returning whether the text is one.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn share_json(
        &mut self,
        candidate: &Candidate<'_>,
        text: Range<usize>,
        scratch: &mut Scratch,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<bool, Stop> {
        let value = candidate.source.cell.value;
        let owner = to_u32(candidate.binding)?;
        let mut parts = candidate.parts;
        let mut scan = JsonArray::new(&value[text.clone()]);
        let mut gap = text.start;
        loop {
            let element = match scan.next(meter)? {
                Step::Ineligible => return Ok(false),
                // An empty array has nothing to share.
                Step::End if gap == text.start => return Ok(false),
                Step::End => break,
                Step::Element(range) => text.start + range.start..text.start + range.end,
            };
            self.gap(owner, &value[gap..element.start], budget, meter)?;
            gap = element.end;
            let whole = [HistoryPart::whole(element.clone())];
            let own = take_parts(&mut parts, &element)?;
            let own = if own.is_empty() { &whole } else { own };
            let start = self.pieces.len();
            if own[0].range == element {
                self.piece(NONE, budget, meter)?;
            } else {
                // Each part is preceded by the length and bytes of the text before it, and the
                // text after the last part runs to the end.
                let envelope = &mut scratch.envelope;
                envelope.clear();
                let mut at = element.start;
                for part in own {
                    meter.entries(1)?;
                    let mut sink = Growing {
                        out: envelope,
                        budget,
                    };
                    put_number(&mut sink, part.range.start - at, meter)?;
                    budget.append(envelope, &value[at..part.range.start], meter)?;
                    at = part.range.end;
                }
                budget.append(envelope, &value[at..element.end], meter)?;
                let blob = self.blob(owner, HistoryClass::RESTRICTED, envelope, budget, meter)?;
                self.piece(blob.0, budget, meter)?;
            }
            for part in own {
                self.part_piece(owner, part.class, &value[part.range.clone()], budget, meter)?;
            }
            let element = self.element(owner, start, budget, meter)?;
            self.use_of(element, budget, meter)?;
        }
        if !parts.is_empty() {
            return Err(HistoryError::InvalidParts.into());
        }
        self.gap(owner, &value[gap..text.end], budget, meter)?;
        Ok(true)
    }

    /// Reference the JSON text between two elements.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn gap(
        &mut self,
        owner: u32,
        bytes: &[u8],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let (blob, _) = self.blob(owner, HistoryClass::RESTRICTED, bytes, budget, meter)?;
        self.use_of(blob | GAP, budget, meter)
    }

    /// Append one row reference.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit and [`Stop::Fail`] on cancellation.
    fn use_of(
        &mut self,
        reference: u32,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        to_u32(self.uses.len() + 1)?;
        budget.reserve(&mut self.uses, 1, meter)?;
        self.uses.push(reference);
        Ok(())
    }

    /// Append one piece of the element being built.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit and [`Stop::Fail`] on cancellation.
    fn piece(&mut self, blob: u32, budget: &mut Budget, meter: &mut Meter<'_>) -> Result<(), Stop> {
        budget.reserve(&mut self.pieces, 1, meter)?;
        self.pieces.push(blob);
        Ok(())
    }

    /// Intern a part and append it to the element being built.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn part_piece(
        &mut self,
        owner: u32,
        class: HistoryClass,
        bytes: &[u8],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let (blob, reused) = self.blob(owner, class, bytes, budget, meter)?;
        self.reused += usize::from(reused);
        self.piece(blob, budget, meter)
    }

    /// The id of `bytes` under `owner` and `class`, and whether they were already stored.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn blob(
        &mut self,
        owner: u32,
        class: HistoryClass,
        bytes: &[u8],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(u32, bool), Stop> {
        let hash = hash(u64::from(owner), bytes, meter)? & self.hash_mask;
        let mut at = NONE;
        while let Some(id) = self.blob_index.candidate(hash, at, meter)? {
            let blob = self.blobs[id as usize];
            let staged = &self.staged[blob.staged as usize];
            if blob.owner == owner
                && staged.class == class
                && meter.same(&staged.bytes[blob.start..blob.start + blob.len], bytes)?
            {
                return Ok((id, true));
            }
            at = id;
        }
        // ponytail: classes are few per table, so a linear search; index them if that changes.
        let mut known = None;
        for (index, staged) in self.staged.iter().enumerate() {
            meter.entries(1)?;
            if staged.class == class {
                known = Some(index);
                break;
            }
        }
        let staged = if let Some(index) = known {
            index
        } else {
            budget.reserve(&mut self.staged, 1, meter)?;
            self.staged.push(Staged {
                class,
                bytes: Vec::new(),
            });
            self.staged.len() - 1
        };
        // The span and the piece count of a region must both fit the stored widths.
        to_u32(bytes.len())?;
        budget.reserve(&mut self.blobs, 1, meter)?;
        let stream = &mut self.staged[staged].bytes;
        let start = stream.len();
        budget.append(stream, bytes, meter)?;
        let id = match self.blob_index.insert(hash, budget, meter) {
            Ok(id) if id < GAP => id,
            Ok(_) => {
                self.blob_index.pop();
                stream.truncate(start);
                return Err(Stop::Full);
            }
            Err(stop) => {
                stream.truncate(start);
                return Err(stop);
            }
        };
        self.blobs.push(Blob {
            owner,
            staged: to_u32(staged)?,
            start,
            len: bytes.len(),
        });
        Ok((id, false))
    }

    /// The id of the element whose pieces start at `start`, dropping them if it already exists.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::share`].
    fn element(
        &mut self,
        owner: u32,
        start: usize,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<u32, Stop> {
        let mut key = u64::from(owner);
        for piece in &self.pieces[start..] {
            meter.entries(1)?;
            key = hash(key, &piece.to_le_bytes(), meter)?;
        }
        key &= self.hash_mask;
        let mut at = NONE;
        while let Some(id) = self.element_index.candidate(key, at, meter)? {
            let pieces = element_pieces(&self.element_ends, id as usize).unwrap_or_default();
            if self.element_owners[id as usize] == owner
                && meter.same_references(&self.pieces[pieces], &self.pieces[start..])?
            {
                self.pieces.truncate(start);
                self.reused += 1;
                return Ok(id);
            }
            at = id;
        }
        let end = to_u32(self.pieces.len())?;
        budget.reserve(&mut self.element_ends, 1, meter)?;
        budget.reserve(&mut self.element_owners, 1, meter)?;
        let id = self.element_index.insert(key, budget, meter)?;
        self.element_ends.push(end);
        self.element_owners.push(owner);
        if id >= GAP {
            return Err(Stop::Full);
        }
        Ok(id)
    }

    /// Encode the region, whose first input row is `first`, in its retained form.
    ///
    /// Everything not shared is written straight from the input, so a value that did not fit
    /// the working budget costs none of it here.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the retained form does not fit beside the open one and
    /// [`Stop::Fail`] on cancellation or a Zstd failure.
    pub(super) fn seal(
        &mut self,
        input: &RowInput<'_>,
        first: usize,
        encoder: &mut FrameEncoder,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<SharedRegion, Stop> {
        const UNPLACED: Span = Span {
            frame: NONE,
            offset: 0,
            len: 0,
        };
        let pieces = budget.boxed(&self.pieces, meter)?;
        let element_ends = budget.boxed(&self.element_ends, meter)?;
        let uses = budget.boxed(&self.uses, meter)?;
        let use_ends = budget.boxed(&self.use_ends, meter)?;
        let mut blobs = budget.exact(self.blobs.len())?;
        budget.fill(&mut blobs, self.blobs.len(), UNPLACED, meter)?;
        let mut cells = budget.exact(self.rows * input.columns.len())?;
        let mut holes: Vec<Hole> = budget.exact(input.bindings.len())?;
        let mut frames = encoder.frames(budget);
        for (index, staged) in self.staged.iter().enumerate() {
            frames.close(meter)?;
            for (blob, span) in self.blobs.iter().zip(&mut blobs) {
                meter.entries(1)?;
                if blob.staged as usize == index {
                    let bytes = &staged.bytes[blob.start..blob.start + blob.len];
                    let (frame, offset) = frames.place(bytes, meter)?;
                    *span = Span {
                        frame: to_u32(frame)?,
                        offset: to_u32(offset)?,
                        len: to_u32(blob.len)?,
                    };
                }
            }
        }
        // Residuals follow in frames of their own, so reading a row does not pull in parts it
        // does not use.
        frames.close(meter)?;
        for row in 0..self.rows {
            for (index, column) in input.columns.iter().enumerate() {
                meter.entries(1)?;
                let Some(cell) = column.cell(first + row) else {
                    cells.push(UNPLACED);
                    continue;
                };
                holes.clear();
                for (binding, owner) in input.binding_columns.iter().enumerate() {
                    meter.entries(1)?;
                    let at = self.arrays[row * input.bindings.len() + binding];
                    if *owner == index && at != NONE {
                        holes.push(Hole {
                            at: at as usize,
                            binding,
                        });
                    }
                }
                let source = Source::new(cell)?;
                let mut canonical =
                    Canonical::new(source, &mut self.scratch.seen, frames.budget, meter)?;
                let start = frames.position();
                canonical.write(&source.root()?, Cuts::Holes(&holes), &mut frames, meter)?;
                let end = frames.position();
                let len = (end.0 - start.0) * FRAME_BYTES + end.1 - start.1;
                cells.push(Span {
                    frame: to_u32(start.0)?,
                    offset: to_u32(start.1)?,
                    len: to_u32(len)?,
                });
            }
        }
        Ok(SharedRegion {
            frames: frames.finish(meter)?,
            blobs: blobs.into_boxed_slice(),
            pieces,
            element_ends,
            uses,
            use_ends,
            cells: cells.into_boxed_slice(),
        })
    }
}

/// Take the parts lying in `element` from the front of `parts`.
///
/// # Errors
///
/// Returns [`HistoryError::InvalidParts`] when one starts before the element or crosses its end.
fn take_parts<'a>(
    parts: &mut &'a [HistoryPart],
    element: &Range<usize>,
) -> Result<&'a [HistoryPart], HistoryError> {
    let split = parts.partition_point(|part| part.range.start < element.end);
    let (own, rest) = parts.split_at(split);
    *parts = rest;
    // Parts are ordered and disjoint, so the outermost two bound the others.
    let inside = own
        .first()
        .is_none_or(|part| part.range.start >= element.start)
        && own.last().is_none_or(|part| part.range.end <= element.end);
    if inside {
        Ok(own)
    } else {
        Err(HistoryError::InvalidParts)
    }
}

/// Positions of the pieces of element `id`, or `None` past the last element.
pub(super) fn element_pieces(ends: &[u32], id: usize) -> Option<Range<usize>> {
    let end = *ends.get(id)? as usize;
    let start = id.checked_sub(1).map_or(0, |before| ends[before] as usize);
    Some(start..end)
}

/// A closed region whose declared arrays are stored once.
#[derive(Debug)]
pub(super) struct SharedRegion {
    /// Interned bytes by class, then the residuals.
    pub(super) frames: Box<[Frame]>,
    /// Where each interned byte string is.
    pub(super) blobs: Box<[Span]>,
    /// For each element, its envelope or [`NONE`], then its parts.
    pub(super) pieces: Box<[u32]>,
    /// One past each element's last piece.
    pub(super) element_ends: Box<[u32]>,
    /// Ordered row references; see [`OpenRegion::uses`].
    pub(super) uses: Box<[u32]>,
    /// One past the last use, by row then binding.
    pub(super) use_ends: Box<[u32]>,
    /// Residual of each cell by row then column, unplaced for a null row.
    pub(super) cells: Box<[Span]>,
}

impl SharedRegion {
    /// Bytes this region keeps allocated.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn heap_bytes(&self, meter: &mut Meter<'_>) -> Result<usize, HistoryError> {
        Ok(compressed_bytes(&self.frames, meter)?
            + size_of_val(&*self.frames)
            + size_of_val(&*self.blobs)
            + size_of_val(&*self.pieces)
            + size_of_val(&*self.element_ends)
            + size_of_val(&*self.uses)
            + size_of_val(&*self.use_ends)
            + size_of_val(&*self.cells))
    }
}
