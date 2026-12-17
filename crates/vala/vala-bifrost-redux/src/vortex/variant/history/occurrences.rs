//! Reading every eligible text occurrence with its original coordinates.
//!
//! Committed histories are walked lazily from region storage, last message first, without
//! allocating; a damaged stored range fails the item with [`HistoryError::Corrupt`] instead of
//! hiding occurrences. Canonical rows are parsed by the same message parser encoding uses, in one
//! charged pass before the first item, so a value yields the same occurrences whether or not it
//! was shared. Cancellation is checked at the start, before every canonical row, once per part
//! read in either pass, and before every item the iterator yields.
//!
//! Text that needed unescaping is decoded into a charged buffer the work lends to the items. The
//! items borrow it for as long as the work stays borrowed, so it outlives the iterator: it stays
//! charged and counted in [`HistoryWork::held_bytes`] until the work's next exclusive use — an
//! encode, decode or occurrence read — or until the work drops.

use super::binding::{HistoryBinding, LogicalField};
use super::json::Unescape;
use super::plan::{Kind, Messages, Plan, Stop, TextRef, history_fields_for};
use super::region::{Endpoint, Node, Part, Row, Span};
use super::work::{Charge, HistoryWork, TrackedVec};
use super::{HistoryError, HistoryRegion, Sealed};

/// One eligible text in its original coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Occurrence<'a> {
    /// Input row.
    pub row: usize,
    /// History field name.
    pub field: &'static str,
    /// The message role, when it is a string.
    pub role: Option<&'a str>,
    /// The part type: `text` or `tool_call_response`.
    pub kind: &'static str,
    /// Message index within the history.
    pub message: usize,
    /// Part index within the message.
    pub part: usize,
    /// The unescaped text.
    pub text: &'a str,
}

/// Where a canonical occurrence's text lives.
#[derive(Clone, Copy, Debug)]
enum Loc {
    /// Bytes of the retained row value.
    Input(Span),
    /// Bytes of the decoded text the work lends.
    Escaped(Span),
}

/// One occurrence of a canonical row.
#[derive(Clone, Copy, Debug)]
struct Hit {
    /// Input row.
    row: usize,
    /// History logical field.
    field: LogicalField,
    /// The message role.
    role: Option<Loc>,
    /// The part type.
    kind: Kind,
    /// Message index.
    message: usize,
    /// Part index.
    part: usize,
    /// The text.
    text: Loc,
}

/// Position of the lazy walk over committed histories.
#[derive(Clone, Copy, Debug, Default)]
struct Walk {
    /// Index into the sealed regions.
    region: usize,
    /// Index into the region's rows.
    row: usize,
    /// Index into the row's endpoints.
    endpoint: usize,
    /// The node being read, or `None` before the endpoint's last node.
    node: Option<u32>,
    /// Slot within the node.
    slot: usize,
    /// Text within the slot's part.
    text: usize,
}

/// Every occurrence of a region: committed histories, then canonical rows.
#[derive(Debug)]
pub struct Occurrences<'a> {
    /// The encoded batch.
    history: &'a HistoryRegion,
    /// The read's work, lending decoded text and carrying the cancellation token.
    work: &'a HistoryWork,
    /// Parts read so far, for cancellation.
    parts: usize,
    /// Committed walk position.
    walk: Walk,
    /// Canonical occurrences, charged to `charge`.
    hits: TrackedVec<Hit>,
    /// Next canonical occurrence.
    next_hit: usize,
    /// Whether an error ended the read.
    failed: bool,
    /// The charge covering `hits`, released when the read drops.
    _charge: Charge,
}

impl HistoryRegion {
    /// Read every eligible occurrence, charging required scratch to `work`.
    ///
    /// Decoded canonical text stays lent by `work` after the iterator drops, until the work's
    /// next exclusive use or its drop.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when the grant cannot cover reading the canonical rows,
    /// and [`HistoryError::Cancelled`] when the caller cancels before or during that pass, checked
    /// before every canonical row whether or not it holds parts. Each
    /// item fails with [`HistoryError::Corrupt`] when stored links or ranges are inconsistent and
    /// with [`HistoryError::Cancelled`] once the caller cancels; the read ends after its first
    /// error.
    pub fn occurrences<'a>(
        &'a self,
        work: &'a mut HistoryWork,
    ) -> Result<Occurrences<'a>, HistoryError> {
        let (mut text_charge, mut text) = work.begin_escapes();
        work.check_cancelled(0)?;
        let mut charge = work.charge("history occurrence read");
        let mut hits = TrackedVec::new();
        let mut parts = 0;
        if let Some((metadata, values)) = &self.input {
            let mut plan = Plan::new(work.charge("history read scratch"));
            let mut read = Read {
                work,
                parts: &mut parts,
                plan: &mut plan,
                hits: &mut hits,
                charge: &mut charge,
                text: &mut text,
                text_charge: &mut text_charge,
            };
            for row in (0..self.rows).filter(|row| self.coded(*row).is_none()) {
                read.work.before_canonical_row(row, *read.parts)?;
                let (meta, value) = (metadata.value(row), values.value(row));
                for (field_tag, found) in history_fields_for(meta, value, &self.binding)
                    .into_iter()
                    .enumerate()
                {
                    let Some(range_and_form) = found else {
                        continue;
                    };
                    let Some(field) = u8::try_from(field_tag)
                        .ok()
                        .and_then(LogicalField::from_tag)
                    else {
                        continue;
                    };
                    let (range, form) = range_and_form;
                    let (first, decoded) = (read.hits.len(), read.text.len());
                    match read.field(row, field, form, meta, value, range.start..range.end) {
                        Ok(()) => {}
                        Err(Stop::Unsupported) => {
                            read.hits.truncate(first);
                            read.text.truncate(decoded);
                        }
                        Err(Stop::Refused(refused)) => return Err(refused.into()),
                        Err(Stop::Failed(error)) => return Err(error),
                    }
                }
            }
        }
        work.lend_escapes((text_charge, text));
        Ok(Occurrences {
            history: self,
            work,
            parts,
            walk: Walk::default(),
            hits,
            next_hit: 0,
            failed: false,
            _charge: charge,
        })
    }
}

/// The charged state of the canonical pass.
struct Read<'r> {
    /// The read's work, carrying the cancellation token.
    work: &'r HistoryWork,
    /// Parts read so far, for cancellation.
    parts: &'r mut usize,
    /// Message scratch.
    plan: &'r mut Plan,
    /// Collected occurrences.
    hits: &'r mut TrackedVec<Hit>,
    /// Charge of `hits`.
    charge: &'r mut Charge,
    /// Decoded text.
    text: &'r mut TrackedVec<u8>,
    /// Charge of `text`.
    text_charge: &'r mut Charge,
}

impl Read<'_> {
    /// Collect the occurrences of history `field` at `range` of the canonical row `value`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the history is not supported, [`Stop::Refused`] when
    /// scratch cannot be admitted, and [`Stop::Failed`] when the caller cancelled.
    fn field(
        &mut self,
        row: usize,
        field: LogicalField,
        form: super::plan::Form,
        meta: &[u8],
        value: &[u8],
        range: std::ops::Range<usize>,
    ) -> Result<(), Stop> {
        let base = range.start;
        let source = &value[range];
        let mut messages = Messages::open(form, meta, source).ok_or(Stop::Unsupported)?;
        let mut message = 0;
        while messages.next(self.plan)? {
            let role = match self.plan.role {
                Some(role) => Some(self.locate(source, base, role)?),
                None => None,
            };
            for index in 0..self.plan.parts.len() {
                *self.parts += 1;
                self.work.check_cancelled(*self.parts)?;
                let part = self.plan.parts[index];
                for at in part.texts.0..part.texts.1 {
                    let text = self.locate(source, base, self.plan.texts[at])?;
                    let hit = Hit {
                        row,
                        field,
                        role,
                        kind: part.kind,
                        message,
                        part: index,
                        text,
                    };
                    self.hits.push(self.charge, hit).map_err(Stop::Refused)?;
                }
            }
            message += 1;
        }
        Ok(())
    }

    /// Where `text` of `source`, which starts at `base` in its row, can be read unescaped.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Refused`] when the decoded text cannot be admitted.
    fn locate(&mut self, source: &[u8], base: usize, text: TextRef) -> Result<Loc, Stop> {
        if !text.escaped {
            return Ok(Loc::Input(Span {
                start: base + text.start,
                end: base + text.end,
            }));
        }
        let raw = &source[text.range()];
        let start = self.text.len();
        self.text
            .extend_bounded(self.text_charge, raw.len(), Unescape::new(raw))
            .map_err(Stop::Refused)?;
        Ok(Loc::Escaped(Span {
            start,
            end: self.text.len(),
        }))
    }
}

impl<'a> Occurrences<'a> {
    /// The next occurrence of a committed history, or `None` once every one was read.
    ///
    /// # Errors
    ///
    /// The item fails with [`HistoryError::Corrupt`] when a stored endpoint, link or range is
    /// inconsistent, including an endpoint naming no node, and with [`HistoryError::Cancelled`]
    /// once the caller cancels, checked once per part read.
    fn committed(&mut self) -> Option<Result<Occurrence<'a>, HistoryError>> {
        let history: &'a HistoryRegion = self.history;
        loop {
            let sealed: &'a Sealed = history.regions.get(self.walk.region)?;
            let store = &sealed.store;
            let Some(row) = store.rows().get(self.walk.row) else {
                self.walk = Walk {
                    region: self.walk.region + 1,
                    ..Walk::default()
                };
                continue;
            };
            let endpoints = match store.endpoints_of(sealed.number, row) {
                Ok(endpoints) => endpoints,
                Err(error) => return Some(Err(error)),
            };
            let Some(endpoint) = endpoints.get(self.walk.endpoint) else {
                self.walk = Walk {
                    region: self.walk.region,
                    row: self.walk.row + 1,
                    ..Walk::default()
                };
                continue;
            };
            let id = *self.walk.node.get_or_insert(endpoint.node);
            let node = match store.node(sealed.number, id) {
                Ok(node) => node,
                Err(error) => return Some(Err(error)),
            };
            let slots = match store.slots_of(sealed.number, node) {
                Ok(slots) => slots,
                Err(error) => return Some(Err(error)),
            };
            if let Some(slot) = slots.get(self.walk.slot) {
                let Some(part) = store.part(slot.part) else {
                    return Some(Err(HistoryError::Corrupt {
                        region: sealed.number,
                        detail: "part",
                    }));
                };
                if self.walk.text == 0 {
                    self.parts += 1;
                    if let Err(error) = self.work.check_cancelled(self.parts) {
                        return Some(Err(error));
                    }
                }
                let texts = match store.texts_of(sealed.number, part) {
                    Ok(texts) => texts,
                    Err(error) => return Some(Err(error)),
                };
                if let Some(span) = texts.get(self.walk.text) {
                    self.walk.text += 1;
                    let text = Committed {
                        binding: &history.binding,
                        sealed,
                        row,
                        endpoint,
                        node,
                        part,
                    };
                    return Some(text.occurrence(self.walk.slot, *span));
                }
                self.walk.slot += 1;
                self.walk.text = 0;
                continue;
            }
            match store.parent(sealed.number, id) {
                Ok(Some(parent)) => self.walk.node = Some(parent),
                Ok(None) => {
                    self.walk.endpoint += 1;
                    self.walk.node = None;
                }
                Err(error) => return Some(Err(error)),
            }
            self.walk.slot = 0;
            self.walk.text = 0;
        }
    }

    /// The canonical text at `loc` of `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the located bytes are missing or not UTF-8.
    fn resolve(&self, row: usize, loc: Loc) -> Result<&'a str, HistoryError> {
        let work: &'a HistoryWork = self.work;
        let bytes = match loc {
            Loc::Input(span) => self
                .history
                .input
                .as_ref()
                .and_then(|(_, values)| values.value(row).get(span.range())),
            Loc::Escaped(span) => work.escaped_text().get(span.range()),
        };
        bytes
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .ok_or(HistoryError::Input {
                detail: "canonical text is not UTF-8",
            })
    }

    /// The next occurrence of a canonical row, or `None` once every one was read.
    ///
    /// # Errors
    ///
    /// The item fails with [`HistoryError::Input`] when a located text is missing or not UTF-8.
    fn canonical(&mut self) -> Option<Result<Occurrence<'a>, HistoryError>> {
        let hit = *self.hits.get(self.next_hit)?;
        self.next_hit += 1;
        Some(self.hit(hit))
    }

    /// The occurrence `hit` with its texts resolved.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when a located text is missing or not UTF-8.
    fn hit(&self, hit: Hit) -> Result<Occurrence<'a>, HistoryError> {
        Ok(Occurrence {
            row: hit.row,
            field: hit.field.name(),
            role: hit
                .role
                .map(|role| self.resolve(hit.row, role))
                .transpose()?,
            kind: hit.kind.name(),
            message: hit.message,
            part: hit.part,
            text: self.resolve(hit.row, hit.text)?,
        })
    }
}

/// One committed part with eligible text, and where it was reached.
struct Committed<'a> {
    /// Binding governing the region.
    binding: &'a HistoryBinding,
    /// The part's region.
    sealed: &'a Sealed,
    /// The committed row.
    row: &'a Row,
    /// The history's endpoint.
    endpoint: &'a Endpoint,
    /// The message node.
    node: &'a Node,
    /// The part.
    part: &'a Part,
}

impl<'a> Committed<'a> {
    /// The occurrence of the text at `span` of the part in `slot`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the field, node depth, or stored text is invalid.
    fn occurrence(&self, slot: usize, span: Span) -> Result<Occurrence<'a>, HistoryError> {
        let (store, region) = (&self.sealed.store, self.sealed.number);
        let logical_field = u8::try_from(self.endpoint.field)
            .ok()
            .and_then(LogicalField::from_tag)
            .filter(|field| self.binding.contains_logical_field(*field))
            .ok_or(HistoryError::Corrupt {
                region,
                detail: "field",
            })?;
        Ok(Occurrence {
            row: self.row.index,
            field: logical_field.name(),
            role: self
                .node
                .role
                .map(|role| store.text(region, role))
                .transpose()?,
            kind: self.part.kind.name(),
            message: self
                .node
                .depth
                .checked_sub(1)
                .ok_or(HistoryError::Corrupt {
                    region,
                    detail: "node depth",
                })?,
            part: slot,
            text: store.text(region, span)?,
        })
    }
}

impl<'a> Iterator for Occurrences<'a> {
    type Item = Result<Occurrence<'a>, HistoryError>;

    /// The next occurrence; the read ends after the first error.
    ///
    /// Cancellation is checked before every item, so a read resumed after the caller cancelled
    /// fails with [`HistoryError::Cancelled`] even inside a part with several texts.
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = match self.work.check_cancelled(self.parts) {
            Ok(()) => self.committed().or_else(|| self.canonical()),
            Err(error) => Some(Err(error)),
        };
        self.failed = matches!(item, Some(Err(_)));
        item
    }
}
