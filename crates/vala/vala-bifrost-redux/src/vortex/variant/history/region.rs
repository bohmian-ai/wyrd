//! Region storage: interned parts, prefix nodes, residual rows, and their exact reconstruction.
//!
//! A region shares exact bytes between the histories committed into it. A part is interned by
//! its representation and exact bytes. A prefix node is one message keyed by its parent node, its
//! representation, its literal bytes with the parts cut out, and the ids and positions of those
//! parts, so two histories share a node only when everything before it is byte-identical. A
//! committed row keeps its metadata id and its value with each history's message bytes cut out;
//! each cut is an endpoint naming the last node of that history.
//!
//! Every id is region-local. The [`Arena`] builds a region under one optional charge with
//! checkpoints, so a history that does not fit is rolled back without disturbing older ids; a
//! [`Store`] is the immutable content of a sealed region and checks every link it follows.

use std::hash::{DefaultHasher, Hasher};
use std::ops::Range;

use super::HistoryError;
use super::index::Index;
use super::json::Unescape;
use super::plan::{Kind, PartPlan, Plan, TextRef};
use super::work::{Charge, Refused, TrackedVec};

/// Marks a missing parent: the node is a history's first message.
pub(super) const NONE: u32 = u32::MAX;

/// Representation of JSON parts and nodes; a native one is its metadata id.
pub(super) const JSON: u32 = u32::MAX;

/// A byte range in a region's byte arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Span {
    /// First byte.
    pub(super) start: usize,
    /// One past the last byte.
    pub(super) end: usize,
}

impl Span {
    /// The range this span covers.
    pub(super) const fn range(self) -> Range<usize> {
        self.start..self.end
    }

    /// Covered bytes.
    pub(super) const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// One interned part.
#[derive(Clone, Copy, Debug)]
pub(super) struct Part {
    /// The part's exact recorded bytes.
    pub(super) bytes: Span,
    /// [`JSON`] or the metadata id the native bytes are read under.
    repr: u32,
    /// Recorded part type.
    pub(super) kind: Kind,
    /// The part's eligible texts in [`Store::texts`].
    texts: Span,
    /// Content hash.
    hash: u64,
}

/// One prefix node: a message after its parent.
#[derive(Clone, Copy, Debug)]
pub(super) struct Node {
    /// The previous message's node, or [`NONE`].
    pub(super) parent: u32,
    /// [`JSON`] or the metadata id the native bytes are read under.
    repr: u32,
    /// Messages up to and including this one.
    pub(super) depth: usize,
    /// Bytes of every message up to and including this one.
    pub(super) prefix_len: usize,
    /// The message's bytes with its parts cut out.
    lits: Span,
    /// The message's parts in [`Store::slots`].
    slots: Span,
    /// The message role's text, when it is a string.
    pub(super) role: Option<Span>,
    /// Content hash.
    hash: u64,
}

/// One part position inside a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot {
    /// Literal bytes of the node before this part.
    at: usize,
    /// The part's id.
    pub(super) part: u32,
}

/// One interned metadata dictionary.
#[derive(Clone, Copy, Debug)]
struct Meta {
    /// The exact metadata bytes.
    bytes: Span,
    /// Content hash.
    hash: u64,
}

/// One committed row.
#[derive(Clone, Copy, Debug)]
pub(super) struct Row {
    /// Input row index.
    pub(super) index: usize,
    /// The row's metadata dictionary id.
    meta: u32,
    /// The row value with every history's message bytes cut out.
    residual: Span,
    /// The row's endpoints in [`Store::endpoints`], in value order.
    endpoints: Span,
}

/// One committed history: where it was cut from its row and its last node.
#[derive(Clone, Copy, Debug)]
pub(super) struct Endpoint {
    /// History field index.
    pub(super) field: usize,
    /// The history's last message.
    pub(super) node: u32,
    /// Residual bytes of the row before the cut.
    at: usize,
}

/// A cut history field of a staged row.
#[derive(Clone, Debug)]
pub(super) struct Hole {
    /// History field index.
    pub(super) field: usize,
    /// The history's last node.
    pub(super) node: u32,
    /// The message bytes cut out of the row value.
    pub(super) range: Range<usize>,
}

/// The content of one region.
#[derive(Debug, Default)]
pub(super) struct Store {
    /// Every stored byte: parts, literals, roles, decoded texts, metadata and residuals.
    bytes: TrackedVec<u8>,
    /// Interned parts by id.
    parts: TrackedVec<Part>,
    /// Eligible text spans of every part, grouped by part.
    texts: TrackedVec<Span>,
    /// Prefix nodes by id; a parent always has a smaller id.
    nodes: TrackedVec<Node>,
    /// Part positions of every node, grouped by node.
    slots: TrackedVec<Slot>,
    /// Interned metadata dictionaries by id.
    metas: TrackedVec<Meta>,
    /// Committed rows in input order.
    rows: TrackedVec<Row>,
    /// Endpoints of every committed row, grouped by row.
    endpoints: TrackedVec<Endpoint>,
}

/// Lengths of every store buffer, for rollback.
#[derive(Clone, Copy, Debug)]
pub(super) struct Mark {
    /// Arena length.
    bytes: usize,
    /// Part count.
    parts: usize,
    /// Text count.
    texts: usize,
    /// Node count.
    nodes: usize,
    /// Slot count.
    slots: usize,
    /// Metadata count.
    metas: usize,
    /// Row count.
    rows: usize,
    /// Endpoint count.
    endpoints: usize,
}

/// A content hasher, or a constant when collisions are forced.
struct Digest(Option<DefaultHasher>);

impl Digest {
    /// A fresh digest; `collide` makes every digest zero.
    fn new(collide: bool) -> Self {
        Self((!collide).then(DefaultHasher::new))
    }

    /// Feed `bytes`.
    fn bytes(&mut self, bytes: &[u8]) {
        if let Some(hasher) = &mut self.0 {
            hasher.write(bytes);
        }
    }

    /// Feed `value`.
    fn number(&mut self, value: usize) {
        if let Some(hasher) = &mut self.0 {
            hasher.write_usize(value);
        }
    }

    /// The digest.
    fn finish(&self) -> u64 {
        self.0.as_ref().map_or(0, Hasher::finish)
    }
}

/// The literal segments of `chunk` around its `parts`, in order.
fn literals<'s>(
    source: &'s [u8],
    chunk: &Range<usize>,
    parts: &'s [PartPlan],
) -> impl Iterator<Item = &'s [u8]> + 's {
    let start = chunk.start;
    let end = chunk.end;
    let bounds = parts.iter().map(|part| (part.start, part.end));
    let mut from = start;
    bounds
        .map(Some)
        .chain(std::iter::once(None))
        .map(move |bound| {
            let (until, next) = bound.unwrap_or((end, end));
            let segment = &source[from..until];
            from = next;
            segment
        })
}

/// A region under construction under one optional charge.
#[derive(Debug)]
pub(super) struct Arena {
    /// The optional charge every buffer below spends.
    pub(super) charge: Charge,
    /// The content.
    store: Store,
    /// Part lookup.
    parts: Index,
    /// Node lookup.
    nodes: Index,
    /// Metadata lookup.
    metas: Index,
}

impl Arena {
    /// An empty arena; nothing is allocated before the first interning.
    pub(super) fn new(charge: Charge) -> Self {
        Self {
            charge,
            store: Store::default(),
            parts: Index::default(),
            nodes: Index::default(),
            metas: Index::default(),
        }
    }

    /// The current lengths, for [`Self::rollback`].
    pub(super) fn mark(&self) -> Mark {
        let store = &self.store;
        Mark {
            bytes: store.bytes.len(),
            parts: store.parts.len(),
            texts: store.texts.len(),
            nodes: store.nodes.len(),
            slots: store.slots.len(),
            metas: store.metas.len(),
            rows: store.rows.len(),
            endpoints: store.endpoints.len(),
        }
    }

    /// Forget everything added after `mark`, newest first; capacity stays charged.
    pub(super) fn rollback(&mut self, mark: Mark) {
        let store = &mut self.store;
        let ids = |from: usize, to: usize| (from..to).rev().filter_map(|id| u32::try_from(id).ok());
        for id in ids(mark.parts, store.parts.len()) {
            self.parts.remove(store.parts[id as usize].hash, id);
        }
        for id in ids(mark.nodes, store.nodes.len()) {
            self.nodes.remove(store.nodes[id as usize].hash, id);
        }
        for id in ids(mark.metas, store.metas.len()) {
            self.metas.remove(store.metas[id as usize].hash, id);
        }
        store.bytes.truncate(mark.bytes);
        store.parts.truncate(mark.parts);
        store.texts.truncate(mark.texts);
        store.nodes.truncate(mark.nodes);
        store.slots.truncate(mark.slots);
        store.metas.truncate(mark.metas);
        store.rows.truncate(mark.rows);
        store.endpoints.truncate(mark.endpoints);
    }

    /// Append `bytes` to the arena.
    fn store_bytes(&mut self, bytes: &[u8]) -> Result<Span, Refused> {
        let start = self.store.bytes.len();
        self.store
            .bytes
            .extend_from_slice(&mut self.charge, bytes)?;
        Ok(Span {
            start,
            end: self.store.bytes.len(),
        })
    }

    /// Append the text `text` of `source`, unescaped, to the arena.
    fn store_text(&mut self, source: &[u8], text: TextRef) -> Result<Span, Refused> {
        let raw = &source[text.range()];
        if !text.escaped {
            return self.store_bytes(raw);
        }
        let start = self.store.bytes.len();
        self.store
            .bytes
            .extend_bounded(&mut self.charge, raw.len(), Unescape::new(raw))?;
        Ok(Span {
            start,
            end: self.store.bytes.len(),
        })
    }

    /// The id of the metadata `bytes`, interning it when new.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the new entry cannot be admitted.
    pub(super) fn intern_meta(&mut self, bytes: &[u8], collide: bool) -> Result<u32, Refused> {
        let mut digest = Digest::new(collide);
        digest.bytes(bytes);
        let hash = digest.finish();
        let (store, charge) = (&self.store, &self.charge);
        let found = self.metas.find(hash, |id| {
            let meta = store.metas[id as usize];
            meta.hash == hash && {
                charge.record(|observed| observed.byte_comparisons += 1);
                &store.bytes[meta.bytes.range()] == bytes
            }
        });
        if let Some(id) = found {
            return Ok(id);
        }
        let id = new_id(self.store.metas.len())?;
        self.ensure(Lookup::Metas)?;
        let span = self.store_bytes(bytes)?;
        self.store
            .metas
            .push(&mut self.charge, Meta { bytes: span, hash })?;
        self.metas.insert(hash, id);
        Ok(id)
    }

    /// The id of the part `part` of `source` under `repr`, interning it when new.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the new entry cannot be admitted.
    pub(super) fn intern_part(
        &mut self,
        repr: u32,
        source: &[u8],
        part: PartPlan,
        texts: &[TextRef],
        collide: bool,
    ) -> Result<u32, Refused> {
        let bytes = &source[part.start..part.end];
        let mut digest = Digest::new(collide);
        digest.number(repr as usize);
        digest.bytes(bytes);
        let hash = digest.finish();
        let (store, charge) = (&self.store, &self.charge);
        let found = self.parts.find(hash, |id| {
            let stored = store.parts[id as usize];
            stored.hash == hash && stored.repr == repr && {
                charge.record(|observed| observed.byte_comparisons += 1);
                &store.bytes[stored.bytes.range()] == bytes
            }
        });
        if let Some(id) = found {
            return Ok(id);
        }
        let id = new_id(self.store.parts.len())?;
        self.ensure(Lookup::Parts)?;
        let span = self.store_bytes(bytes)?;
        let first_text = self.store.texts.len();
        for text in texts {
            let stored = if text.escaped {
                self.store_text(source, *text)?
            } else {
                Span {
                    start: span.start + (text.start - part.start),
                    end: span.start + (text.end - part.start),
                }
            };
            self.store.texts.push(&mut self.charge, stored)?;
        }
        let stored = Part {
            bytes: span,
            repr,
            kind: part.kind,
            texts: Span {
                start: first_text,
                end: self.store.texts.len(),
            },
            hash,
        };
        self.store.parts.push(&mut self.charge, stored)?;
        self.parts.insert(hash, id);
        Ok(id)
    }

    /// The id of the message `plan` describes after `parent`, interning it when new.
    ///
    /// `plan.ids` holds the interned ids of the message's parts.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the new entry cannot be admitted.
    pub(super) fn intern_node(
        &mut self,
        parent: u32,
        repr: u32,
        source: &[u8],
        plan: &Plan,
        collide: bool,
    ) -> Result<u32, Refused> {
        let parts = &plan.parts[..];
        let mut digest = Digest::new(collide);
        digest.number(parent as usize);
        digest.number(repr as usize);
        let mut lits_len = 0;
        for segment in literals(source, &plan.chunk, parts) {
            digest.bytes(segment);
            lits_len += segment.len();
        }
        let slots = slot_positions(&plan.chunk, parts, &plan.ids);
        for slot in slots.clone() {
            digest.number(slot.at);
            digest.number(slot.part as usize);
        }
        let hash = digest.finish();
        let (store, charge) = (&self.store, &self.charge);
        let found = self.nodes.find(hash, |id| {
            let node = store.nodes[id as usize];
            if node.hash != hash
                || node.parent != parent
                || node.repr != repr
                || node.lits.len() != lits_len
                || node.slots.len() != parts.len()
            {
                return false;
            }
            charge.record(|observed| observed.byte_comparisons += 1);
            let mut stored = &store.bytes[node.lits.range()];
            literals(source, &plan.chunk, parts).all(|segment| {
                let Some((head, rest)) = stored.split_at_checked(segment.len()) else {
                    return false;
                };
                stored = rest;
                head == segment
            }) && store.slots[node.slots.range()]
                .iter()
                .copied()
                .eq(slots.clone())
        });
        if let Some(id) = found {
            return Ok(id);
        }
        let (depth, prefix) = match self.store.nodes.get(parent as usize) {
            Some(node) => (node.depth, node.prefix_len),
            None => (0, 0),
        };
        let id = new_id(self.store.nodes.len())?;
        self.ensure(Lookup::Nodes)?;
        let start = self.store.bytes.len();
        self.store.bytes.reserve(&mut self.charge, lits_len)?;
        for segment in literals(source, &plan.chunk, parts) {
            self.store
                .bytes
                .extend_from_slice(&mut self.charge, segment)?;
        }
        let lits = Span {
            start,
            end: self.store.bytes.len(),
        };
        let first_slot = self.store.slots.len();
        self.store.slots.reserve(&mut self.charge, parts.len())?;
        for position in slots {
            self.store.slots.push(&mut self.charge, position)?;
        }
        let role = plan
            .role
            .map(|role| self.store_text(source, role))
            .transpose()?;
        let node = Node {
            parent,
            repr,
            depth: depth + 1,
            prefix_len: prefix + plan.chunk.len(),
            lits,
            slots: Span {
                start: first_slot,
                end: self.store.slots.len(),
            },
            role,
            hash,
        };
        self.store.nodes.push(&mut self.charge, node)?;
        self.nodes.insert(hash, id);
        Ok(id)
    }

    /// Make room in `lookup` for one more entry.
    fn ensure(&mut self, lookup: Lookup) -> Result<(), Refused> {
        let store = &self.store;
        let (index, existing) = match lookup {
            Lookup::Parts => (&mut self.parts, store.parts.len()),
            Lookup::Nodes => (&mut self.nodes, store.nodes.len()),
            Lookup::Metas => (&mut self.metas, store.metas.len()),
        };
        index.ensure(&mut self.charge, existing, |id| match lookup {
            Lookup::Parts => store.parts[id as usize].hash,
            Lookup::Nodes => store.nodes[id as usize].hash,
            Lookup::Metas => store.metas[id as usize].hash,
        })
    }

    /// Commit `row`: its residual value and one endpoint per hole, holes in value order.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the row cannot be admitted; the caller rolls it back.
    pub(super) fn finalize(
        &mut self,
        row: usize,
        meta: u32,
        value: &[u8],
        holes: &[Option<Hole>; 2],
    ) -> Result<(), Refused> {
        let cut: usize = holes.iter().flatten().map(|hole| hole.range.len()).sum();
        let start = self.store.bytes.len();
        self.store
            .bytes
            .reserve(&mut self.charge, value.len() - cut)?;
        self.store
            .endpoints
            .reserve(&mut self.charge, holes.len())?;
        let first_endpoint = self.store.endpoints.len();
        let mut from = 0;
        for hole in holes.iter().flatten() {
            self.store
                .bytes
                .extend_from_slice(&mut self.charge, &value[from..hole.range.start])?;
            let endpoint = Endpoint {
                field: hole.field,
                node: hole.node,
                at: self.store.bytes.len() - start,
            };
            self.store.endpoints.push(&mut self.charge, endpoint)?;
            from = hole.range.end;
        }
        self.store
            .bytes
            .extend_from_slice(&mut self.charge, &value[from..])?;
        let record = Row {
            index: row,
            meta,
            residual: Span {
                start,
                end: self.store.bytes.len(),
            },
            endpoints: Span {
                start: first_endpoint,
                end: self.store.endpoints.len(),
            },
        };
        self.store.rows.push(&mut self.charge, record)
    }

    /// Free the lookups, leaving the charge covering exactly the content.
    pub(super) fn into_store(self) -> (Charge, Store) {
        let Self {
            mut charge,
            store,
            parts,
            nodes,
            metas,
        } = self;
        parts.release(&mut charge);
        nodes.release(&mut charge);
        metas.release(&mut charge);
        (charge, store)
    }
}

/// Which lookup an entry joins.
#[derive(Clone, Copy, Debug)]
enum Lookup {
    /// Parts.
    Parts,
    /// Nodes.
    Nodes,
    /// Metadata.
    Metas,
}

/// The slot of each part of `chunk`: literal bytes before it and its id.
fn slot_positions<'p>(
    chunk: &Range<usize>,
    parts: &'p [PartPlan],
    ids: &'p [u32],
) -> impl Iterator<Item = Slot> + Clone + 'p {
    let start = chunk.start;
    parts.iter().zip(ids).scan(0, move |cut, (part, id)| {
        let at = part.start - start - *cut;
        *cut += part.end - part.start;
        Some(Slot { at, part: *id })
    })
}

/// The region-local id of a new entry at `index`, below [`NONE`].
///
/// # Errors
///
/// Returns [`Refused`] when the region cannot address another entry.
fn new_id(index: usize) -> Result<u32, Refused> {
    u32::try_from(index)
        .ok()
        .filter(|id| *id < NONE)
        .ok_or(Refused {
            requested: usize::MAX,
        })
}

impl Store {
    /// Interned parts.
    pub(super) fn part_count(&self) -> usize {
        self.parts.len()
    }

    /// Node `id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when no such node exists.
    pub(super) fn node(&self, region: usize, id: u32) -> Result<&Node, HistoryError> {
        self.nodes.get(id as usize).ok_or(HistoryError::Corrupt {
            region,
            detail: "missing node",
        })
    }

    /// The validated parent of node `id`, or `None` at a history's first message.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the link does not point to a shorter, older prefix.
    pub(super) fn parent(&self, region: usize, id: u32) -> Result<Option<u32>, HistoryError> {
        let node = self.node(region, id)?;
        if node.parent == NONE {
            return if node.depth == 1 && node.prefix_len == self.chunk_len(node) {
                Ok(None)
            } else {
                Err(corrupt(region, "first message has a prefix"))
            };
        }
        let parent = self.node(region, node.parent)?;
        let consistent = node.parent < id
            && parent.depth + 1 == node.depth
            && parent.prefix_len.checked_add(self.chunk_len(node)) == Some(node.prefix_len);
        consistent
            .then_some(Some(node.parent))
            .ok_or(corrupt(region, "parent link"))
    }

    /// Bytes of the message `node` itself.
    fn chunk_len(&self, node: &Node) -> usize {
        let parts: usize = self
            .slots
            .get(node.slots.range())
            .unwrap_or_default()
            .iter()
            .filter_map(|slot| self.parts.get(slot.part as usize))
            .map(|part| part.bytes.len())
            .sum();
        node.lits.len() + parts
    }

    /// The slots of `node`.
    pub(super) fn slots_of(&self, node: &Node) -> &[Slot] {
        self.slots.get(node.slots.range()).unwrap_or_default()
    }

    /// Part `id`.
    pub(super) fn part(&self, id: u32) -> Option<&Part> {
        self.parts.get(id as usize)
    }

    /// The eligible text spans of `part`.
    pub(super) fn texts_of(&self, part: &Part) -> &[Span] {
        self.texts.get(part.texts.range()).unwrap_or_default()
    }

    /// The stored text at `span`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the span is out of range or not UTF-8.
    pub(super) fn text(&self, region: usize, span: Span) -> Result<&str, HistoryError> {
        self.bytes
            .get(span.range())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .ok_or(corrupt(region, "text"))
    }

    /// Committed rows in input order.
    pub(super) fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The committed record of input `row`.
    pub(super) fn row(&self, row: usize) -> Option<&Row> {
        self.rows
            .binary_search_by_key(&row, |record| record.index)
            .ok()
            .map(|index| &self.rows[index])
    }

    /// The endpoints of `row`.
    pub(super) fn endpoints_of(&self, row: &Row) -> &[Endpoint] {
        self.endpoints
            .get(row.endpoints.range())
            .unwrap_or_default()
    }

    /// The metadata bytes of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the dictionary is missing.
    pub(super) fn metadata(&self, region: usize, row: &Row) -> Result<&[u8], HistoryError> {
        self.metas
            .get(row.meta as usize)
            .and_then(|meta| self.bytes.get(meta.bytes.range()))
            .ok_or(corrupt(region, "metadata"))
    }

    /// The reconstructed length of the value of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when an endpoint names no node.
    pub(super) fn value_len(&self, region: usize, row: &Row) -> Result<usize, HistoryError> {
        self.endpoints_of(row)
            .iter()
            .try_fold(row.residual.len(), |total, endpoint| {
                Ok(total + self.node(region, endpoint.node)?.prefix_len)
            })
    }

    /// Append the reconstructed value of `row` to `out`, which has room for it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when any stored link or length is inconsistent, and
    /// [`HistoryError::Resource`] when `out` lacks the room.
    pub(super) fn write_value(
        &self,
        region: usize,
        row: &Row,
        out: &mut TrackedVec<u8>,
        charge: &mut Charge,
    ) -> Result<(), HistoryError> {
        let residual = self
            .bytes
            .get(row.residual.range())
            .ok_or(corrupt(region, "residual"))?;
        let mut from = 0;
        for endpoint in self.endpoints_of(row) {
            let before = residual
                .get(from..endpoint.at)
                .ok_or(corrupt(region, "endpoint"))?;
            out.extend_from_slice(charge, before)?;
            let len = self.node(region, endpoint.node)?.prefix_len;
            let start = out.len();
            out.extend_filled(charge, len, 0)?;
            self.fill(region, endpoint.node, &mut out[start..])?;
            from = endpoint.at;
        }
        out.extend_from_slice(charge, residual.get(from..).unwrap_or_default())?;
        Ok(())
    }

    /// Write the history ending at `node` into `hole`, last message first.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when a link or length disagrees with `hole`.
    fn fill(&self, region: usize, node: u32, hole: &mut [u8]) -> Result<(), HistoryError> {
        let mut current = Some(node);
        let mut end = hole.len();
        while let Some(id) = current {
            let node = self.node(region, id)?;
            if node.prefix_len != end {
                return Err(corrupt(region, "prefix length"));
            }
            let parent = self.parent(region, id)?;
            let start = end - self.chunk_len(node);
            let out = &mut hole[start..end];
            let lits = self
                .bytes
                .get(node.lits.range())
                .ok_or(corrupt(region, "literals"))?;
            let (mut written, mut used) = (0, 0);
            for slot in self.slots_of(node) {
                let part = self.part(slot.part).ok_or(corrupt(region, "part"))?;
                let bytes = self
                    .bytes
                    .get(part.bytes.range())
                    .ok_or(corrupt(region, "part"))?;
                let literal = lits.get(used..slot.at).ok_or(corrupt(region, "slot"))?;
                out[written..written + literal.len()].copy_from_slice(literal);
                written += literal.len();
                out[written..written + bytes.len()].copy_from_slice(bytes);
                written += bytes.len();
                used = slot.at;
            }
            let rest = lits.get(used..).unwrap_or_default();
            out[written..].copy_from_slice(rest);
            end = start;
            current = parent;
        }
        if end == 0 {
            Ok(())
        } else {
            Err(corrupt(region, "history length"))
        }
    }

    /// Point the parent of node `id` at itself.
    #[cfg(test)]
    pub(super) fn invalidate_parent(&mut self, id: u32) {
        if let Some(node) = self.nodes.get_mut(id as usize) {
            node.parent = id;
        }
    }
}

/// A corruption of `region` found at `detail`.
const fn corrupt(region: usize, detail: &'static str) -> HistoryError {
    HistoryError::Corrupt { region, detail }
}
