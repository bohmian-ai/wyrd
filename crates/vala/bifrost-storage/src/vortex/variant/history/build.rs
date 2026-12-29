//! Grouping rows into regions and choosing how each is stored.

use std::sync::Arc;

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
    /// The declarations are checked by [`Self::build`], under its cancellation signal.
    #[must_use]
    pub fn new(scope: HistoryScope, bindings: Vec<HistoryBinding>) -> Self {
        Self {
            scope: Arc::new(scope),
            bindings,
            hash_mask: u64::MAX,
        }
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
    /// Variant storage, a binding without its column or a path declared twice,
    /// [`HistoryError::InvalidVariant`] for a malformed value, [`HistoryError::InvalidParts`]
    /// for parts that do not match a shared array, [`HistoryError::Capacity`] when the unshared
    /// rows alone exceed the grant, [`HistoryError::Cancelled`] on cancellation and
    /// [`HistoryError::Codec`] when Zstd fails.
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
        let (regions, peak_scratch, retained) = self
            .regions(columns, rows, parts, granted, &mut meter)
            .map_err(|stop| stop.mandatory(granted))?;
        grant
            .sync(retained)
            .map_err(|_| HistoryError::Capacity { granted })?;
        let segment = HistorySegment {
            scope: Arc::clone(&self.scope),
            columns: columns.len(),
            bindings: self.bindings.len(),
            rows,
            regions,
            peak_scratch,
            grant,
        };
        meter.check()?;
        Ok(segment)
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

    /// Store every row and return the regions, the peak scratch they took and the bytes the
    /// segment retains.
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
    ) -> Result<(Box<[Region]>, usize, usize), Stop> {
        let mut fixed = Budget::new(granted);
        let views = view_columns(columns, rows, &mut fixed, meter)?;
        let binding_columns = self.binding_columns(&views, &mut fixed, meter)?;
        let mut sources = fixed.exact(views.len())?;
        let rebuildable = validate_rows(&views, rows, &mut fixed, meter)?;
        let validation = fixed.peak();
        fixed.charge(FrameEncoder::charge())?;

        // Room to keep every row unshared comes first, whatever sharing then achieves.
        let scope = scope_bytes(&self.scope);
        let mut output = scope + (3 * rows + 4) * size_of::<Region>();
        for row in 0..rows {
            output += OrdinaryRegion::row_bound(&views, row, meter)?;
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
            unshared_scope: scope,
        };
        build.output.charge(scope)?;

        let mut open = OpenRegion::new(self.hash_mask);
        let mut rest = parts;
        for (row, rebuildable) in rebuildable.iter().enumerate() {
            sources.clear();
            for view in &views {
                meter.entries(1)?;
                sources.push(view.cell(row).map(Source::new).transpose()?);
            }
            let split = rest.partition_point(|part| part.row <= row);
            let (own, later) = rest.split_at(split);
            rest = later;
            if *rebuildable && build.admit(&mut open, &sources, own, meter)? {
                continue;
            }
            if open.rows > 0 {
                build.close(&mut open, row, meter)?;
                if *rebuildable && build.admit(&mut open, &sources, own, meter)? {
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
        let retained = build.output.used();
        let discarded = build.output.peak() - retained;
        let peak = validation.max(scratch + build.working.peak() + discarded);
        Ok((regions, peak, retained))
    }

    /// Position in `views` of each binding's column.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the positions do not fit and [`Stop::Fail`] for a binding
    /// without exactly one column, a path declared twice or on cancellation.
    fn binding_columns(
        &self,
        views: &[Column<'_>],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<Vec<usize>, Stop> {
        let mut positions = budget.exact(self.bindings.len())?;
        for (index, binding) in self.bindings.iter().enumerate() {
            // ponytail: tables declare a few arrays, so every pair is compared; index the paths
            // if that changes.
            for before in &self.bindings[..index] {
                meter.entries(1)?;
                if before.field_id == binding.field_id
                    && same_path(&before.path, &binding.path, meter)?
                {
                    return Err(HistoryError::InvalidInput("path declared twice").into());
                }
            }
            let mut named = None;
            for (at, view) in views.iter().enumerate() {
                meter.entries(1)?;
                if view.field_id == binding.field_id && named.replace(at).is_some() {
                    return Err(HistoryError::InvalidInput("binding names two columns").into());
                }
            }
            positions.push(named.ok_or(HistoryError::InvalidInput("binding has no column"))?);
        }
        Ok(positions)
    }
}

/// Whether two declared paths have the same keys.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
fn same_path(
    left: &[String],
    right: &[String],
    meter: &mut Meter<'_>,
) -> Result<bool, HistoryError> {
    if left.len() != right.len() {
        return Ok(false);
    }
    for (left, right) in left.iter().zip(right) {
        meter.entries(1)?;
        if !meter.same(left.as_bytes(), right.as_bytes())? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// View every input column as canonical Variant storage.
///
/// # Errors
///
/// Returns [`Stop::Full`] when the views do not fit and [`Stop::Fail`] for a column of another
/// type or length or on cancellation.
fn view_columns<'a>(
    columns: &[HistoryColumn<'a>],
    rows: usize,
    budget: &mut Budget,
    meter: &mut Meter<'_>,
) -> Result<Vec<Column<'a>>, Stop> {
    let mut views = budget.exact(columns.len())?;
    for column in columns {
        meter.entries(1)?;
        if column.values.len() != rows {
            return Err(HistoryError::InvalidInput("columns differ in length").into());
        }
        views.push(Column::new(column.field_id, column.values)?);
    }
    Ok(views)
}

/// Validate every cell before anything is stored.
///
/// Returns, for each row, whether its values stay within the encoded size limit once replay has
/// given them dictionaries of their own, which can widen their field ids.
///
/// # Errors
///
/// Returns [`Stop::Full`] when the validation scratch does not fit and [`Stop::Fail`] with
/// [`HistoryError::InvalidVariant`] for a malformed or oversized value and
/// [`HistoryError::Cancelled`] on cancellation.
fn validate_rows(
    views: &[Column<'_>],
    rows: usize,
    budget: &mut Budget,
    meter: &mut Meter<'_>,
) -> Result<Vec<bool>, Stop> {
    let mut rebuildable = budget.exact(rows)?;
    let kept = budget.used();
    let mut starts = Vec::new();
    for row in 0..rows {
        let mut fits = true;
        for view in views {
            meter.entries(1)?;
            let Some(cell) = view.cell(row) else {
                continue;
            };
            let encoded = cell.metadata.len() + cell.value.len();
            if encoded as u64 > VARIANT_MAX_ENCODED_BYTES {
                return Err(HistoryError::InvalidVariant {
                    field_id: cell.field_id,
                    row,
                }
                .into());
            }
            let fields = Source::new(cell)?.validate(&mut starts, budget, meter)?;
            fits &= (encoded + 3 * fields) as u64 <= VARIANT_MAX_ENCODED_BYTES;
        }
        rebuildable.push(fits);
    }
    drop(starts);
    budget.release_to(kept);
    Ok(rebuildable)
}

/// Heap bytes of a shared scope: its two reference counts, itself and its strings.
fn scope_bytes(scope: &HistoryScope) -> usize {
    2 * size_of::<usize>()
        + size_of::<HistoryScope>()
        + scope.access.capacity()
        + scope.table.name.capacity()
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
    /// Scope bytes that no shared region has paid for yet.
    unshared_scope: usize,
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
    /// loses nothing. Sharing must save bytes after everything a shared segment retains, so its
    /// first shared region also pays for the scope.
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
        let before = self.output.used();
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
                    let bytes = shared.heap_bytes(meter)?;
                    let cost = self.unshared_scope + size_of::<Region>() + bytes;
                    if cost < ordinary.compressed_bytes(meter)? {
                        self.output.release_to(before);
                        self.output.charge(bytes)?;
                        self.unshared_scope = 0;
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
