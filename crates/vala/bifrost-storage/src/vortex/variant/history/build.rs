//! Grouping rows into regions and choosing how each is stored.

use tokio_util::sync::CancellationToken;
use wyrd_spec::vala::api::VARIANT_MAX_ENCODED_BYTES;

use super::budget::{Budget, Meter, Stop};
use super::frames::FrameEncoder;
use super::native::Source;
use super::ordinary::{Column, OrdinaryRegion};
use super::region::{OpenRegion, RowInput};
use super::{
    HistoryBinding, HistoryBuilder, HistoryColumn, HistoryError, HistoryPart, HistoryScope,
    HistorySegment, Region, Stored,
};
use crate::resources::memory::TrackedReservation;

impl HistoryBuilder {
    /// Declare the arrays worth sharing in `scope`, most important first.
    ///
    /// When a row alone exceeds the working budget, earlier bindings are admitted before later
    /// ones.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidInput`] when a path is declared twice.
    pub fn new(scope: HistoryScope, bindings: Vec<HistoryBinding>) -> Result<Self, HistoryError> {
        for (index, binding) in bindings.iter().enumerate() {
            let same = |before: &HistoryBinding| {
                before.field_id == binding.field_id && before.path == binding.path
            };
            if bindings[..index].iter().any(same) {
                return Err(HistoryError::InvalidInput("path declared twice"));
            }
        }
        Ok(Self {
            scope,
            bindings,
            hash_mask: u64::MAX,
        })
    }

    /// Store the rows of `columns`, which are in their final order.
    ///
    /// `parts` optionally splits elements, ordered by row, binding and range start. The already
    /// reserved bytes of `grant` bound the whole build: room for storing every row unshared is
    /// set aside first and sharing works in the rest, so the same input and grant always give
    /// the same regions. On return only the segment's retained bytes stay reserved.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidInput`] for columns that are not equally long canonical
    /// Variant storage or a binding without its column, [`HistoryError::InvalidVariant`] for a
    /// malformed value, [`HistoryError::InvalidParts`] for parts that do not match a shared
    /// array, [`HistoryError::Capacity`] when the unshared rows alone exceed the grant,
    /// [`HistoryError::Cancelled`] on cancellation and [`HistoryError::Codec`] when Zstd fails.
    pub fn build(
        &self,
        columns: &[HistoryColumn<'_>],
        parts: &[HistoryPart],
        mut grant: TrackedReservation,
        cancel: &CancellationToken,
    ) -> Result<HistorySegment, HistoryError> {
        let granted = grant.reserved_bytes();
        let mut meter = Meter::new(cancel);
        meter.check()?;
        let rows = columns
            .first()
            .ok_or(HistoryError::InvalidInput("no columns"))?
            .values
            .len();
        self.check_parts(parts, rows, &mut meter)?;
        let (regions, peak_scratch) = self
            .regions(columns, rows, parts, granted, &mut meter)
            .map_err(|stop| stop.mandatory(granted))?;
        meter.check()?;
        let scope = self.scope.clone();
        let retained = scope_bytes(&scope)
            + size_of_val(&*regions)
            + regions.iter().map(Region::heap_bytes).sum::<usize>();
        grant
            .sync(retained)
            .map_err(|_| HistoryError::Capacity { granted })?;
        Ok(HistorySegment {
            scope,
            columns: columns.len(),
            bindings: self.bindings.len(),
            rows,
            regions,
            peak_scratch,
            grant,
        })
    }

    /// Check that `parts` are ordered, disjoint, non-empty and within the declared input.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::InvalidParts`] when they are not and
    /// [`HistoryError::Cancelled`] on cancellation.
    fn check_parts(
        &self,
        parts: &[HistoryPart],
        rows: usize,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        let mut previous: Option<&HistoryPart> = None;
        for part in parts {
            meter.entries(1)?;
            let ordered = previous.is_none_or(|before| {
                (before.row, before.binding, before.range.end)
                    <= (part.row, part.binding, part.range.start)
            });
            if !ordered
                || part.range.is_empty()
                || part.row >= rows
                || part.binding >= self.bindings.len()
            {
                return Err(HistoryError::InvalidParts);
            }
            previous = Some(part);
        }
        Ok(())
    }

    /// Store every row and return the regions with the peak scratch they took.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when mandatory work exceeds `granted` and [`Stop::Fail`] for
    /// invalid input, cancellation or a Zstd failure.
    fn regions(
        &self,
        columns: &[HistoryColumn<'_>],
        rows: usize,
        parts: &[HistoryPart],
        granted: usize,
        meter: &mut Meter<'_>,
    ) -> Result<(Box<[Region]>, usize), Stop> {
        let mut fixed = Budget::new(granted);
        let mut views = fixed.exact(columns.len())?;
        for column in columns {
            if column.values.len() != rows {
                return Err(HistoryError::InvalidInput("columns differ in length").into());
            }
            views.push(Column::new(column.field_id, column.values)?);
        }
        let mut binding_columns = fixed.exact(self.bindings.len())?;
        for binding in &self.bindings {
            let mut named = (0..views.len()).filter(|at| views[*at].field_id == binding.field_id);
            let (Some(column), None) = (named.next(), named.next()) else {
                return Err(HistoryError::InvalidInput("binding needs exactly one column").into());
            };
            binding_columns.push(column);
        }
        let mut sources = fixed.exact(views.len())?;
        fixed.charge(FrameEncoder::charge())?;

        // Room to keep every row unshared comes first, whatever sharing then achieves.
        let mut output = scope_bytes(&self.scope) + (3 * rows + 4) * size_of::<Region>();
        for row in 0..rows {
            meter.entries(views.len())?;
            output += OrdinaryRegion::row_bound(&views, row);
        }
        let scratch = fixed.used();
        fixed.charge(output)?;
        let mut build = Build {
            input: RowInput {
                columns: &views,
                bindings: &self.bindings,
                binding_columns: &binding_columns,
            },
            encoder: FrameEncoder::new()?,
            output: Budget::new(output),
            working: Budget::new(granted - fixed.used()),
            regions: Vec::new(),
        };
        build.output.charge(scope_bytes(&self.scope))?;

        let mut open = OpenRegion::new(self.hash_mask);
        let mut rest = parts;
        for row in 0..rows {
            sources.clear();
            let rebuildable = read_row(&views, row, &mut sources, meter)?;
            let split = rest.partition_point(|part| part.row <= row);
            let (own, later) = rest.split_at(split);
            rest = later;
            if rebuildable && build.admit(&mut open, &sources, own, meter)? {
                continue;
            }
            if open.rows > 0 {
                build.close(&mut open, row, meter)?;
                if rebuildable && build.admit(&mut open, &sources, own, meter)? {
                    continue;
                }
            }
            // The row does not fit even alone, so it is stored without looking for reuse.
            open = OpenRegion::new(self.hash_mask);
            open.rows = 1;
            build.close(&mut open, row + 1, meter)?;
        }
        if open.rows > 0 {
            build.close(&mut open, rows, meter)?;
        }
        let regions = build.output.fit(build.regions, meter)?;
        // Unshared copies that lost to sharing were temporary too.
        let discarded = build.output.peak() - build.output.used();
        Ok((regions, scratch + build.working.peak() + discarded))
    }
}

/// Validate every cell of `row` and collect them in `sources`.
///
/// Returns whether each value stays within the encoded size limit once replay has given it a
/// dictionary of its own, which can widen its field ids.
///
/// # Errors
///
/// Returns [`HistoryError::InvalidVariant`] for a malformed or oversized value and
/// [`HistoryError::Cancelled`] on cancellation.
fn read_row<'a>(
    views: &'a [Column<'a>],
    row: usize,
    sources: &mut Vec<Option<Source<'a>>>,
    meter: &mut Meter<'_>,
) -> Result<bool, HistoryError> {
    let mut rebuildable = true;
    for column in views {
        meter.entries(1)?;
        let Some(cell) = column.cell(row) else {
            sources.push(None);
            continue;
        };
        let source = Source::new(cell)?;
        let encoded = cell.metadata.len() + cell.value.len();
        if encoded as u64 > VARIANT_MAX_ENCODED_BYTES {
            return Err(HistoryError::InvalidVariant {
                field_id: cell.field_id,
                row,
            });
        }
        let widened = encoded + 3 * source.validate(meter)?;
        rebuildable &= widened as u64 <= VARIANT_MAX_ENCODED_BYTES;
        sources.push(Some(source));
    }
    Ok(rebuildable)
}

/// Heap bytes of a scope cloned without spare capacity.
fn scope_bytes(scope: &HistoryScope) -> usize {
    scope.access.len() + scope.table.name.len()
}

/// Whether a shared region costing `shared` retained bytes replaces `ordinary` compressed bytes.
pub(super) fn saves(shared: usize, ordinary: usize) -> bool {
    shared < ordinary
}

/// The state of one build.
struct Build<'a> {
    /// Input and declarations.
    input: RowInput<'a>,
    /// Reused compression scratch.
    encoder: FrameEncoder,
    /// Budget of what the segment retains.
    output: Budget,
    /// Budget of the open region and its shared encoding.
    working: Budget,
    /// Closed regions.
    regions: Vec<Region>,
}

impl Build<'_> {
    /// Try to add a row to `open`, returning whether it fit.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Fail`] for invalid parts or cancellation.
    fn admit(
        &mut self,
        open: &mut OpenRegion,
        sources: &[Option<Source<'_>>],
        parts: &[HistoryPart],
        meter: &mut Meter<'_>,
    ) -> Result<bool, Stop> {
        match open.admit(&self.input, sources, parts, &mut self.working, meter) {
            Ok(()) => Ok(true),
            Err(Stop::Full) => Ok(false),
            Err(stop) => Err(stop),
        }
    }

    /// Store the rows of `open`, which end before input row `end`, and empty it.
    ///
    /// The unshared form is always built first, so running out of working space while sharing
    /// loses nothing.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the unshared form does not fit and [`Stop::Fail`] on
    /// cancellation or a Zstd failure.
    fn close(
        &mut self,
        open: &mut OpenRegion,
        end: usize,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let rows = open.rows;
        let first = end - rows;
        let ordinary = OrdinaryRegion::encode(
            self.input.columns,
            first..end,
            &mut self.encoder,
            &mut self.output,
            meter,
        )?;
        let mut stored = None;
        if open.reused > 0 {
            match open.seal(
                &self.input,
                first,
                &mut self.encoder,
                &mut self.working,
                meter,
            ) {
                Ok(shared) => {
                    let bytes = shared.heap_bytes();
                    if saves(size_of::<Region>() + bytes, ordinary.compressed_bytes()) {
                        self.output.release(ordinary.heap_bytes());
                        self.output.charge(bytes)?;
                        stored = Some(Stored::Shared(shared));
                    }
                }
                Err(Stop::Full) => {}
                Err(stop) => return Err(stop),
            }
        }
        self.output.reserve(&mut self.regions, 1, meter)?;
        self.regions.push(Region {
            first,
            rows,
            stored: stored.unwrap_or(Stored::Ordinary(ordinary)),
        });
        *open = open.successor();
        self.working.release_to(0);
        Ok(())
    }
}
