//! One admitted scan worker's resumable reader across its claimed windows.
//!
//! A [`WorkerScanCursor`] borrows its scan's source and configuration and
//! binds its store at worker setup, then reads each claimed window of a file
//! (one planned row range, a byte range, a selection, or the whole file) on
//! one retained [`RetainedVortexCursor`]: once the previous window has
//! drained, any window of the same file identity and scan binding (adjacent,
//! gapped, reversed, or stolen) rearms that reader in place instead of
//! building a new range stream. An undrained window or a changed file
//! restarts the reader; windows planning several row ranges, windows whose
//! statistics differ from those the anchored file was pruned against, and
//! windows the reader rejects (such as `ListPack` rows) read through the
//! governed range-stream fallback.
//!
//! The retained reader shares one prepared scan across its windows, so a
//! window it runs carries only its [`VortexAccessPlan`]: the scheduler's
//! per-file `ScanCache` is dropped from it, while the cursor holds the
//! window's full extensions until the next window. Fallback windows keep
//! every extension, including the `ScanCache` their range streams share.

use std::sync::Arc;

use datafusion::common::Statistics;
use datafusion::common::extensions::Extensions;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::object_store::ObjectStore;
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
#[cfg(any(test, feature = "test-support"))]
use vortex::session::SessionExt as _;
use vortex_datafusion::{RetainedVortexCursor, VortexAccessPlan, VortexScanBatch, VortexSource};

#[cfg(any(test, feature = "test-support"))]
use super::VortexScanLifecycleSession;
use super::{LiveFileIdentity, LiveScanBatchStream, LiveScanRangeOpener};
use crate::vortex_scan::morsel::Morsel;

/// Lifecycle counts of one [`WorkerScanCursor`], each counted where the
/// event actually happens.
///
/// For `N` compatible drained windows of one file, in any row order, the
/// expected counts are `N` scheduled windows, `N - 1` in-place advances, one
/// reader construction, zero rejected constructions, rebinds, and fallback
/// spans, and one source acquisition balanced by one release once the cursor
/// releases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WorkerCursorStats {
    /// Windows passed to [`WorkerScanCursor::advance`].
    pub(crate) scheduled_windows: u64,
    /// Windows installed on the already-running reader.
    pub(crate) in_place_advances: u64,
    /// Retained readers constructed that accepted their first window.
    pub(crate) reader_constructions: u64,
    /// Retained readers constructed and then discarded because they
    /// rejected their first window; each also counts one fallback span.
    pub(crate) rejected_constructions: u64,
    /// Readers restarted on an already-retained source after an undrained
    /// window or a fallback span.
    pub(crate) rebinds: u64,
    /// Fresh retained sources anchored.
    pub(crate) source_acquisitions: u64,
    /// Retained sources released.
    pub(crate) source_releases: u64,
    /// Windows read through the range-stream fallback, by reason.
    pub(crate) fallback: FallbackCounts,
}

impl WorkerCursorStats {
    /// The `(files_opened, scans_built)` plan metrics these counts report:
    /// sources anchored, and every reader constructed (accepted or rejected)
    /// plus every fallback span. A rebind builds a reader, so it counts as
    /// one scan built; an in-place advance builds nothing and counts in
    /// neither.
    #[must_use]
    pub(crate) fn plan_metrics(&self) -> (usize, usize) {
        let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        let scans = self
            .reader_constructions
            .saturating_add(self.rejected_constructions)
            .saturating_add(self.fallback.total());
        (count(self.source_acquisitions), count(scans))
    }
}

/// Why [`WorkerScanCursor`] read a window through the range-stream fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FallbackReason {
    /// The window plans several row ranges.
    MultiRange,
    /// The window carries statistics the anchored file was not pruned
    /// against.
    UnprovenStatistics,
    /// The file's scan cannot run on a retained reader (V1, dynamic filters,
    /// or a limit).
    NoReader,
    /// A reader rejected the window's statistics, which it does not prove.
    RejectedStatistics,
    /// A reader rejected the window for another plan mismatch, such as rows
    /// a `ListPack` plan covers.
    RejectedPlan,
}

/// Windows a [`WorkerScanCursor`] read through the range-stream fallback,
/// counted by [`FallbackReason`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FallbackCounts {
    /// Windows planning several row ranges.
    pub(crate) multi_range: u64,
    /// Windows of the anchored file carrying statistics it was not pruned
    /// against.
    pub(crate) unproven_statistics: u64,
    /// Windows of a file whose scan cannot run on a retained reader.
    pub(crate) no_reader: u64,
    /// Windows a reader rejected for statistics it does not prove.
    pub(crate) rejected_statistics: u64,
    /// Windows a reader rejected for another plan mismatch.
    pub(crate) rejected_plan: u64,
}

impl FallbackCounts {
    /// Every fallback span, whatever its reason.
    #[must_use]
    pub(crate) const fn total(&self) -> u64 {
        self.multi_range
            .saturating_add(self.unproven_statistics)
            .saturating_add(self.no_reader)
            .saturating_add(self.rejected_statistics)
            .saturating_add(self.rejected_plan)
    }

    /// Counts one fallback span for `reason`.
    fn record(&mut self, reason: FallbackReason) {
        let count = match reason {
            FallbackReason::MultiRange => &mut self.multi_range,
            FallbackReason::UnprovenStatistics => &mut self.unproven_statistics,
            FallbackReason::NoReader => &mut self.no_reader,
            FallbackReason::RejectedStatistics => &mut self.rejected_statistics,
            FallbackReason::RejectedPlan => &mut self.rejected_plan,
        };
        *count = count.saturating_add(1);
    }
}

/// One admitted worker's scan reader, reused across every compatible window
/// it claims.
///
/// Invariants: at most one of `reader` and `fallback` is live; a live reader
/// belongs to the source `opener` anchors; `drained` is `true` exactly when
/// no window is installed or the current window has drained.
pub(crate) struct WorkerScanCursor<'scan> {
    /// Scan source, borrowed from the scan every worker shares.
    source: &'scan VortexSource,
    /// Object store bound at worker setup.
    store: Arc<dyn ObjectStore>,
    /// Scan configuration, borrowed from the scan every worker shares rather
    /// than copied per worker; with the source it is the plan identity every
    /// window must share.
    config: &'scan FileScanConfig,
    /// Anchors the retained file scan and its [`LiveFileIdentity`].
    opener: LiveScanRangeOpener,
    /// Statistics the anchored file was opened and pruned against; a reader
    /// accepts only windows carrying none or these.
    proven_statistics: Option<Arc<Statistics>>,
    /// Resumable reader over the anchored file, parked between windows.
    reader: Option<RetainedVortexCursor>,
    /// Range stream of the current fallback window.
    fallback: Option<LiveScanBatchStream>,
    /// Full extensions of the current window, reader or fallback, held so
    /// leases and guards the window carries live until the next window or
    /// release.
    window_extensions: Extensions,
    /// No window is installed, or the current one has returned `None`.
    drained: bool,
    /// Lifecycle counts.
    stats: WorkerCursorStats,
}

impl<'scan> WorkerScanCursor<'scan> {
    /// Creates an idle cursor over the scan's shared `source` and `config`
    /// for one worker reading through `store`; nothing opens until the first
    /// [`Self::advance`].
    #[must_use]
    pub(crate) fn new(
        source: &'scan VortexSource,
        store: Arc<dyn ObjectStore>,
        config: &'scan FileScanConfig,
    ) -> Self {
        Self {
            source,
            store,
            config,
            opener: LiveScanRangeOpener::new(),
            proven_statistics: None,
            reader: None,
            fallback: None,
            window_extensions: Extensions::new(),
            drained: true,
            stats: WorkerCursorStats::default(),
        }
    }

    /// Installs `morsel`'s claimed window for [`Self::next_batch`].
    ///
    /// A window the reader can bound (at most one planned row range, any
    /// byte range, any selection) advances the running reader in place when
    /// the previous window has drained on the same file identity, wherever
    /// it lies in the file, and otherwise restarts the reader, reusing the
    /// anchored source only while its identity still matches. The reader
    /// receives the window without the scheduler's `ScanCache` and maps a
    /// byte range to rows exactly as the range-stream opener does. A window
    /// planning several row ranges, a window of the anchored file carrying
    /// statistics other than those it was pruned against, a window the
    /// reader rejects, or a file a retained reader cannot run on (dynamic
    /// file predicates included) reads through the range-stream fallback
    /// with all its extensions, which re-proves pruning; each such window
    /// counts under its [`FallbackReason`]. A file the pruner rejects
    /// installs an empty window.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` has fired, and any
    /// error opening the file, constructing or advancing the reader, or
    /// opening the fallback stream. Every error releases the cursor.
    pub(crate) async fn advance(
        &mut self,
        morsel: Morsel,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        self.check_cancel(cancel)?;
        let result = self.try_advance(morsel, cancel).await;
        if result.is_err() {
            self.release();
        }
        result
    }

    /// Refuses further work once `cancel` has fired, releasing the cursor.
    /// Consumers call this before taking each claim or morsel, so a cancelled
    /// worker never advances ownership of work it will not read and the
    /// unstarted units stay with the scheduler.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` has fired.
    pub(crate) fn check_cancel(&mut self, cancel: &CancellationToken) -> DataFusionResult<()> {
        let live = check_cancel(cancel);
        if live.is_err() {
            self.release();
        }
        live
    }

    /// Body of [`Self::advance`] after its cancellation check, leaving
    /// release on error to the caller.
    ///
    /// # Errors
    ///
    /// As [`Self::advance`].
    async fn try_advance(
        &mut self,
        morsel: Morsel,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        self.stats.scheduled_windows += 1;
        self.fallback = None;
        let Morsel {
            group_idx: partition,
            file,
            ..
        } = morsel;
        if !reader_bounds(&file) {
            return self
                .open_fallback(partition, file, FallbackReason::MultiRange, cancel)
                .await;
        }
        let (mut file, extensions) = reader_window(file);
        let same_file = self
            .opener
            .anchored_identity
            .as_ref()
            .is_some_and(|anchored| {
                anchored.matches_scan(self.source, &self.store, self.config, partition, &file)
            });
        if same_file && !self.proves(&file) {
            file.extensions = extensions;
            let reason = FallbackReason::UnprovenStatistics;
            return self.open_fallback(partition, file, reason, cancel).await;
        }
        if same_file
            && self.drained
            && let Some(reader) = self.reader.as_mut()
        {
            if let Err((file, reason)) = advance_or_reject(reader, file)? {
                return self
                    .fall_back_rejected(partition, file, extensions, reason, cancel)
                    .await;
            }
            self.stats.in_place_advances += 1;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(counters) = self.opener.anchor_counters.as_deref() {
                counters.record_range_scheduled();
                counters.record_in_place_advance();
            }
            self.window_extensions = extensions;
            self.drained = false;
            return Ok(());
        }
        self.reader = None;
        if !same_file {
            self.release_source();
            let identity = LiveFileIdentity::from_scan(
                self.source,
                &self.store,
                self.config,
                partition,
                &file,
            );
            let opened = until_cancelled(
                cancel,
                Box::pin(self.source.open_retained_cursor(
                    Arc::clone(&self.store),
                    self.config,
                    partition,
                    file.clone(),
                )),
            )
            .await?;
            let Some(scan) = opened else {
                self.drained = true;
                return Ok(());
            };
            self.anchor(identity, scan, file.statistics.clone());
        }
        let Some(Ok(mut reader)) = self
            .opener
            .retained_scan
            .as_ref()
            .map(vortex_datafusion::RetainedVortexFileScan::cursor)
        else {
            file.extensions = extensions;
            let reason = FallbackReason::NoReader;
            return self.open_fallback(partition, file, reason, cancel).await;
        };
        if let Err((file, reason)) = advance_or_reject(&mut reader, file)? {
            self.stats.rejected_constructions += 1;
            return self
                .fall_back_rejected(partition, file, extensions, reason, cancel)
                .await;
        }
        self.reader = Some(reader);
        self.record_construction(same_file);
        self.window_extensions = extensions;
        self.drained = false;
        Ok(())
    }

    /// Counts a reader built for an accepted window, and a rebind when it
    /// replaced the reader on the already anchored file, in both the worker
    /// stats and the shared anchor counters. Rejected constructions are
    /// counted by the caller instead, so the two never overlap.
    fn record_construction(&mut self, same_file: bool) {
        self.stats.reader_constructions += 1;
        if same_file {
            self.stats.rebinds += 1;
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(counters) = self.opener.anchor_counters.as_deref() {
            counters.record_range_scheduled();
            counters.record_stream_creation();
            if same_file {
                counters.record_resident_rebind();
            }
        }
    }

    /// Returns the current window's next batch, or `None` once it has
    /// drained, leaving the reader parked for the next window.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires before or
    /// while reading, and any read, decode, or conversion error. Every error
    /// releases the cursor, dropping the reader and its in-flight reads.
    pub(crate) async fn next_batch(
        &mut self,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<VortexScanBatch>> {
        self.check_cancel(cancel)?;
        let item = if let Some(stream) = self.fallback.as_mut() {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                item = stream.next() => Some(item.transpose()),
            }
        } else if let Some(reader) = self.reader.as_mut() {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                item = reader.next_batch() => Some(item),
            }
        } else {
            Some(Ok(None))
        };
        match item {
            None => {
                self.release();
                check_cancel(cancel).map(|()| None)
            }
            Some(Err(err)) => {
                self.release();
                Err(err)
            }
            Some(Ok(None)) => {
                self.fallback = None;
                self.drained = true;
                Ok(None)
            }
            Some(Ok(Some(batch))) => Ok(Some(batch)),
        }
    }

    /// Returns whether the current window's batches arrive in file row order,
    /// which the retained reader guarantees and the range-stream fallback does
    /// not.
    #[must_use]
    pub(crate) const fn reads_in_row_order(&self) -> bool {
        self.fallback.is_none() && self.reader.is_some()
    }

    /// Drops the reader, any fallback stream, and the anchored source,
    /// cancelling outstanding reads. Idempotent; also runs on drop. Batches
    /// already returned own their backing independently.
    pub(crate) fn release(&mut self) {
        self.reader = None;
        self.fallback = None;
        self.window_extensions = Extensions::new();
        self.release_source();
        self.drained = true;
    }

    /// Returns this cursor's lifecycle counts.
    #[must_use]
    pub(crate) const fn stats(&self) -> WorkerCursorStats {
        self.stats
    }

    /// Returns the driver counts of the running reader's retained file scan
    /// (prepared roots admitted, IO sessions, streams, and in-place advances
    /// across every reader that scan built), or `None` without a reader.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reader_driver_stats(
        &self,
    ) -> Option<vortex::scan::execution::driver::ScanDriverStats> {
        self.reader.as_ref().map(RetainedVortexCursor::stats)
    }

    /// Returns `true` when the anchored file's reader accepts `file`'s
    /// statistics: it carries none, or the ones the file was pruned against.
    fn proves(&self, file: &PartitionedFile) -> bool {
        match (&file.statistics, &self.proven_statistics) {
            (None, _) => true,
            (Some(window), Some(proven)) => Arc::ptr_eq(window, proven) || window == proven,
            (Some(_), None) => false,
        }
    }

    /// Anchors the freshly opened `scan` under `identity` on the opener,
    /// proven against `statistics`.
    fn anchor(
        &mut self,
        identity: LiveFileIdentity,
        scan: vortex_datafusion::RetainedVortexFileScan,
        statistics: Option<Arc<Statistics>>,
    ) {
        #[cfg(any(test, feature = "test-support"))]
        {
            let counters = self
                .source
                .vortex_session()
                .get_opt::<VortexScanLifecycleSession>()
                .map(|session| Arc::clone(&session.counters));
            if let Some(counters) = counters.as_ref() {
                counters.record_live_source_acquired();
            }
            self.opener.anchor_counters = counters;
        }
        self.opener.anchored_identity = Some(identity);
        self.opener.retained_scan = Some(scan);
        self.proven_statistics = statistics;
        self.stats.source_acquisitions += 1;
    }

    /// Releases the anchored source, if any.
    fn release_source(&mut self) {
        if self.opener.retained_scan.is_some() {
            self.stats.source_releases += 1;
        }
        self.opener.release();
        self.proven_statistics = None;
    }

    /// Reads a window the anchored reader rejected for `reason` through the
    /// fallback: `shell` ([`WindowShell`]) gets back the object identity and
    /// partition values of the anchored file, which the window matched, and
    /// its full `extensions`. Only a statistics rejection (a dynamic
    /// file-pruning predicate proves none) stops the reader being offered
    /// windows carrying statistics; any other rejection keeps the proven
    /// statistics, so the next proven window returns to a reader.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when no file is anchored, which
    /// a reader that ran cannot leave, and otherwise as
    /// [`Self::open_fallback`].
    async fn fall_back_rejected(
        &mut self,
        partition: usize,
        WindowShell(mut file): WindowShell,
        extensions: Extensions,
        reason: FallbackReason,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        let Some(identity) = self.opener.anchored_identity.as_ref() else {
            return Err(DataFusionError::Internal(
                "a rejected reader window has an anchored file".to_owned(),
            ));
        };
        identity.restore_window(&mut file);
        if reason == FallbackReason::RejectedStatistics {
            self.proven_statistics = None;
        }
        file.extensions = extensions;
        self.open_fallback(partition, file, reason, cancel).await
    }

    /// Reads `file` as one fallback span for `reason` through the governed
    /// range-stream path, recording a rebind when the span reuses the
    /// anchored source and otherwise any source the opener releases or
    /// anchors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires before the
    /// range stream opens, and any error opening it.
    async fn open_fallback(
        &mut self,
        partition: usize,
        file: PartitionedFile,
        reason: FallbackReason,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        self.reader = None;
        self.window_extensions = file.extensions.clone();
        let had_source = self.opener.retained_scan.is_some();
        let statistics = file.statistics.clone();
        let (stream, rebound) = until_cancelled(
            cancel,
            Box::pin(self.opener.open_range(
                self.source,
                &self.store,
                self.config,
                partition,
                file,
            )),
        )
        .await?;
        if rebound {
            self.stats.rebinds += 1;
        } else {
            if had_source {
                self.stats.source_releases += 1;
            }
            self.proven_statistics = None;
            if self.opener.retained_scan.is_some() {
                self.stats.source_acquisitions += 1;
                self.proven_statistics = statistics;
            }
        }
        self.fallback = Some(stream);
        self.stats.fallback.record(reason);
        self.drained = false;
        Ok(())
    }
}

impl Drop for WorkerScanCursor<'_> {
    /// Releases the cursor and reports its lifecycle once, as structured
    /// fields, so diagnostics see accepted and rejected reader
    /// constructions and each fallback reason that `scans_built` sums.
    fn drop(&mut self) {
        self.release();
        let WorkerCursorStats {
            scheduled_windows,
            in_place_advances,
            reader_constructions,
            rejected_constructions,
            rebinds,
            source_acquisitions,
            source_releases,
            fallback,
        } = self.stats;
        tracing::debug!(
            scheduled_windows,
            in_place_advances,
            reader_constructions,
            rejected_constructions,
            rebinds,
            source_acquisitions,
            source_releases,
            fallback.multi_range = fallback.multi_range,
            fallback.unproven_statistics = fallback.unproven_statistics,
            fallback.no_reader = fallback.no_reader,
            fallback.rejected_statistics = fallback.rejected_statistics,
            fallback.rejected_plan = fallback.rejected_plan,
            "worker scan cursor lifecycle"
        );
    }
}

/// The fields of a reader window that the reader never reads or reads only
/// by value, kept so a rejected window can be rebuilt for the fallback
/// without cloning the window an accepted advance hands the reader. Its
/// object location, `ETag`, version, partition values, and extensions are
/// empty until [`WorkerScanCursor::fall_back_rejected`] restores them.
struct WindowShell(PartitionedFile);

impl WindowShell {
    /// Moves out of `file` the fields the reader never reads (ordering,
    /// Arrow schema, table reference) and copies the ones it reads by value
    /// without allocating: size, modification time, byte range, statistics,
    /// and metadata size hint.
    fn split_from(file: &mut PartitionedFile) -> Self {
        Self(PartitionedFile {
            object_meta: datafusion::object_store::ObjectMeta {
                location: datafusion::object_store::path::Path::default(),
                last_modified: file.object_meta.last_modified,
                size: file.object_meta.size,
                e_tag: None,
                version: None,
            },
            partition_values: Vec::new(),
            range: file.range.clone(),
            statistics: file.statistics.clone(),
            ordering: file.ordering.take(),
            arrow_schema: file.arrow_schema.take(),
            extensions: Extensions::new(),
            metadata_size_hint: file.metadata_size_hint,
            table_reference: file.table_reference.take(),
        })
    }
}

/// Advances `reader` onto `file`, handing back its [`WindowShell`] with the
/// [`FallbackReason`] when the reader rejects it as a plan mismatch:
/// statistics the file was not proven against, which a dynamic file-pruning
/// predicate never proves, or rows a `ListPack` plan covers, which only the
/// V1 range stream reads. The caller reads such a window through the
/// fallback instead of failing the query. The reader is untouched by a
/// rejection, and an accepted window allocates nothing here.
///
/// # Errors
///
/// Returns any other error advancing the reader.
fn advance_or_reject(
    reader: &mut RetainedVortexCursor,
    mut file: PartitionedFile,
) -> DataFusionResult<Result<(), (WindowShell, FallbackReason)>> {
    // ponytail: reads the reason from the reader's message; a typed
    // rejection from `RetainedVortexCursor` removes the match.
    let shell = WindowShell::split_from(&mut file);
    match reader.advance(file) {
        Err(DataFusionError::Plan(message)) => {
            let reason = if message.contains("statistics the file was not proven against") {
                FallbackReason::RejectedStatistics
            } else {
                FallbackReason::RejectedPlan
            };
            Ok(Err((shell, reason)))
        }
        result => result.map(Ok),
    }
}

/// Returns `true` when a retained reader can bound `file`'s window: no
/// access plan or a selection-only plan (the whole file or its byte range),
/// or at most one planned row range. Several planned row ranges need the
/// range stream.
fn reader_bounds(file: &PartitionedFile) -> bool {
    file.extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::row_ranges)
        .is_none_or(|ranges| ranges.len() <= 1)
}

/// Splits `file` into the window a retained reader runs, carrying only its
/// [`VortexAccessPlan`], and `file`'s full extensions. The reader refuses a
/// window with its own `ScanCache` and reads no other extension;
/// [`Extensions`] cannot remove one entry, so the plan is moved alone.
fn reader_window(mut file: PartitionedFile) -> (PartitionedFile, Extensions) {
    let extensions = std::mem::take(&mut file.extensions);
    if let Some(plan) = extensions.get_arc::<VortexAccessPlan>() {
        file.extensions.insert_arc(plan);
    }
    (file, extensions)
}

/// Awaits `open` unless `cancel` fires first, preferring cancellation when
/// both are ready; a cancelled open is dropped with its in-flight reads.
/// Callers pass a boxed open so the cursor's own future stays small.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` fires, and any error
/// `open` returns.
async fn until_cancelled<T>(
    cancel: &CancellationToken,
    open: impl std::future::Future<Output = DataFusionResult<T>>,
) -> DataFusionResult<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled()),
        opened = open => opened,
    }
}

/// Returns the worker-cancelled error once `cancel` fires.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
pub(super) fn check_cancel(cancel: &CancellationToken) -> DataFusionResult<()> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    Ok(())
}

/// Returns the worker-cancelled error.
fn cancelled() -> DataFusionError {
    DataFusionError::Execution("query cancelled".to_owned())
}

#[cfg(test)]
mod tests {
    use vortex::array::VortexSessionExecute as _;

    use super::*;
    use crate::vortex_scan::tests::RetainedClaimFixture;

    /// Reads every id of the cursor's current window.
    ///
    /// # Errors
    ///
    /// Returns any error reading the window.
    async fn drain_ids(
        cursor: &mut WorkerScanCursor<'_>,
        cancel: &CancellationToken,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<Vec<i64>> {
        use vortex::array::arrays::struct_::StructArrayExt as _;
        use vortex::array::arrays::{PrimitiveArray, StructArray};

        let mut ids = Vec::new();
        while let Some(batch) = cursor.next_batch(cancel).await? {
            match batch {
                VortexScanBatch::Vortex(array) => {
                    let column = array
                        .execute::<StructArray>(ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                        .unmasked_field(0)
                        .clone();
                    let ids_array = column
                        .execute::<PrimitiveArray>(ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    ids.extend_from_slice(ids_array.as_slice::<i64>());
                }
                VortexScanBatch::Arrow(batch) => {
                    let column = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .ok_or_else(|| DataFusionError::Internal("id is Int64".to_owned()))?;
                    ids.extend_from_slice(column.values());
                }
            }
        }
        Ok(ids)
    }

    /// Across N compatible contiguous windows the cursor schedules N windows,
    /// advances N - 1 of them in place on one reader with no rebind, and
    /// pins one source it releases exactly once; cancellation while parked
    /// releases it and refuses further reads.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a row is missed or repeated, a count differs, or a
    /// cancelled cursor reads, advances, or keeps its source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compatible_windows_share_one_reader_and_release_once()
    -> Result<(), Box<dyn std::error::Error>> {
        const WINDOWS: u64 = 4;
        let fx = RetainedClaimFixture::new("worker_cursor_windows", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let mut ids = Vec::new();
        for window in 0..WINDOWS {
            let rows = window * 3_000..(window + 1) * 3_000;
            cursor
                .advance(Morsel::new(0, fx.claim(rows, false), 1), &cancel)
                .await?;
            ids.extend(drain_ids(&mut cursor, &cancel, &mut ctx).await?);
        }
        assert_eq!(ids, (0..12_000).collect::<Vec<i64>>());
        let expected = WorkerCursorStats {
            scheduled_windows: WINDOWS,
            in_place_advances: WINDOWS - 1,
            reader_constructions: 1,
            source_acquisitions: 1,
            ..WorkerCursorStats::default()
        };
        assert_eq!(cursor.stats(), expected);

        cancel.cancel();
        let refused = cursor.next_batch(&cancel).await;
        assert!(refused.is_err(), "a cancelled cursor refuses reads");
        let refused = cursor
            .advance(Morsel::new(0, fx.claim(0..3_000, false), 1), &cancel)
            .await;
        assert!(refused.is_err(), "a cancelled cursor refuses windows");
        cursor.release();
        let released = cursor.stats();
        assert_eq!(released.source_acquisitions, 1);
        assert_eq!(released.source_releases, 1);
        assert_eq!(released.scheduled_windows, WINDOWS);
        assert!(!cursor.opener.has_anchored_source());
        Ok(())
    }

    /// A window planning several row ranges on the anchored file reads as a
    /// fallback span on the retained source, counted as one rebind with no
    /// new source; an already-cancelled token refuses the next open.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a window reads the wrong row count, the fallback is not
    /// counted as one rebind on the retained source, or a cancelled open is
    /// accepted or keeps the source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fallback_on_the_anchored_file_counts_a_rebind()
    -> Result<(), Box<dyn std::error::Error>> {
        let fx = RetainedClaimFixture::new("worker_cursor_fallback", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        cursor
            .advance(Morsel::new(0, fx.claim(0..3_000, false), 1), &cancel)
            .await?;
        assert_eq!(
            drain_ids(&mut cursor, &cancel, &mut ctx).await?.len(),
            3_000
        );

        let mut multi_range = fx.claim(0..3_000, false);
        multi_range.extensions = Extensions::default();
        multi_range
            .extensions
            .insert(VortexAccessPlan::default().with_row_ranges(vec![0..3_000, 6_000..12_000]));
        cursor
            .advance(Morsel::new(0, multi_range, 1), &cancel)
            .await?;
        assert_eq!(
            drain_ids(&mut cursor, &cancel, &mut ctx).await?.len(),
            9_000
        );
        let stats = cursor.stats();
        assert_eq!(stats.fallback.multi_range, 1);
        assert_eq!(stats.fallback.total(), 1);
        assert_eq!(stats.rebinds, 1);
        assert_eq!(stats.source_acquisitions, 1);
        assert_eq!(stats.source_releases, 0);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let refused = cursor
            .advance(Morsel::new(0, fx.claim(0..3_000, false), 1), &cancelled)
            .await;
        assert!(refused.is_err(), "a cancelled open is refused");
        assert_eq!(cursor.stats().source_releases, 1);
        Ok(())
    }

    /// Under a static pruning predicate, a window of the anchored file that
    /// carries statistics other than those the file was pruned against reads
    /// as a fallback span on the retained source, re-proving pruning instead
    /// of failing the query, and the next proven window restarts the reader.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a row is missed or repeated, the changed window does not
    /// fall back, or the proven window does not restart the reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_statistics_fall_back_instead_of_failing()
    -> Result<(), Box<dyn std::error::Error>> {
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, lit};

        let id = Arc::new(Column::new("id", 0));
        let predicate = Arc::new(BinaryExpr::new(id, Operator::GtEq, lit(0_i64)));
        let fx = RetainedClaimFixture::new("worker_cursor_statistics", Some(predicate)).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let mut ids = Vec::new();
        for (rows, stats) in [
            (0..3_000, false),
            (3_000..6_000, true),
            (6_000..9_000, false),
        ] {
            cursor
                .advance(Morsel::new(0, fx.claim(rows, stats), 1), &cancel)
                .await?;
            ids.extend(drain_ids(&mut cursor, &cancel, &mut ctx).await?);
        }
        assert_eq!(ids, (0..9_000).collect::<Vec<i64>>());
        let stats = cursor.stats();
        assert_eq!(
            stats.fallback.unproven_statistics, 1,
            "changed statistics fall back"
        );
        assert_eq!(stats.fallback.total(), 1);
        assert_eq!(stats.reader_constructions, 2, "the proven window restarts");
        assert_eq!((stats.source_acquisitions, stats.source_releases), (1, 0));
        Ok(())
    }

    /// Under a dynamic file-only pruning predicate the retained reader proves
    /// no statistics, so it rejects every window carrying them: the cursor
    /// reads those windows through the governed fallback on the retained
    /// source instead of failing the query, and a statistics-free window
    /// still runs on a reader. The first rejection discards the reader built
    /// for it and is classified as a statistics rejection; later statistics
    /// windows skip the reader as unproven.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a row is missed or repeated, a rejected window does not
    /// fall back, or the source is reopened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dynamic_file_predicate_statistics_fall_back() -> Result<(), Box<dyn std::error::Error>>
    {
        use datafusion::datasource::physical_plan::FileSource as _;
        use datafusion::physical_expr::expressions::{Column, DynamicFilterPhysicalExpr, lit};

        let fx = RetainedClaimFixture::new("worker_cursor_dynamic_file", None).await?;
        let mut options = vortex_datafusion::VortexTableOptions::default();
        (options.scan_v2, options.predicate_pushdown) = (true, false);
        let id = Arc::new(Column::new("id", 0));
        let dynamic = Arc::new(DynamicFilterPhysicalExpr::new(vec![id], lit(true)));
        let pushed = fx.vortex()?.clone().with_options(options);
        let pushed = pushed
            .try_pushdown_filters(vec![dynamic], &datafusion::config::ConfigOptions::new())?;
        let file_only = pushed.updated_node.ok_or("pushdown keeps the source")?;
        let source = file_only
            .downcast_ref::<VortexSource>()
            .ok_or("VortexSource")?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let mut ids = Vec::new();
        for (rows, stats) in [
            (0..3_000, true),
            (3_000..6_000, true),
            (6_000..9_000, false),
        ] {
            cursor
                .advance(Morsel::new(0, fx.claim(rows, stats), 1), &cancel)
                .await?;
            ids.extend(drain_ids(&mut cursor, &cancel, &mut ctx).await?);
        }
        assert_eq!(ids, (0..9_000).collect::<Vec<i64>>());
        let stats = cursor.stats();
        let fallback = FallbackCounts {
            rejected_statistics: 1,
            unproven_statistics: 1,
            ..FallbackCounts::default()
        };
        assert_eq!(
            stats.fallback, fallback,
            "both statistics windows fall back"
        );
        assert_eq!(stats.rejected_constructions, 1, "the rejecting reader");
        assert_eq!(
            stats.reader_constructions, 1,
            "the statistics-free window reads"
        );
        assert_eq!((stats.source_acquisitions, stats.source_releases), (1, 0));
        Ok(())
    }

    /// Drained windows of one file in gapped, reversed, and interleaved
    /// order, as stealing and claim interleaving deliver them, rearm
    /// the one retained reader: one reader construction, one execution root,
    /// one IO session, and one stream however many windows run.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a window reads the wrong rows or any window builds a
    /// reader, root, session, stream, or source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nonadjacent_drained_windows_rearm_one_reader() -> Result<(), Box<dyn std::error::Error>>
    {
        let fx = RetainedClaimFixture::new("worker_cursor_nonadjacent", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let windows = [
            6_000..7_000,
            9_000..12_000,
            0..1_500,
            1_500..3_000,
            7_000..9_000,
            3_000..6_000,
        ];
        let mut ids = Vec::new();
        for rows in windows.clone() {
            cursor
                .advance(Morsel::new(0, fx.claim(rows.clone(), false), 1), &cancel)
                .await?;
            let read = drain_ids(&mut cursor, &cancel, &mut ctx).await?;
            let expected: Vec<i64> = (rows.start..rows.end)
                .map(i64::try_from)
                .collect::<Result<_, _>>()?;
            assert_eq!(read, expected, "window {rows:?} reads exactly its rows");
            ids.extend(read);
        }
        ids.sort_unstable();
        assert_eq!(ids, (0..12_000).collect::<Vec<i64>>());
        let n = u64::try_from(windows.len())?;
        let expected = WorkerCursorStats {
            scheduled_windows: n,
            in_place_advances: n - 1,
            reader_constructions: 1,
            source_acquisitions: 1,
            ..WorkerCursorStats::default()
        };
        assert_eq!(cursor.stats(), expected);
        let driver = cursor.reader_driver_stats().ok_or("reader stays parked")?;
        assert_eq!(driver.in_place_advances, n - 1);
        assert_eq!((driver.io_sessions, driver.streams_created), (1, 1));
        Ok(())
    }

    /// Byte-range and whole-file windows, as file repartitioning and the
    /// byte-range scheduler deliver them, rearm the one retained reader:
    /// every row reads exactly once and no window builds a fallback stream.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a row is missed or repeated or any window builds a
    /// reader, source, or fallback span after the first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn byte_range_and_whole_file_windows_rearm_one_reader()
    -> Result<(), Box<dyn std::error::Error>> {
        use datafusion::datasource::listing::FileRange;

        let fx = RetainedClaimFixture::new("worker_cursor_byte_ranges", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let window = |range: Option<FileRange>| {
            let mut file = fx.claim(0..0, false);
            file.extensions = Extensions::default();
            file.range = range;
            file
        };
        let size = i64::try_from(window(None).object_meta.size)?;
        let mut ids = Vec::new();
        for part in 0..4 {
            let bytes = FileRange {
                start: size * part / 4,
                end: size * (part + 1) / 4,
            };
            cursor
                .advance(Morsel::new(0, window(Some(bytes)), 1), &cancel)
                .await?;
            ids.extend(drain_ids(&mut cursor, &cancel, &mut ctx).await?);
        }
        ids.sort_unstable();
        assert_eq!(ids, (0..12_000).collect::<Vec<i64>>());
        cursor
            .advance(Morsel::new(0, window(None), 1), &cancel)
            .await?;
        assert_eq!(
            drain_ids(&mut cursor, &cancel, &mut ctx).await?.len(),
            12_000
        );
        let stats = cursor.stats();
        assert_eq!(stats.fallback.total(), 0, "no window falls back");
        assert_eq!(stats.in_place_advances, 4);
        assert_eq!(stats.plan_metrics(), (1, 1), "one source, one reader");
        Ok(())
    }

    /// Under a static pruning predicate, every non-empty window of a file
    /// whose `tags` column reads through a `ListPack` plan is rejected by the
    /// reader `advance` builds for it: the cursor classifies each rejection
    /// as a plan rejection, reads the window through the fallback on the
    /// retained source, and keeps the proven statistics, so each later
    /// statistics window is offered to a reader again rather than skipped as
    /// unproven, and an empty window runs on one.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a row is missed or repeated, a rejection is
    /// misclassified, the proven statistics are dropped, or the empty window
    /// does not reach a reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_pack_rejection_keeps_proven_statistics_and_recovers()
    -> Result<(), Box<dyn std::error::Error>> {
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, lit};

        let id = Arc::new(Column::new("id", 0));
        let predicate = Arc::new(BinaryExpr::new(id, Operator::GtEq, lit(0_i64)));
        let fx = RetainedClaimFixture::with_list_column("worker_cursor_list_pack", Some(predicate))
            .await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let mut ids = Vec::new();
        for rows in [0..3_000, 3_000..6_000, 6_000..12_000, 0..0] {
            cursor
                .advance(Morsel::new(0, fx.claim(rows, true), 1), &cancel)
                .await?;
            assert!(
                cursor.proves(&fx.claim(0..0, true)),
                "statistics stay proven"
            );
            ids.extend(drain_ids(&mut cursor, &cancel, &mut ctx).await?);
        }
        assert_eq!(ids, (0..12_000).collect::<Vec<i64>>());
        let stats = cursor.stats();
        let fallback = FallbackCounts {
            rejected_plan: 3,
            ..FallbackCounts::default()
        };
        assert_eq!(
            stats.fallback, fallback,
            "every non-empty window is rejected"
        );
        assert_eq!(
            (stats.rejected_constructions, stats.reader_constructions),
            (3, 1),
            "each window reaches a reader; the empty one runs on it"
        );
        assert_eq!((stats.source_acquisitions, stats.source_releases), (1, 0));
        Ok(())
    }

    /// Selection-only windows over the whole file, delivered in gapped and
    /// reversed order, rearm one retained reader and read exactly their
    /// selected rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built, a selection is not
    /// strictly sorted, or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a window reads other than its selected rows or any window
    /// falls back or builds another reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selection_only_windows_rearm_one_reader() -> Result<(), Box<dyn std::error::Error>> {
        use vortex::scan::selection::Selection;
        use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;

        let fx = RetainedClaimFixture::new("worker_cursor_selection", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &fx.fsc);
        let cancel = CancellationToken::new();
        let selections: [Vec<u64>; 3] = [
            (9_000..9_010).collect(),
            vec![5, 7_777, 11_999],
            (0..3).collect(),
        ];
        for rows in &selections {
            let buffer = vortex::buffer::Buffer::from(rows.clone());
            let selection = Selection::IncludeByIndex(StrictSortedBuffer::try_new(buffer)?);
            let mut file = fx.claim(0..0, false);
            file.extensions = Extensions::default();
            file.extensions
                .insert(VortexAccessPlan::default().with_selection(selection));
            cursor.advance(Morsel::new(0, file, 1), &cancel).await?;
            let read = drain_ids(&mut cursor, &cancel, &mut ctx).await?;
            let want: Vec<i64> = rows
                .iter()
                .map(|&r| i64::try_from(r))
                .collect::<Result<_, _>>()?;
            assert_eq!(read, want, "selection {rows:?}");
        }
        let stats = cursor.stats();
        assert_eq!(stats.fallback.total(), 0, "no selection falls back");
        assert_eq!(stats.in_place_advances, 2);
        assert_eq!(stats.plan_metrics(), (1, 1), "one source, one reader");
        Ok(())
    }

    /// A scan carrying a limit cannot run on a retained reader, so every
    /// window reads through the fallback on the one retained source,
    /// classified as having no reader and building none.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture cannot be built or a window fails.
    ///
    /// # Panics
    ///
    /// Panics when a window reads rows outside its range or past the limit,
    /// builds a reader, or is misclassified.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn limited_scan_windows_fall_back_without_a_reader()
    -> Result<(), Box<dyn std::error::Error>> {
        const LIMIT: usize = 100;
        let fx = RetainedClaimFixture::new("worker_cursor_limit", None).await?;
        let source = fx.vortex()?;
        let mut ctx = source.vortex_session().create_execution_ctx();
        let mut config = fx.fsc.clone();
        config.limit = Some(LIMIT);
        let mut cursor = WorkerScanCursor::new(source, Arc::clone(&fx.store), &config);
        let cancel = CancellationToken::new();
        for rows in [6_000..9_000, 0..3_000] {
            let range = i64::try_from(rows.start)?..i64::try_from(rows.end)?;
            cursor
                .advance(Morsel::new(0, fx.claim(rows, false), 1), &cancel)
                .await?;
            let read = drain_ids(&mut cursor, &cancel, &mut ctx).await?;
            assert!(
                !read.is_empty() && read.len() <= LIMIT,
                "{} rows",
                read.len()
            );
            assert!(read.iter().all(|id| range.contains(id)), "window {range:?}");
        }
        let stats = cursor.stats();
        assert_eq!(stats.fallback.no_reader, 2);
        assert_eq!(stats.fallback.total(), 2);
        assert_eq!(
            (stats.reader_constructions, stats.rejected_constructions),
            (0, 0)
        );
        assert_eq!((stats.source_acquisitions, stats.source_releases), (1, 0));
        Ok(())
    }
}
