//! Rebuilding selected rows from a region without assembling any other row.

use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, StructArray};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow::datatypes::ToByteSlice;
use bytes::Bytes;
use wyrd_spec::vala::api::VARIANT_MAX_DEPTH;
use wyrd_types::variant::variant_storage_fields;

use super::HistoryError;
use super::budget::{BYTE_INTERVAL, Budget, Meter, Stop};
#[cfg(test)]
use super::frames::Live;
use super::frames::{DecodedFrames, FrameDecoder, Span};
use super::index::{HashIndex, NONE, hash, to_u32};
use super::native::{
    ARRAY, JSON_HOLE, LONG_STRING, NATIVE_HOLE, OBJECT, PART, SHORT_STRING_MAX, leaf,
};
use super::region::{PrefixNode, SharedRegion, Terminal, element_pieces};
use crate::resources::memory::TrackedReservation;

/// Header bytes of a long string.
const LONG_HEADER: usize = 5;
/// Most rows of one output array. Its offsets stay within one cancellation interval.
const CHUNK_ROWS: usize = 4_096;
/// Charge for the Arrow objects around one output array, besides its buffers.
///
/// They are three arrays, their field list and an owner with its reference counts for each of
/// five buffers, which take about 1.7 KB.
const ARRAY_BYTES: usize = 2 * 1024;

/// One output column under construction.
pub(super) struct ColumnOut {
    /// Dictionary bytes of every row.
    pub(super) metadata: Vec<u8>,
    /// Row offsets into `metadata`.
    metadata_ends: Vec<i32>,
    /// Value bytes of every row.
    pub(super) value: Vec<u8>,
    /// Row offsets into `value`.
    value_ends: Vec<i32>,
    /// Row validity, least significant bit first.
    validity: Vec<u8>,
    /// Null rows.
    nulls: usize,
}

/// Arrays holding an output column of `rows` rows, at least one.
pub(super) fn chunks(rows: usize) -> usize {
    rows.div_ceil(CHUNK_ROWS).max(1)
}

impl ColumnOut {
    /// An empty column with offsets, validity and its later Arrow objects charged for `rows`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when they do not fit.
    pub(super) fn new(rows: usize, budget: &mut Budget) -> Result<Self, Stop> {
        budget.charge(chunks(rows) * ARRAY_BYTES)?;
        let mut column = Self {
            metadata: Vec::new(),
            metadata_ends: budget.exact(rows + 1)?,
            value: Vec::new(),
            value_ends: budget.exact(rows + 1)?,
            validity: budget.exact(rows.div_ceil(8))?,
            nulls: 0,
        };
        column.metadata_ends.push(0);
        column.value_ends.push(0);
        Ok(column)
    }

    /// Finish a row whose bytes have been appended.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the column outgrows Arrow's 32-bit offsets.
    pub(super) fn end_row(&mut self, present: bool) -> Result<(), Stop> {
        let row = self.value_ends.len() - 1;
        let end = |bytes: &[u8]| i32::try_from(bytes.len()).map_err(|_| Stop::Full);
        self.metadata_ends.push(end(&self.metadata)?);
        self.value_ends.push(end(&self.value)?);
        if row.is_multiple_of(8) {
            self.validity.push(0);
        }
        if present {
            self.validity[row / 8] |= 1 << (row % 8);
        } else {
            self.nulls += 1;
        }
        Ok(())
    }

    /// Bytes this column keeps allocated once finished.
    pub(super) fn heap_bytes(&self) -> usize {
        chunks(self.value_ends.len() - 1) * ARRAY_BYTES
            + self.metadata.capacity()
            + self.value.capacity()
            + self.validity.capacity()
            + (self.metadata_ends.capacity() + self.value_ends.capacity()) * size_of::<i32>()
    }

    /// Hand the column out as canonical Variant storage that holds `charge` while any of its
    /// buffers is alive, appending one array to `out` for every [`CHUNK_ROWS`] rows.
    ///
    /// Arrow checks all offsets of an array in one pass, so the length of each array bounds the
    /// work between two cancellation checks. The arrays of a column share its buffers, and a
    /// column without rows still gives one empty array. `out` has room for all of them.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn finish(
        self,
        charge: &Arc<TrackedReservation>,
        out: &mut Vec<ArrayRef>,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        let rows = self.value_ends.len() - 1;
        let children = [
            (self.metadata_ends, self.metadata),
            (self.value_ends, self.value),
        ]
        .map(|(ends, bytes)| (charged(ends, charge), charged(bytes, charge)));
        let validity = (self.nulls > 0).then(|| charged(self.validity, charge));
        for chunk in 0..chunks(rows) {
            let first = chunk * CHUNK_ROWS;
            let len = (rows - first).min(CHUNK_ROWS);
            let mut arrays: Vec<ArrayRef> = Vec::with_capacity(children.len());
            for (ends, bytes) in &children {
                meter.entries(len + 1)?;
                let ends = ScalarBuffer::new(ends.clone(), first, len + 1);
                arrays.push(Arc::new(BinaryArray::new(
                    OffsetBuffer::new(ends),
                    bytes.clone(),
                    None,
                )));
            }
            let nulls = validity
                .as_ref()
                .map(|bits| NullBuffer::new(BooleanBuffer::new(bits.clone(), first, len)))
                .filter(|nulls| nulls.null_count() > 0);
            out.push(Arc::new(StructArray::new(
                variant_storage_fields(),
                arrays,
                nulls,
            )));
        }
        Ok(())
    }
}

/// Output values and the charge that lives as long as they do.
struct Charged<T> {
    /// Output values.
    values: Vec<T>,
    /// Charge shared by every buffer of one replay.
    _charge: Arc<TrackedReservation>,
}

impl<T> AsRef<[u8]> for Charged<T>
where
    [T]: ToByteSlice,
{
    /// The values as Arrow reads them.
    fn as_ref(&self) -> &[u8] {
        self.values.as_slice().to_byte_slice()
    }
}

/// `values` as an Arrow buffer that keeps `charge` alive.
fn charged<T: Send + Sync + 'static>(values: Vec<T>, charge: &Arc<TrackedReservation>) -> Buffer
where
    [T]: ToByteSlice,
{
    Buffer::from(Bytes::from_owner(Charged {
        values,
        _charge: Arc::clone(charge),
    }))
}

/// Buffers reused by every row of one replay.
#[derive(Default)]
pub(super) struct ReplayScratch {
    /// Output dictionary ids of the names used by each open stream, outermost first.
    names: Vec<u32>,
    /// Field id and offset of each finished child of each open container, outermost first.
    children: Vec<(u32, u32)>,
    /// Text of the row's dictionary.
    text: Vec<u8>,
    /// One past the end of each dictionary entry in `text`.
    text_ends: Vec<u32>,
    /// Finds dictionary entries by text.
    index: HashIndex,
    /// Nodes of the array being read that are still to come, the next one last.
    chain: Vec<PrefixNode>,
    /// References followed so far, to find frames and to rebuild rows.
    pub(super) references: usize,
    /// Marks the buffers as allocated.
    #[cfg(test)]
    _live: Live,
}

/// What one replay uses for every region it reads.
pub(super) struct Replayer<'m> {
    /// Decompression context.
    pub(super) decoder: FrameDecoder,
    /// Reused buffers.
    pub(super) scratch: ReplayScratch,
    /// The caller's grant.
    pub(super) budget: Budget,
    /// Cancellation interval.
    pub(super) meter: Meter<'m>,
}

impl SharedRegion {
    /// Append `selected`, each relative to the region's first row, to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the grant is too small and [`Stop::Fail`] on corruption or
    /// cancellation.
    pub(super) fn replay(
        &self,
        bindings: usize,
        selected: impl Iterator<Item = usize> + Clone,
        out: &mut [ColumnOut],
        replayer: &mut Replayer<'_>,
    ) -> Result<(), Stop> {
        let Replayer {
            decoder,
            scratch,
            budget,
            meter,
        } = replayer;
        let mut decoded = DecodedFrames::new(&self.frames, budget, meter)?;
        for row in selected.clone() {
            self.want_cells(row, out.len(), &mut decoded, meter)?;
            for slot in row * bindings..(row + 1) * bindings {
                self.want_array(slot, &mut decoded, scratch, budget, meter)?;
            }
        }
        decoded.load(decoder, budget, meter)?;
        let columns = out.len();
        for row in selected {
            for (column, out) in out.iter_mut().enumerate() {
                meter.entries(1)?;
                let span = self.cells[row * columns + column];
                if span.len == 0 {
                    out.end_row(false)?;
                    continue;
                }
                Assembler {
                    region: self,
                    decoded: &decoded,
                    first_slot: row * bindings,
                    bindings,
                    start: out.value.len(),
                    scratch,
                    out,
                    budget,
                    meter,
                }
                .cell(Reader {
                    bytes: &decoded.content()[decoded.locate(span)?],
                    names: 0,
                })?;
                out.end_row(true)?;
            }
        }
        decoded.release(budget);
        Ok(())
    }

    /// Ask for the frames holding the residuals of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when a residual leaves the region and
    /// [`HistoryError::Cancelled`] on cancellation.
    fn want_cells(
        &self,
        row: usize,
        columns: usize,
        decoded: &mut DecodedFrames<'_>,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        let cells = self
            .cells
            .get(row * columns..(row + 1) * columns)
            .ok_or(HistoryError::Corrupt)?;
        for span in cells {
            meter.entries(1)?;
            if span.len > 0 {
                decoded.want(*span, meter)?;
            }
        }
        Ok(())
    }

    /// Ask for every frame the shared array of one row and binding needs, if there is one.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the grant is too small and [`Stop::Fail`] when a reference
    /// leaves the region, a chain of nodes does not end or on cancellation.
    fn want_array(
        &self,
        slot: usize,
        decoded: &mut DecodedFrames<'_>,
        scratch: &mut ReplayScratch,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        meter.entries(1)?;
        let terminal = self.terminal(slot)?;
        self.chain(terminal.node, &mut scratch.chain, budget, meter)?;
        if terminal.tail != NONE {
            scratch.references += 1;
            decoded.want(self.blob(terminal.tail)?, meter)?;
        }
        for node in &scratch.chain {
            meter.entries(1)?;
            // The node and its element.
            scratch.references += 2;
            if node.gap != NONE {
                scratch.references += 1;
                decoded.want(self.blob(node.gap)?, meter)?;
            }
            for piece in self.element(node.element)? {
                meter.entries(1)?;
                if *piece != NONE {
                    scratch.references += 1;
                    decoded.want(self.blob(*piece)?, meter)?;
                }
            }
        }
        Ok(())
    }

    /// Replace `chain` with the nodes from `last` back to the first element of its array.
    ///
    /// The walk is a loop over charged scratch, so the length of an array costs no call stack.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the chain does not fit and [`Stop::Fail`] on cancellation or
    /// when a node is missing or does not come after its parent. Every cycle has such a node.
    pub(super) fn chain(
        &self,
        last: u32,
        chain: &mut Vec<PrefixNode>,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        chain.clear();
        let mut at = last;
        while at != NONE {
            meter.entries(1)?;
            let node = *self.nodes.get(at as usize).ok_or(HistoryError::Corrupt)?;
            if node.parent != NONE && node.parent >= at {
                return Err(HistoryError::Corrupt.into());
            }
            budget.reserve(chain, 1, meter)?;
            chain.push(node);
            at = node.parent;
        }
        Ok(())
    }

    /// End of the array of one row and binding.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when there is no such slot.
    fn terminal(&self, slot: usize) -> Result<Terminal, HistoryError> {
        self.terminals
            .get(slot)
            .copied()
            .ok_or(HistoryError::Corrupt)
    }

    /// Pieces of element `id`: its envelope or [`NONE`], then at least one part.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when they leave the region.
    fn element(&self, id: u32) -> Result<&[u32], HistoryError> {
        element_pieces(&self.element_ends, id as usize)
            .and_then(|range| self.pieces.get(range))
            .filter(|pieces| pieces.len() > 1)
            .ok_or(HistoryError::Corrupt)
    }

    /// Where interned byte string `id` is.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when there is no such string.
    fn blob(&self, id: u32) -> Result<Span, HistoryError> {
        self.blobs
            .get(id as usize)
            .copied()
            .ok_or(HistoryError::Corrupt)
    }
}

/// What the references in a canonical stream point into.
#[derive(Clone, Copy)]
enum Scope<'a> {
    /// A row's residual, which refers to shared arrays.
    Row,
    /// An element's envelope, which refers to these parts.
    Envelope(&'a [u32]),
    /// A part, which refers to nothing.
    Part,
}

/// The unread rest of one canonical stream.
struct Reader<'a> {
    /// Bytes not read yet.
    bytes: &'a [u8],
    /// First of the stream's names in [`ReplayScratch::names`].
    names: usize,
}

impl<'a> Reader<'a> {
    /// Read `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] past the end.
    fn take(&mut self, count: usize) -> Result<&'a [u8], HistoryError> {
        let (head, rest) = self
            .bytes
            .split_at_checked(count)
            .ok_or(HistoryError::Corrupt)?;
        self.bytes = rest;
        Ok(head)
    }

    /// Read a little-endian base-128 integer.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when it is truncated or longer than any that was
    /// written.
    fn number(&mut self) -> Result<usize, HistoryError> {
        let mut value = 0;
        for shift in (0..35).step_by(7) {
            let byte = self.take(1)?[0];
            value |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(HistoryError::Corrupt)
    }
}

/// Rebuilds one cell.
struct Assembler<'a, 'm> {
    /// The region read.
    region: &'a SharedRegion,
    /// Its decoded frames.
    decoded: &'a DecodedFrames<'a>,
    /// Slot of the row's first binding.
    first_slot: usize,
    /// Declared bindings.
    bindings: usize,
    /// Where the cell starts in the output value buffer.
    start: usize,
    /// Reused buffers.
    scratch: &'a mut ReplayScratch,
    /// Destination column.
    out: &'a mut ColumnOut,
    /// Budget of the replay.
    budget: &'a mut Budget,
    /// Cancellation interval.
    meter: &'a mut Meter<'m>,
}

impl<'a> Assembler<'a, '_> {
    /// Rebuild the cell from its residual.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::value`].
    fn cell(mut self, mut residual: Reader<'a>) -> Result<(), Stop> {
        self.scratch.names.clear();
        self.scratch.children.clear();
        self.scratch.text.clear();
        self.scratch.text_ends.clear();
        self.scratch.index.truncate(0, self.meter)?;
        self.value(&mut residual, Scope::Row, 0)?;
        if !residual.bytes.is_empty() {
            return Err(HistoryError::Corrupt.into());
        }
        self.dictionary()
    }

    /// Write the next value of `stream`, inside `depth` containers.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the grant is too small and [`Stop::Fail`] on corruption or
    /// cancellation.
    fn value(&mut self, stream: &mut Reader<'a>, scope: Scope<'a>, depth: u32) -> Result<(), Stop> {
        self.meter.entries(1)?;
        let token = *stream.bytes.first().ok_or(HistoryError::Corrupt)?;
        if !matches!(token, OBJECT | ARRAY | PART | NATIVE_HOLE | JSON_HOLE) {
            let (end, _) = leaf(stream.bytes, 0).ok_or(HistoryError::Corrupt)?;
            let bytes = stream.take(end)?;
            return self.budget.append(&mut self.out.value, bytes, self.meter);
        }
        stream.take(1)?;
        let number = stream.number()?;
        match (token, scope) {
            (PART, Scope::Envelope(parts)) => {
                let part = *parts.get(number).ok_or(HistoryError::Corrupt)?;
                self.stream(part, Scope::Part, depth)
            }
            (NATIVE_HOLE, Scope::Row) => {
                self.array(number)?;
                let base = self.open(depth)?;
                while let Some(node) = self.scratch.chain.pop() {
                    self.child(0)?;
                    self.element(node.element, depth + 1)?;
                }
                self.close(base, false)
            }
            (JSON_HOLE, Scope::Row) => self.json(number),
            (OBJECT | ARRAY, _) => {
                let base = self.open(depth)?;
                for _ in 0..number {
                    let name = if token == OBJECT {
                        self.name(stream)?
                    } else {
                        0
                    };
                    self.child(name)?;
                    self.value(stream, scope, depth + 1)?;
                }
                self.close(base, token == OBJECT)
            }
            _ => Err(HistoryError::Corrupt.into()),
        }
    }

    /// Line up the nodes of the row's array under `binding` in [`ReplayScratch::chain`] and
    /// return its end.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the nodes do not fit and [`Stop::Fail`] on cancellation or
    /// when there is no such binding, array or node.
    fn array(&mut self, binding: usize) -> Result<Terminal, Stop> {
        if binding >= self.bindings {
            return Err(HistoryError::Corrupt.into());
        }
        let terminal = self.region.terminal(self.first_slot + binding)?;
        if terminal.node == NONE {
            return Err(HistoryError::Corrupt.into());
        }
        let chain = &mut self.scratch.chain;
        self.region
            .chain(terminal.node, chain, self.budget, self.meter)?;
        self.scratch.references += chain.len();
        Ok(terminal)
    }

    /// Bytes of interned string `id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when it is out of range or was not loaded.
    fn blob(&mut self, id: u32) -> Result<&'a [u8], HistoryError> {
        self.scratch.references += 1;
        let range = self.decoded.locate(self.region.blob(id)?)?;
        Ok(&self.decoded.content()[range])
    }

    /// Write the value held by interned stream `id`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::value`].
    fn stream(&mut self, id: u32, scope: Scope<'a>, depth: u32) -> Result<(), Stop> {
        let mut stream = Reader {
            bytes: self.blob(id)?,
            names: self.scratch.names.len(),
        };
        self.value(&mut stream, scope, depth)?;
        self.scratch.names.truncate(stream.names);
        if stream.bytes.is_empty() {
            Ok(())
        } else {
            Err(HistoryError::Corrupt.into())
        }
    }

    /// Write one shared native element.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::value`].
    fn element(&mut self, id: u32, depth: u32) -> Result<(), Stop> {
        self.scratch.references += 1;
        let pieces = self.region.element(id)?;
        if pieces[0] == NONE {
            self.stream(pieces[1], Scope::Part, depth)
        } else {
            self.stream(pieces[0], Scope::Envelope(&pieces[1..]), depth)
        }
    }

    /// Write the shared JSON string of `binding`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::value`].
    fn json(&mut self, binding: usize) -> Result<(), Stop> {
        let start = self.out.value.len();
        self.budget
            .fill(&mut self.out.value, LONG_HEADER, 0, self.meter)?;
        let terminal = self.array(binding)?;
        while let Some(node) = self.scratch.chain.pop() {
            self.meter.entries(1)?;
            let gap = self.blob(node.gap)?;
            self.append(gap)?;
            self.scratch.references += 1;
            let pieces = self.region.element(node.element)?;
            let mut envelope = Reader {
                bytes: if pieces[0] == NONE {
                    &[]
                } else {
                    self.blob(pieces[0])?
                },
                names: 0,
            };
            for part in &pieces[1..] {
                self.meter.entries(1)?;
                if pieces[0] != NONE {
                    let before = envelope.number()?;
                    self.append(envelope.take(before)?)?;
                }
                let part = self.blob(*part)?;
                self.append(part)?;
            }
            self.append(envelope.bytes)?;
        }
        let tail = self.blob(terminal.tail)?;
        self.append(tail)?;
        let text = start + LONG_HEADER;
        let len = self.out.value.len() - text;
        if len > SHORT_STRING_MAX {
            let len = to_u32(len)?;
            self.out.value[start] = LONG_STRING;
            self.out.value[start + 1..text].copy_from_slice(&len.to_le_bytes());
        } else {
            self.out.value.copy_within(text.., start + 1);
            self.out.value.truncate(start + 1 + len);
            self.out.value[start] = u8::try_from(len << 2 | 1).map_err(|_| Stop::Full)?;
        }
        Ok(())
    }

    /// Append `bytes` to the value.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when they do not fit and [`Stop::Fail`] on cancellation.
    fn append(&mut self, bytes: &[u8]) -> Result<(), Stop> {
        self.budget.append(&mut self.out.value, bytes, self.meter)
    }

    /// Read a field name and return its id in the row's dictionary.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::value`].
    fn name(&mut self, stream: &mut Reader<'a>) -> Result<u32, Stop> {
        let ReplayScratch {
            names,
            text,
            text_ends,
            index,
            ..
        } = &mut *self.scratch;
        if let Some(order) = stream.number()?.checked_sub(1) {
            let id = names.get(stream.names + order);
            return Ok(*id.ok_or(HistoryError::Corrupt)?);
        }
        let len = stream.number()?;
        let name = stream.take(len)?;
        let key = hash(0, name, self.meter)?;
        let mut at = NONE;
        let id = loop {
            let Some(id) = index.candidate(key, at, self.meter)? else {
                self.budget.append(text, name, self.meter)?;
                self.budget.reserve(text_ends, 1, self.meter)?;
                text_ends.push(to_u32(text.len())?);
                break index.insert(key, self.budget, self.meter)?;
            };
            let range = element_pieces(text_ends, id as usize).ok_or(HistoryError::Corrupt)?;
            if self.meter.same(&text[range], name)? {
                break id;
            }
            at = id;
        };
        self.budget.reserve(names, 1, self.meter)?;
        names.push(id);
        Ok(id)
    }

    /// Start a container inside `depth` others and return its marker for [`Self::close`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] past the nesting limit.
    fn open(&self, depth: u32) -> Result<(usize, usize), HistoryError> {
        if depth >= VARIANT_MAX_DEPTH {
            return Err(HistoryError::Corrupt);
        }
        Ok((self.scratch.children.len(), self.out.value.len()))
    }

    /// Record that a child under field `name` starts here.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit.
    fn child(&mut self, name: u32) -> Result<(), Stop> {
        let at = to_u32(self.out.value.len() - self.start)?;
        self.budget
            .reserve(&mut self.scratch.children, 1, self.meter)?;
        self.scratch.children.push((name, at));
        Ok(())
    }

    /// Put the header in front of the children written since `base`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit and [`Stop::Fail`] on cancellation.
    fn close(&mut self, base: (usize, usize), object: bool) -> Result<(), Stop> {
        let (first, start) = base;
        let count = self.scratch.children.len() - first;
        let end = self.out.value.len();
        let mut largest = 0;
        for (name, _) in &self.scratch.children[first..] {
            self.meter.entries(1)?;
            largest = largest.max(*name);
        }
        let id_width = if object { width(largest as usize) } else { 0 };
        let offset_width = width(end - start);
        let count_width = if count > usize::from(u8::MAX) { 4 } else { 1 };
        let header = 1 + count_width + count * id_width + (count + 1) * offset_width;
        self.budget
            .fill(&mut self.out.value, header, 0, self.meter)?;
        // ponytail: each enclosing container moves its children once, so a value nested d deep
        // is copied d times; size the headers in a first pass if deep values make that matter.
        let mut moved = end;
        while moved > start {
            let from = start.max(moved.saturating_sub(BYTE_INTERVAL));
            self.meter.bytes(moved - from)?;
            self.out.value.copy_within(from..moved, from + header);
            moved = from;
        }
        let large = u8::from(count_width == 4);
        let widths = bits(offset_width - 1);
        self.out.value[start] = if object {
            large << 6 | bits(id_width - 1) << 4 | widths << 2 | 2
        } else {
            large << 4 | widths << 2 | 3
        };
        let mut at = start + 1;
        at = write(&mut self.out.value, at, count, count_width);
        if object {
            for (name, _) in &self.scratch.children[first..] {
                self.meter.entries(1)?;
                at = write(&mut self.out.value, at, *name as usize, id_width);
            }
        }
        for (_, child) in &self.scratch.children[first..] {
            self.meter.entries(1)?;
            let offset = self.start + *child as usize - start;
            at = write(&mut self.out.value, at, offset, offset_width);
        }
        write(&mut self.out.value, at, end - start, offset_width);
        self.scratch.children.truncate(first);
        Ok(())
    }

    /// Write the row's dictionary, whose entries are in order of first use.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit and [`Stop::Fail`] on cancellation.
    fn dictionary(&mut self) -> Result<(), Stop> {
        let ReplayScratch {
            text, text_ends, ..
        } = &*self.scratch;
        let out = &mut self.out.metadata;
        let width = width(text.len().max(text_ends.len()));
        let mut at = out.len();
        let header = 1 + width * (text_ends.len() + 2);
        self.budget.fill(out, header, 0, self.meter)?;
        out[at] = bits(width - 1) << 6 | 1;
        at = write(out, at + 1, text_ends.len(), width);
        // The first offset is the zero already there.
        at += width;
        for end in text_ends {
            self.meter.entries(1)?;
            at = write(out, at, *end as usize, width);
        }
        self.budget.append(out, text, self.meter)
    }
}

/// Fewest bytes that hold `value`, which is below four gigabytes.
fn width(value: usize) -> usize {
    match value {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xff_ffff => 3,
        _ => 4,
    }
}

/// A width less one as header bits.
fn bits(width: usize) -> u8 {
    u8::try_from(width).unwrap_or(0)
}

/// Write the low `width` bytes of `value` at `at` and return the position after them.
fn write(out: &mut [u8], at: usize, value: usize, width: usize) -> usize {
    out[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
    at + width
}
