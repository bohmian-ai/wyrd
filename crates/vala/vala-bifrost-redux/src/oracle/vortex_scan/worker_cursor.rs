//! One admitted scan worker's resumable reader across its claimed windows.
//!
//! A [`WorkerScanCursor`] borrows its scan's source and configuration and
//! binds its store at worker setup, then reads each claimed row window
//! `[lo, hi)` of a file on one retained [`RetainedVortexCursor`]: once the
//! previous window has drained, any window of the same file identity and
//! scan binding (adjacent, gapped, reversed, or stolen) rearms that reader in
//! place instead of building a new range stream. An undrained window or a
//! changed file restarts the reader; windows without provable row bounds, or
//! whose statistics differ from those the anchored file was pruned against,
//! read through the governed range-stream fallback.
//!
//! The retained reader shares one prepared scan across its windows, so a
//! window it runs carries only its [`VortexAccessPlan`]: the scheduler's
//! per-file `ScanCache` is dropped from it, while the cursor holds the
//! window's full extensions until the next window. Fallback windows keep
//! every extension, including the `ScanCache` their range streams share.

use std::ops::Range;
use std::sync::Arc;

use datafusion::common::Statistics;
use datafusion::common::extensions::Extensions;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::object_store::ObjectStore;
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
use vortex::session::SessionExt as _;
use vortex_datafusion::{RetainedVortexCursor, VortexAccessPlan, VortexScanBatch, VortexSource};

use super::{
    LiveFileIdentity, LiveScanBatchStream, LiveScanRangeOpener, VortexScanLifecycleSession,
};
use crate::oracle::vortex_engine::morsel::Morsel;

/// Lifecycle counts of one [`WorkerScanCursor`], each counted where the
/// event actually happens.
///
/// For `N` compatible drained windows of one file, in any row order, the
/// expected counts are `N` scheduled windows, `N - 1` in-place advances, one
/// reader construction, zero rebinds, and one source acquisition balanced by
/// one release once the cursor releases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WorkerCursorStats {
    /// Windows passed to [`WorkerScanCursor::advance`].
    pub(crate) scheduled_windows: u64,
    /// Windows installed on the already-running reader.
    pub(crate) in_place_advances: u64,
    /// Retained readers constructed.
    pub(crate) reader_constructions: u64,
    /// Readers restarted on an already-retained source after an undrained
    /// window or a fallback span.
    pub(crate) rebinds: u64,
    /// Fresh retained sources anchored.
    pub(crate) source_acquisitions: u64,
    /// Retained sources released.
    pub(crate) source_releases: u64,
    /// Windows read through the range-stream fallback.
    pub(crate) fallback_spans: u64,
}

impl WorkerCursorStats {
    /// The `(files_opened, scans_built)` plan metrics these counts report:
    /// sources anchored, and reader constructions plus fallback spans. A
    /// rebind builds a reader, so it counts as one scan built; an in-place
    /// advance builds nothing and counts in neither.
    #[must_use]
    pub(crate) fn plan_metrics(&self) -> (usize, usize) {
        let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        (
            count(self.source_acquisitions),
            count(self.reader_constructions + self.fallback_spans),
        )
    }
}

/// One admitted worker's scan reader, reused across every compatible window
/// it claims.
///
/// Invariants: at most one of `reader` and `fallback` is live; a live reader
/// belongs to the source `opener` anchors; `next_row == window.end` exactly
/// when the current window has drained.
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
    /// Current window in file row coordinates.
    window: Range<u64>,
    /// First physical row not yet drained: `window.start` once a window is
    /// installed, `window.end` once it drains.
    next_row: u64,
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
            window: 0..0,
            next_row: 0,
            stats: WorkerCursorStats {
                scheduled_windows: 0,
                in_place_advances: 0,
                reader_constructions: 0,
                rebinds: 0,
                source_acquisitions: 0,
                source_releases: 0,
                fallback_spans: 0,
            },
        }
    }

    /// Installs `morsel`'s claimed window for [`Self::next_batch`].
    ///
    /// A window with one planned row range `[lo, hi)` advances the running
    /// reader in place when the previous window has drained on the same file
    /// identity, wherever `lo` lies in the file, and otherwise restarts the
    /// reader, reusing the anchored source only while its identity still
    /// matches. The reader
    /// receives the window without the scheduler's `ScanCache`. A window with
    /// no provable row bounds, a window of the anchored file carrying
    /// statistics other than those it was pruned against, or a file a
    /// retained reader cannot run on (dynamic file predicates included)
    /// reads through the range-stream fallback with all its extensions,
    /// which re-proves pruning. A file the pruner rejects installs an empty
    /// window.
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
        let Some(rows) = window_rows(&file) else {
            return self.open_fallback(partition, file, 0..0, cancel).await;
        };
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
            return self.open_fallback(partition, file, rows, cancel).await;
        }
        if same_file
            && self.next_row == self.window.end
            && let Some(reader) = self.reader.as_mut()
        {
            if let Err(file) = advance_or_reject(reader, file)? {
                return self
                    .fall_back_unproven(partition, file, extensions, rows, cancel)
                    .await;
            }
            self.stats.in_place_advances += 1;
            if let Some(counters) = self.opener.anchor_counters.as_deref() {
                counters.record_range_scheduled();
                counters.record_in_place_advance();
            }
            self.window_extensions = extensions;
            self.install(rows);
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
                self.install(rows.clone());
                self.next_row = rows.end;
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
            return self.open_fallback(partition, file, rows, cancel).await;
        };
        if let Err(file) = advance_or_reject(&mut reader, file)? {
            return self
                .fall_back_unproven(partition, file, extensions, rows, cancel)
                .await;
        }
        self.reader = Some(reader);
        self.stats.reader_constructions += 1;
        if same_file {
            self.stats.rebinds += 1;
        }
        if let Some(counters) = self.opener.anchor_counters.as_deref() {
            counters.record_range_scheduled();
            counters.record_stream_creation();
            if same_file {
                counters.record_resident_rebind();
            }
        }
        self.window_extensions = extensions;
        self.install(rows);
        Ok(())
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
                self.next_row = self.window.end;
                Ok(None)
            }
            Some(Ok(Some(batch))) => Ok(Some(batch)),
        }
    }

    /// Drops the reader, any fallback stream, and the anchored source,
    /// cancelling outstanding reads. Idempotent; also runs on drop. Batches
    /// already returned own their backing independently.
    pub(crate) fn release(&mut self) {
        self.reader = None;
        self.fallback = None;
        self.window_extensions = Extensions::new();
        self.release_source();
        self.window = 0..0;
        self.next_row = 0;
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

    /// Makes `rows` the current, undrained window.
    fn install(&mut self, rows: Range<u64>) {
        self.next_row = rows.start;
        self.window = rows;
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
        let counters = self
            .source
            .vortex_session()
            .get_opt::<VortexScanLifecycleSession>()
            .map(|session| Arc::clone(&session.counters));
        if let Some(counters) = counters.as_ref() {
            counters.record_live_source_acquired();
        }
        self.opener.anchored_identity = Some(identity);
        self.opener.retained_scan = Some(scan);
        self.opener.anchor_counters = counters;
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

    /// Reads `file`, a window the anchored reader rejected for statistics it
    /// was not proven against, through the fallback with its full
    /// `extensions`, and stops offering that reader windows carrying
    /// statistics: a dynamic file-pruning predicate proves none.
    ///
    /// # Errors
    ///
    /// As [`Self::open_fallback`].
    async fn fall_back_unproven(
        &mut self,
        partition: usize,
        mut file: PartitionedFile,
        extensions: Extensions,
        rows: Range<u64>,
        cancel: &CancellationToken,
    ) -> DataFusionResult<()> {
        self.proven_statistics = None;
        file.extensions = extensions;
        self.open_fallback(partition, file, rows, cancel).await
    }

    /// Reads `file` as one fallback span through the governed range-stream
    /// path, recording a rebind when the span reuses the anchored source and
    /// otherwise any source the opener releases or anchors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires before the
    /// range stream opens, and any error opening it.
    async fn open_fallback(
        &mut self,
        partition: usize,
        file: PartitionedFile,
        rows: Range<u64>,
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
        self.stats.fallback_spans += 1;
        self.install(rows);
        Ok(())
    }
}

impl Drop for WorkerScanCursor<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Advances `reader` onto `file`, handing `file` back when the reader
/// rejects it as a plan mismatch. Windows reach the reader with one row
/// range and no `ScanCache`, so the only such rejection is statistics the
/// file was not proven against, which a dynamic file-pruning predicate never
/// proves; the caller reads the window through the fallback instead of
/// failing the query. The reader is untouched by a rejection.
///
/// # Errors
///
/// Returns any other error advancing the reader.
fn advance_or_reject(
    reader: &mut RetainedVortexCursor,
    file: PartitionedFile,
) -> DataFusionResult<Result<(), PartitionedFile>> {
    // ponytail: clones each statistics-bearing window so a rejection can fall
    // back; an acceptance check exported by `RetainedVortexCursor` removes it.
    let retry = file.statistics.is_some().then(|| file.clone());
    match (reader.advance(file), retry) {
        (Err(DataFusionError::Plan(_)), Some(file)) => Ok(Err(file)),
        (result, _) => result.map(Ok),
    }
}

/// Returns the one planned row range of `file`'s window, or `None` when the
/// window has no provable row bounds (no access plan, a byte range, a
/// selection-only plan, or several row ranges).
fn window_rows(file: &PartitionedFile) -> Option<Range<u64>> {
    match file.extensions.get::<VortexAccessPlan>()?.row_ranges()? {
        [rows] => Some(rows.clone()),
        _ => None,
    }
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
fn check_cancel(cancel: &CancellationToken) -> DataFusionResult<()> {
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
    use crate::oracle::vortex_scan::tests::RetainedClaimFixture;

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
            rebinds: 0,
            source_acquisitions: 1,
            source_releases: 0,
            fallback_spans: 0,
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

    /// A window without provable row bounds on the anchored file reads as a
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

        let mut unbounded = fx.claim(0..3_000, false);
        unbounded.extensions = datafusion::common::extensions::Extensions::default();
        cursor
            .advance(Morsel::new(0, unbounded, 1), &cancel)
            .await?;
        assert_eq!(
            drain_ids(&mut cursor, &cancel, &mut ctx).await?.len(),
            12_000
        );
        let stats = cursor.stats();
        assert_eq!(stats.fallback_spans, 1);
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
        assert_eq!(stats.fallback_spans, 1, "changed statistics fall back");
        assert_eq!(stats.reader_constructions, 2, "the proven window restarts");
        assert_eq!((stats.source_acquisitions, stats.source_releases), (1, 0));
        Ok(())
    }

    /// Under a dynamic file-only pruning predicate the retained reader proves
    /// no statistics, so it rejects every window carrying them: the cursor
    /// reads those windows through the governed fallback on the retained
    /// source instead of failing the query, and a statistics-free window
    /// still runs on a reader.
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
        assert_eq!(stats.fallback_spans, 2, "both statistics windows fall back");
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
            rebinds: 0,
            source_acquisitions: 1,
            source_releases: 0,
            fallback_spans: 0,
        };
        assert_eq!(cursor.stats(), expected);
        let driver = cursor.reader_driver_stats().ok_or("reader stays parked")?;
        assert_eq!(driver.in_place_advances, n - 1);
        assert_eq!((driver.io_sessions, driver.streams_created), (1, 1));
        Ok(())
    }
}
