//! Encoding a trace batch's histories into regions under the caller grant.
//!
//! Rows are committed one at a time. A row stages its parts and messages into the open region,
//! then takes its optional final reservation for the residual row. When a non-empty region cannot
//! admit a row's staging, the row is rolled back, the region is sealed and the row is retried once
//! in a fresh region. A row whose staging does not fit an empty region, or whose final reservation
//! is refused, is rolled back and keeps its canonical form while every committed row stays, so
//! encoding never fails for lack of optional bytes.
//!
//! Sealing retains a region against the caller's finite output budget: its exact content is
//! admitted first, with every buffer shrunk to its length, then its directory slot. A region the
//! budget cannot retain is dropped with every byte it was charged and its rows keep their
//! canonical form.

use std::borrow::Cow;
use std::ops::Range;

use arrow::array::{Array, RecordBatch};

use super::binding::{BoundColumn, HistoryBinding};
use super::plan::{Form, Messages, Plan, Stop, history_fields_for};
use super::region::{Arena, Hole, NONE, Repr};
use super::work::{Charge, Event, HistoryWork, Refused, TrackedVec};
use super::{Columns, HistoryError, HistoryRegion, Sealed};

/// The history fields of one row, indexed by [`LogicalField`] tag.
type Fields = [Option<(Range<usize>, Form)>; 2];

/// A staged row: its metadata id and its cut histories in value order.
type Staged = (u32, [Option<Hole>; 2]);

/// What one attempt to commit a row did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    /// The row is committed.
    Committed,
    /// The row has no supported history and keeps its canonical form.
    Canonical,
    /// An optional admission while staging was refused; the row is rolled back.
    Overflow,
    /// The optional final reservation was refused; the row is rolled back and keeps its
    /// canonical form without a retry.
    FinalRefused,
}

/// The open region and its scratch.
pub(super) struct Builder {
    /// Region number within this encoding.
    number: usize,
    /// The region content.
    arena: Arena,
    /// Message scratch, released with the region.
    plan: Plan,
    /// Rows committed into the region.
    committed: usize,
}

impl Builder {
    /// An empty region numbered `number`; nothing is allocated yet.
    fn new(work: &HistoryWork, number: usize) -> Self {
        Self {
            number,
            arena: Arena::new(work.region_charge(number)),
            plan: Plan::new(work.charge("history scratch")),
            committed: 0,
        }
    }

    /// Try to commit `row`, whose recorded `value` holds the history `fields`.
    ///
    /// `parts` counts the parts this encoding processed. A refused final reservation is
    /// recorded with the parts this attempt staged before it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] when the caller cancelled during the row.
    fn attempt(
        &mut self,
        work: &mut HistoryWork,
        row: usize,
        meta: &[u8],
        value: &[u8],
        fields: &Fields,
        parts: &mut usize,
    ) -> Result<Attempt, HistoryError> {
        let mark = self.arena.mark();
        let first_part = *parts;
        let (meta_id, holes) = match self.stage(work, meta, value, fields, parts) {
            Ok(Some(staged)) => staged,
            Ok(None) | Err(Stop::Unsupported) => {
                self.arena.rollback(mark);
                return Ok(Attempt::Canonical);
            }
            Err(Stop::Refused(_)) => {
                self.arena.rollback(mark);
                return Ok(Attempt::Overflow);
            }
            Err(Stop::Failed(error)) => return Err(error),
        };
        let refuse = work.take_final_refusal(row);
        if self
            .arena
            .finalize(row, meta_id, value, &holes, refuse)
            .is_err()
        {
            let staged = *parts - first_part;
            work.record(|observed| observed.push(Event::FinalRefusal { row, staged }));
            self.arena.rollback(mark);
            return Ok(Attempt::FinalRefused);
        }
        self.committed += 1;
        Ok(Attempt::Committed)
    }

    /// Stage every supported history of the row; `None` when none is supported.
    ///
    /// Holes are returned in value order.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Refused`] when an optional admission is refused and [`Stop::Failed`] when
    /// the caller cancelled; an unsupported field is rolled back and skipped.
    fn stage(
        &mut self,
        work: &mut HistoryWork,
        meta: &[u8],
        value: &[u8],
        fields: &Fields,
        parts: &mut usize,
    ) -> Result<Option<Staged>, Stop> {
        let meta_id = self
            .arena
            .intern_meta(meta, work.collide())
            .map_err(Stop::Refused)?;
        let mut holes = [None, None];
        for (field, found) in fields.iter().enumerate() {
            let Some((range, form)) = found else {
                continue;
            };
            let mark = self.arena.mark();
            let source = &value[range.clone()];
            match self.stage_field(work, *form, meta, meta_id, source, parts) {
                Ok((node, body)) => {
                    holes[field] = Some(Hole {
                        field,
                        node,
                        range: range.start + body.start..range.start + body.end,
                    });
                }
                Err(Stop::Unsupported) => self.arena.rollback(mark),
                Err(stop) => return Err(stop),
            }
        }
        if let [Some(first), Some(second)] = &holes
            && second.range.start < first.range.start
        {
            holes.swap(0, 1);
        }
        if let [Some(first), Some(second)] = &holes
            && first.range.end > second.range.start
        {
            return Err(Stop::Unsupported);
        }
        Ok(holes
            .iter()
            .any(Option::is_some)
            .then_some((meta_id, holes)))
    }

    /// Stage one history recorded as `source` in `form`; its last node and message bytes.
    ///
    /// Every part counts as processed, and cancellation is checked, whether or not its interning
    /// was admitted.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when the history is not supported, [`Stop::Refused`] when an
    /// optional admission is refused and [`Stop::Failed`] when the caller cancelled.
    fn stage_field(
        &mut self,
        work: &mut HistoryWork,
        form: Form,
        meta: &[u8],
        meta_id: u32,
        source: &[u8],
        parts: &mut usize,
    ) -> Result<(u32, Range<usize>), Stop> {
        let collide = work.collide();
        let mut messages = Messages::open(form, meta, source).ok_or(Stop::Unsupported)?;
        let mut parent = NONE;
        while messages.next(&mut self.plan)? {
            for index in 0..self.plan.parts.len() {
                let interned = self.intern_part(&messages, meta_id, source, index, collide);
                *parts += 1;
                work.after_part(*parts)?;
                let id = interned?;
                self.plan
                    .ids
                    .push(&mut self.plan.charge, id)
                    .map_err(Stop::Refused)?;
            }
            let dictionary = messages.refs(&mut self.plan, None)?;
            let plan = &self.plan;
            let repr = Repr::new(meta_id, dictionary, &plan.refs);
            parent = self
                .arena
                .intern_node(parent, repr, source, plan, collide)
                .map_err(Stop::Refused)?;
        }
        if parent == NONE {
            return Err(Stop::Unsupported);
        }
        Ok((parent, messages.body()))
    }

    /// Intern part `index` of the current message of `messages`, read under the row's metadata
    /// id `meta`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Unsupported`] when a native part is malformed and [`Stop::Refused`] when
    /// the part or its scratch cannot be admitted.
    fn intern_part(
        &mut self,
        messages: &Messages<'_>,
        meta: u32,
        source: &[u8],
        index: usize,
        collide: bool,
    ) -> Result<u32, Stop> {
        let dictionary = messages.refs(&mut self.plan, Some(index))?;
        let plan = &self.plan;
        let part = plan.parts[index];
        let texts = &plan.texts[part.texts.0..part.texts.1];
        self.arena
            .intern_part(
                Repr::new(meta, dictionary, &plan.refs),
                source,
                part,
                texts,
                collide,
            )
            .map_err(Stop::Refused)
    }

    /// Unpack the region number and arena, dropping the message scratch immediately.
    pub(super) fn into_parts(self) -> (usize, Arena) {
        let Self {
            number,
            arena,
            plan,
            ..
        } = self;
        drop(plan);
        (number, arena)
    }

    /// Seal the region: free its lookups and scratch and retain its exact content as output.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the output budget cannot retain the content; every byte of the
    /// region is then released.
    fn seal(self, work: &HistoryWork) -> Result<Sealed, Refused> {
        let (number, arena) = self.into_parts();
        let (mut working, mut store) = arena.into_store();
        let mut retained = work.output_charge(&format!("history sealed region {number}"));
        store.compact(&mut working, &mut retained)?;
        Ok(Sealed {
            number,
            store,
            _charge: retained,
        })
    }
}

/// Output of the shared region-building loop before retaining the container.
pub(super) struct EncodedRegions<'b, R> {
    /// Resolved bound Variant column.
    pub(super) bound: BoundColumn<'b>,
    /// Sealed regions in strictly increasing row order.
    pub(super) regions: TrackedVec<R>,
    /// Output charge covering `regions`.
    pub(super) directory: Charge,
    /// Whether any row kept canonical fallback form.
    pub(super) canonical: bool,
    /// Effective binding when the input column stamped a `PARQUET:field_id` absent from input.
    pub(super) resolved_binding: Option<HistoryBinding>,
    /// Total parts processed while building regions (carried into final sealing/assembly).
    pub(super) parts: usize,
}

/// Drive the row-by-row [`Builder`] loop, sealing completed regions via `seal_region`.
///
/// # Errors
///
/// Returns [`HistoryError::Input`] when `binding` fails to resolve on `batch`, and
/// [`HistoryError::Cancelled`] when the caller's token fires during building or sealing.
pub(super) fn encode_regions<'b, R>(
    batch: &'b RecordBatch,
    binding: &HistoryBinding,
    work: &mut HistoryWork,
    mut seal_region: impl FnMut(
        Builder,
        &HistoryBinding,
        &mut HistoryWork,
        &mut TrackedVec<R>,
        &mut Charge,
        usize,
    ) -> Result<bool, HistoryError>,
) -> Result<EncodedRegions<'b, R>, HistoryError> {
    work.release_escapes();
    work.check_cancelled(0)?;
    let (bound, resolved_id) = binding.resolve_column_effective(batch)?;
    let resolved_binding = (resolved_id != binding.containing_field_id())
        .then(|| binding.with_containing_field_id(resolved_id))
        .transpose()?;
    let effective_binding = resolved_binding.as_ref().unwrap_or(binding);
    let mut directory = work.output_charge("history regions");
    let mut regions = TrackedVec::new();
    let mut builder = Builder::new(work, 0);
    let (mut parts, mut canonical) = (0, false);
    for row in 0..batch.num_rows() {
        work.check_cancelled(parts)?;
        let (meta, value) = (bound.metadata.value(row), bound.value.value(row));
        let fields = history_fields_for(meta, value, effective_binding);
        let attempt = if fields.iter().all(Option::is_none) {
            Attempt::Canonical
        } else {
            builder.attempt(work, row, meta, value, &fields, &mut parts)?
        };
        let committed = match attempt {
            Attempt::Committed => true,
            Attempt::Canonical => false,
            Attempt::Overflow if builder.committed > 0 => {
                let number = builder.number;
                work.record(|observed| {
                    observed.push(Event::Overflow {
                        row,
                        region: number,
                    });
                });
                let full = std::mem::replace(&mut builder, Builder::new(work, number + 1));
                canonical |= !seal_region(
                    full,
                    effective_binding,
                    work,
                    &mut regions,
                    &mut directory,
                    parts,
                )?;
                let (region, occupied) = (builder.number, builder.committed);
                work.record(|observed| {
                    observed.push(Event::Retry {
                        row,
                        region,
                        committed: occupied,
                    });
                });
                let retried = builder.attempt(work, row, meta, value, &fields, &mut parts)?;
                if retried != Attempt::Committed {
                    builder = Builder::new(work, region);
                }
                retried == Attempt::Committed
            }
            Attempt::FinalRefused if builder.committed > 0 => false,
            Attempt::Overflow | Attempt::FinalRefused => {
                builder = Builder::new(work, builder.number);
                false
            }
        };
        canonical |= !committed;
    }
    if builder.committed > 0 {
        canonical |= !seal_region(
            builder,
            effective_binding,
            work,
            &mut regions,
            &mut directory,
            parts,
        )?;
    } else {
        drop(builder);
    }
    Ok(EncodedRegions {
        bound,
        regions,
        directory,
        canonical,
        resolved_binding,
        parts,
    })
}

/// Seal `builder` into `regions`, admitting its content and then its directory slot.
///
/// Returns `Ok(false)` when the output budget cannot retain the region, which is then dropped with
/// every byte it was charged so its rows keep their canonical form.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] when cancellation fires before or during sealing.
fn retain(
    builder: Builder,
    work: &mut HistoryWork,
    regions: &mut TrackedVec<Sealed>,
    directory: &mut Charge,
    parts: usize,
) -> Result<bool, HistoryError> {
    work.before_region_seal(parts)?;
    let retained = builder
        .seal(work)
        .is_ok_and(|sealed| regions.push(directory, sealed).is_ok());
    work.check_cancelled(parts)?;
    Ok(retained)
}

impl HistoryRegion {
    /// Share the histories of the trace batch `batch` under the default OTel `GenAI` binding.
    ///
    /// Rows without a supported history, rows that do not fit, and rows of a region the output
    /// budget cannot retain keep their canonical bytes; the result then retains the input column
    /// without copying it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `batch` has no Variant `attributes` column,
    /// [`HistoryError::Resource`] when a schema wider than the inline column slots cannot retain
    /// its remaining column handles against the output budget, and [`HistoryError::Cancelled`] when
    /// the caller cancels, checked before the first row, before every row and after every part
    /// whether or not it was admitted; every charge is released on error.
    pub fn encode(batch: &RecordBatch, work: &mut HistoryWork) -> Result<Self, HistoryError> {
        let default_binding = crate::tables::traces::history::default_span_history_binding_ref();
        Self::encode_internal(batch, Cow::Borrowed(default_binding), work)
    }

    /// Share the histories of `batch` using an explicit [`HistoryBinding`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `binding` does not resolve to a Variant storage column
    /// in `batch`, [`HistoryError::Resource`] when column handle overflow cannot be retained, and
    /// [`HistoryError::Cancelled`] when cancelled.
    pub fn encode_with_binding(
        batch: &RecordBatch,
        binding: HistoryBinding,
        work: &mut HistoryWork,
    ) -> Result<Self, HistoryError> {
        Self::encode_internal(batch, Cow::Owned(binding), work)
    }

    /// Shared encoder accepting either a static borrowed default or caller-owned binding.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`], [`HistoryError::Resource`], or [`HistoryError::Cancelled`]
    /// on resolution failure, column handle retention failure, or cancellation.
    fn encode_internal(
        batch: &RecordBatch,
        binding: Cow<'static, HistoryBinding>,
        work: &mut HistoryWork,
    ) -> Result<Self, HistoryError> {
        let EncodedRegions {
            bound,
            regions,
            directory,
            canonical,
            resolved_binding,
            parts: _,
        } = encode_regions(
            batch,
            &binding,
            work,
            |builder, _, work, regions, directory, parts| {
                retain(builder, work, regions, directory, parts)
            },
        )?;
        let effective_binding = match resolved_binding {
            Some(resolved) => Cow::Owned(resolved),
            None => binding,
        };
        Ok(Self {
            schema: batch.schema(),
            attributes: bound.index,
            rest: Columns::retain(batch, bound.index, work)?,
            fields: bound.column.fields().clone(),
            nulls: bound.column.nulls().cloned(),
            input: canonical.then(|| (bound.metadata.clone(), bound.value.clone())),
            rows: batch.num_rows(),
            binding: effective_binding,
            regions,
            _directory: directory,
        })
    }
}
