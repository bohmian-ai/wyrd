//! Bounded parallel Variant conversion window on the Scribe ingress CPU lane.

use std::collections::VecDeque;
use std::time::Instant;

use arrow::record_batch::RecordBatch;

use crate::contracts::ScribeError;
use crate::scribe::execution_lanes::ScribeIngressCpuPool;
use crate::scribe::preprocess::PreparedAppend;
use crate::scribe::profile::{CONVERSION_DEFERRED_TOTAL, record_group_stage};

/// Most Variant conversions of one group that run on the ingress lane at once.
///
/// The oldest conversion in flight is required and is admitted exactly as a
/// lone conversion always was. Each further one is optional: it starts only
/// when the lane has a free slot and its append's root admits its
/// reservation, and otherwise waits for the oldest to finish and is retried
/// as required, so a busy lane or a tight root degrades to sequential
/// conversion instead of refusing the group.
pub(super) const CONVERSION_WINDOW: usize = 8;

/// One slice's Variant conversion, planned before any conversion of its group
/// starts.
pub(super) struct PlannedConversion {
    /// Index of the append whose root reserves for the conversion.
    pub(super) append: usize,
    /// Upper bound the root grows by while the conversion runs.
    pub(super) reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    pub(super) replaces: usize,
    /// The conversion itself, run on the ingress lane as the append's tenant.
    ///
    /// It owns the only copy of the original rows, and the worker's lease
    /// carries their `replaces` charge, so they stay charged until they are
    /// dropped on the worker, even when the caller is cancelled.
    pub(super) job: Box<dyn FnOnce() -> Result<RecordBatch, ScribeError> + Send>,
}

/// A started conversion's completion: the converted rows and the lease the
/// worker owns until the job finishes, holding the conversion's reservation
/// and the original rows' charge.
type ConversionResult = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<(RecordBatch, crate::resources::ScribeMemoryLease), ScribeError>,
            > + Send,
    >,
>;

/// One conversion on the ingress lane.
struct RunningConversion {
    /// Position of the conversion in its group's plan.
    index: usize,
    /// Index of the append whose root the conversion settles into.
    append: usize,
    /// Bytes the conversion reserved.
    reserve: usize,
    /// Root bytes of the logical rows the converted rows replace.
    replaces: usize,
    /// The worker's result.
    result: ConversionResult,
}

/// How starting one planned conversion ended.
enum ConversionStart {
    /// The conversion runs on the lane.
    Started(RunningConversion),
    /// An optional conversion found no lane slot or root capacity; it is
    /// returned to wait for the oldest conversion.
    Deferred(PlannedConversion),
    /// A required conversion was refused; the group fails.
    Failed(ScribeError),
}

/// Runs one group's planned Variant conversions, at most
/// [`CONVERSION_WINDOW`] at once, and returns the converted rows and their
/// retained bytes in plan order.
///
/// Before a conversion starts, its append's root grows by the conversion's
/// upper bound, and that growth plus the original rows' charge is split into
/// a lease the job owns, so the original and converted rows never coexist
/// unaccounted. When the job finishes, the lease rejoins the root and the
/// root keeps exactly the converted rows' bytes in place of the originals.
/// Because the job owns the original rows and the lease that charges them, a
/// cancelled caller leaves both live until the job ends on the lane. The group stays all-or-nothing: after the first failure
/// no further conversion starts, every started one is awaited, and the
/// failure earliest in plan order is returned. Nothing here touches the WAL.
///
/// # Errors
///
/// Returns [`ScribeError::IngestBusy`] or a capacity refusal when a required
/// conversion cannot be admitted, the conversion's own error, and
/// [`ScribeError::Internal`] when a root is missing or its accounting does
/// not hold the replaced rows.
pub(super) async fn run_conversions(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    planned: Vec<PlannedConversion>,
) -> Result<Vec<(RecordBatch, usize)>, ScribeError> {
    let mut converted = Vec::with_capacity(planned.len());
    let mut running = VecDeque::with_capacity(CONVERSION_WINDOW);
    let mut failure = None;
    for (index, mut conversion) in planned.into_iter().enumerate() {
        while failure.is_none() {
            if running.len() == CONVERSION_WINDOW {
                finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                continue;
            }
            match start_conversion(lane, prepared, index, conversion, running.is_empty()) {
                ConversionStart::Started(started) => {
                    running.push_back(started);
                    break;
                }
                ConversionStart::Deferred(deferred) => {
                    record_conversion_deferred();
                    conversion = deferred;
                    finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
                }
                ConversionStart::Failed(error) => {
                    keep_earliest(&mut failure, index, error);
                    break;
                }
            }
        }
        if failure.is_some() {
            break;
        }
    }
    while !running.is_empty() {
        finish_oldest(prepared, &mut running, &mut converted, &mut failure).await;
    }
    failure.map_or(Ok(converted), |(_, error)| Err(error))
}

/// Starts one planned conversion on the lane, or defers or refuses it.
///
/// The lane slot is claimed before the root grows, so a deferred conversion
/// holds neither.
fn start_conversion(
    lane: &ScribeIngressCpuPool,
    prepared: &mut [PreparedAppend],
    index: usize,
    conversion: PlannedConversion,
    required: bool,
) -> ConversionStart {
    let slot = if required {
        match lane.claim_slot() {
            Ok(slot) => slot,
            Err(error) => return ConversionStart::Failed(error),
        }
    } else {
        match lane.try_slot() {
            Some(slot) => slot,
            None => return ConversionStart::Deferred(conversion),
        }
    };
    let Some(append) = prepared.get_mut(conversion.append) else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let tenant = append.tenant;
    let Some(root) = append.memory.as_mut() else {
        return ConversionStart::Failed(missing_conversion_root());
    };
    let held = root.bytes();
    if let Err(error) = root.resize_ingress(held.saturating_add(conversion.reserve)) {
        return if required {
            ConversionStart::Failed(error)
        } else {
            ConversionStart::Deferred(conversion)
        };
    }
    let reservation = match root.split(conversion.reserve.saturating_add(conversion.replaces)) {
        Ok(reservation) => reservation,
        Err(error) => {
            if let Err(release) = root.resize_ingress(held) {
                tracing::error!(error = %release, "conversion reservation release failed");
            }
            return ConversionStart::Failed(ScribeError::Internal {
                detail: format!("split the conversion reservation: {error}"),
            });
        }
    };
    let PlannedConversion {
        append,
        reserve,
        replaces,
        job,
    } = conversion;
    let result = lane.spawn(slot, Some(tenant), move || {
        let started = Instant::now();
        let converted = job();
        record_group_stage("convert_job", started.elapsed());
        converted.map(|rows| (rows, reservation))
    });
    ConversionStart::Started(RunningConversion {
        index,
        append,
        reserve,
        replaces,
        result: Box::pin(result),
    })
}

/// Awaits the oldest running conversion and settles it into its root.
///
/// After a failure the converted rows and their reservation are dropped, so
/// the conversion only releases what it held.
async fn finish_oldest(
    prepared: &mut [PreparedAppend],
    running: &mut VecDeque<RunningConversion>,
    converted: &mut Vec<(RecordBatch, usize)>,
    failure: &mut Option<(usize, ScribeError)>,
) {
    let Some(conversion) = running.pop_front() else {
        return;
    };
    let index = conversion.index;
    let settled = match conversion.result.await {
        Ok(_) if failure.is_some() => return,
        Ok((rows, reservation)) => settle_conversion(
            prepared,
            conversion.append,
            conversion.reserve,
            conversion.replaces,
            &rows,
            reservation,
        )
        .map(|retained| (rows, retained)),
        Err(error) => Err(error),
    };
    match settled {
        Ok(rows) => converted.push(rows),
        Err(error) => keep_earliest(failure, index, error),
    }
}

/// Returns a finished conversion's reservation to its root and resizes the
/// root to hold the converted `rows`, whose retained bytes it returns, in
/// place of the `replaces` bytes of originals.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the root is missing, the reservation
/// cannot rejoin it, or it does not hold the replaced rows, and the root's
/// refusal when it cannot grow to the converted rows.
fn settle_conversion(
    prepared: &mut [PreparedAppend],
    append: usize,
    reserve: usize,
    replaces: usize,
    rows: &RecordBatch,
    reservation: crate::resources::ScribeMemoryLease,
) -> Result<usize, ScribeError> {
    let root = prepared
        .get_mut(append)
        .and_then(|append| append.memory.as_mut())
        .ok_or_else(missing_conversion_root)?;
    root.merge(reservation)
        .map_err(|error| ScribeError::Internal {
            detail: format!("return the conversion reservation: {error}"),
        })?;
    let retained = crate::scribe::memory::retained_arrow_bytes(rows);
    let settled = root
        .bytes()
        .checked_sub(reserve)
        .and_then(|rest| rest.checked_sub(replaces))
        .and_then(|rest| rest.checked_add(retained))
        .ok_or_else(|| ScribeError::Internal {
            detail: "prepared append root does not hold its slice's rows".to_owned(),
        })?;
    root.resize_ingress(settled)?;
    Ok(retained)
}

/// The error for a conversion whose append no longer owns its root.
fn missing_conversion_root() -> ScribeError {
    ScribeError::Internal {
        detail: "prepared append lost its memory reservation".to_owned(),
    }
}

/// Keeps the failure earliest in plan order.
fn keep_earliest(failure: &mut Option<(usize, ScribeError)>, index: usize, error: ScribeError) {
    if failure.as_ref().is_none_or(|(kept, _)| index < *kept) {
        *failure = Some((index, error));
    }
}

/// Counts one optional conversion that waited for the oldest instead of
/// starting, when benchmarking.
fn record_conversion_deferred() {
    if wyrd_benchmark::enabled() {
        metrics::counter!(CONVERSION_DEFERRED_TOTAL).increment(1);
    }
}
