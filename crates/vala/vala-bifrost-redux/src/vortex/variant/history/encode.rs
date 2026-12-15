//! Encoding a trace batch's histories into regions under the caller grant.
//!
//! Rows are committed one at a time. A row stages its parts and messages into the open region,
//! then takes its final reservation for the residual row. When a non-empty region cannot admit a
//! row, the row is rolled back, the region is sealed and the row is retried once in a fresh
//! region. A row that does not fit an empty region, or whose final reservation is refused, keeps
//! its canonical form, so encoding never fails for lack of optional bytes.

use std::ops::Range;

use arrow::array::{Array, AsArray, BinaryArray, RecordBatch, StructArray};

use super::plan::{Form, Messages, Plan, Stop, history_fields};
use super::region::{Arena, Hole, JSON, NONE};
use super::work::{Event, HistoryWork, TrackedVec};
use super::{HistoryError, HistoryRegion, Sealed};

/// Name of the Variant column whose histories are coded.
const ATTRIBUTES: &str = "attributes";

/// The history fields of one row, by field index.
type Fields = [Option<(Range<usize>, Form)>; 2];

/// A staged row: its metadata id and its cut histories in value order.
type Staged = (u32, [Option<Hole>; 2]);

/// The coded Variant column of a batch.
pub(super) struct Attributes<'b> {
    /// Column index in the batch.
    pub(super) index: usize,
    /// The Variant storage struct.
    pub(super) column: &'b StructArray,
    /// Per-row metadata bytes.
    pub(super) metadata: &'b BinaryArray,
    /// Per-row value bytes.
    pub(super) value: &'b BinaryArray,
}

impl<'b> Attributes<'b> {
    /// The canonical Variant `attributes` column of `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column is missing or is not non-null Binary
    /// `metadata` and `value` children, in that order.
    pub(super) fn of(batch: &'b RecordBatch) -> Result<Self, HistoryError> {
        let input = |detail| HistoryError::Input { detail };
        let index = batch
            .schema()
            .index_of(ATTRIBUTES)
            .map_err(|_| input("batch has no attributes column"))?;
        let column = batch
            .column(index)
            .as_struct_opt()
            .ok_or(input("attributes is not Variant storage"))?;
        let names: Vec<&str> = column
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        if names != ["metadata", "value"] {
            return Err(input("attributes is not Variant storage"));
        }
        let child = |at: usize| {
            column
                .column(at)
                .as_binary_opt::<i32>()
                .filter(|child| child.null_count() == 0)
                .ok_or(input("attributes children are not non-null Binary"))
        };
        Ok(Self {
            index,
            column,
            metadata: child(0)?,
            value: child(1)?,
        })
    }
}

/// What one attempt to commit a row did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    /// The row is committed.
    Committed,
    /// The row has no supported history and keeps its canonical form.
    Canonical,
    /// An optional admission was refused; the row is rolled back.
    Refused,
    /// The final reservation was refused after staging; the row is rolled back.
    FinalRefused,
}

/// The open region and its scratch.
struct Builder {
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
    /// `parts` counts the parts this encoding processed.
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
        let staged = match self.stage(work, meta, value, fields, parts) {
            Ok(Some(staged)) => staged,
            Ok(None) | Err(Stop::Unsupported) => {
                self.arena.rollback(mark);
                return Ok(Attempt::Canonical);
            }
            Err(Stop::Refused(_)) => {
                self.arena.rollback(mark);
                return Ok(Attempt::Refused);
            }
            Err(Stop::Failed(error)) => return Err(error),
        };
        let (meta_id, holes) = staged;
        if work.take_final_refusal(row) {
            let cut: usize = holes.iter().flatten().map(|hole| hole.range.len()).sum();
            self.arena.charge.refuse(value.len() - cut);
            let staged = *parts - first_part;
            work.record(|observed| observed.push(Event::FinalRefusal { row, staged }));
            self.arena.rollback(mark);
            return Ok(Attempt::FinalRefused);
        }
        if self.arena.finalize(row, meta_id, value, &holes).is_err() {
            self.arena.rollback(mark);
            return Ok(Attempt::Refused);
        }
        self.committed += 1;
        Ok(Attempt::Committed)
    }

    /// Stage every supported history of the row; `None` when none is supported.
    ///
    /// Holes are returned in value order.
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
        Ok(holes
            .iter()
            .any(Option::is_some)
            .then_some((meta_id, holes)))
    }

    /// Stage one history recorded as `source` in `form`; its last node and message bytes.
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
        let repr = match form {
            Form::Json => JSON,
            Form::Native => meta_id,
        };
        let mut messages = Messages::open(form, meta, source).ok_or(Stop::Unsupported)?;
        let mut parent = NONE;
        while messages.next(&mut self.plan)? {
            let plan = &mut self.plan;
            for index in 0..plan.parts.len() {
                let part = plan.parts[index];
                let texts = &plan.texts[part.texts.0..part.texts.1];
                let id = self
                    .arena
                    .intern_part(repr, source, part, texts, collide)
                    .map_err(Stop::Refused)?;
                plan.ids.push(&mut plan.charge, id).map_err(Stop::Refused)?;
                *parts += 1;
                work.after_part(*parts)?;
            }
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

    /// Seal the region: free its lookups and scratch and move its bytes to encoded output.
    fn seal(self, work: &HistoryWork) -> Sealed {
        let Self {
            number,
            arena,
            plan,
            ..
        } = self;
        drop(plan);
        let (charge, store) = arena.into_store();
        let reservation = charge.into_output(
            work.output_pool(),
            &format!("history sealed region {number}"),
        );
        Sealed {
            number,
            store,
            _reservation: reservation,
        }
    }
}

impl HistoryRegion {
    /// Share the histories of the trace batch `batch` within regions under `work`'s grant.
    ///
    /// Rows without a supported history, and rows that do not fit, keep their canonical bytes;
    /// the result then retains the input column without copying it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `batch` has no Variant `attributes` column, and
    /// [`HistoryError::Cancelled`] when the caller cancels; every charge is released on error.
    pub fn encode(batch: &RecordBatch, work: &mut HistoryWork) -> Result<Self, HistoryError> {
        work.release_escapes();
        let attributes = Attributes::of(batch)?;
        let mut charge = work.output_charge("history regions");
        let mut regions = TrackedVec::new();
        let mut builder = Builder::new(work, 0);
        let (mut parts, mut canonical) = (0, false);
        for row in 0..batch.num_rows() {
            let (meta, value) = (attributes.metadata.value(row), attributes.value.value(row));
            let fields = history_fields(meta, value);
            let attempt = if fields.iter().all(Option::is_none) {
                Attempt::Canonical
            } else {
                builder.attempt(work, row, meta, value, &fields, &mut parts)?
            };
            let committed = match attempt {
                Attempt::Committed => true,
                Attempt::Canonical => false,
                Attempt::Refused if builder.committed > 0 => {
                    let number = builder.number;
                    work.record(|observed| {
                        observed.push(Event::Overflow {
                            row,
                            region: number,
                        });
                    });
                    let full = std::mem::replace(&mut builder, Builder::new(work, number + 1));
                    // A region the list cannot hold is dropped; its rows stay canonical.
                    canonical |= regions.push(&mut charge, full.seal(work)).is_err();
                    work.record(|observed| {
                        observed.push(Event::Retry {
                            row,
                            region: number + 1,
                            committed: 0,
                        });
                    });
                    let retried = builder.attempt(work, row, meta, value, &fields, &mut parts)?;
                    if matches!(retried, Attempt::Refused | Attempt::FinalRefused) {
                        builder = Builder::new(work, number + 1);
                    }
                    retried == Attempt::Committed
                }
                Attempt::Refused | Attempt::FinalRefused => {
                    if builder.committed == 0 {
                        builder = Builder::new(work, builder.number);
                    }
                    false
                }
            };
            canonical |= !committed;
        }
        if builder.committed > 0 {
            canonical |= regions.push(&mut charge, builder.seal(work)).is_err();
        } else {
            drop(builder);
        }
        let (fields, _, nulls) = attributes.column.clone().into_parts();
        let schema = batch.schema();
        let columns = batch
            .columns()
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != attributes.index)
            .map(|(_, column)| column.clone())
            .collect();
        Ok(Self {
            schema,
            attributes: attributes.index,
            columns,
            fields,
            nulls,
            input: canonical.then(|| (attributes.metadata.clone(), attributes.value.clone())),
            rows: batch.num_rows(),
            regions,
            _charge: charge,
        })
    }
}
