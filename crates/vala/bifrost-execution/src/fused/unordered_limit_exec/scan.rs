//! Shared scan and handoff policy for unordered grouped LIMIT.

use std::sync::Arc;

use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result};
use datafusion::object_store::ObjectStore;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use tokio_util::sync::CancellationToken;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use crate::vortex_scan::morsel::{MorselScheduler, file_scanned_bytes};

/// An open claim's unread batches, transferred to exactly one completion worker.
pub(crate) type VortexBatchStream = BoxStream<'static, Result<VortexScanBatch>>;

/// Drives both the count-only and general aggregate pilots. Discovery continues
/// across claim boundaries while new keys appear. An exhausted claim with no
/// new key after discovery began hands the remaining schedule to parallel work.
pub(crate) struct AdaptivePilot<'a> {
    /// Number of distinct groups required before handoff.
    limit: usize,
    /// Unclaimed work shared with completion workers.
    scheduler: &'a MorselScheduler,
    /// Bound source for this execution.
    source: &'a VortexSource,
    /// Scan projection and file metadata owned by the plan.
    config: &'a FileScanConfig,
    /// Attempt-scoped object store used by the source.
    store: &'a Arc<dyn ObjectStore>,
    /// Cancellation interrupts both open and stream polling.
    cancel: Option<&'a CancellationToken>,
    /// Exactly one claim can have a live unread suffix.
    stream: Option<VortexBatchStream>,
    /// Group count at the previous claim boundary.
    distinct_at_open: usize,
    /// Physical opens, including any claim handed off with an unread tail.
    pub(crate) files_opened: usize,
    /// Total scan bytes assigned to those opens.
    pub(crate) bytes_read: usize,
}

impl<'a> AdaptivePilot<'a> {
    /// Borrows execution resources without opening a file or advancing the scheduler.
    pub(crate) fn new(
        limit: usize,
        scheduler: &'a MorselScheduler,
        source: &'a VortexSource,
        config: &'a FileScanConfig,
        store: &'a Arc<dyn ObjectStore>,
        cancel: Option<&'a CancellationToken>,
    ) -> Self {
        Self {
            limit,
            scheduler,
            source,
            config,
            store,
            cancel,
            stream: None,
            distinct_at_open: 0,
            files_opened: 0,
            bytes_read: 0,
        }
    }

    /// Reads only until the caller has locked K keys or discovery stalls.
    ///
    /// # Errors
    /// Propagates cancellation and source open or stream errors.
    pub(crate) async fn next_batch(&mut self, distinct: usize) -> Result<Option<VortexScanBatch>> {
        if distinct >= self.limit {
            return Ok(None);
        }
        if let Some(cancel) = self.cancel {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(DataFusionError::Execution("query cancelled".to_owned())),
                result = self.read_batch(distinct) => result,
            }
        } else {
            self.read_batch(distinct).await
        }
    }

    /// Opens the next claim only after the previous stream reaches EOF.
    ///
    /// # Errors
    /// Propagates source open or stream errors.
    async fn read_batch(&mut self, distinct: usize) -> Result<Option<VortexScanBatch>> {
        loop {
            if let Some(stream) = self.stream.as_mut() {
                if let Some(batch) = stream.next().await {
                    return batch.map(Some);
                }
                self.stream = None;
                if distinct != 0 && distinct == self.distinct_at_open {
                    return Ok(None);
                }
            }
            let Some(morsel) = self.scheduler.pop_pilot() else {
                return Ok(None);
            };
            self.distinct_at_open = distinct;
            self.files_opened += 1;
            self.bytes_read = self
                .bytes_read
                .saturating_add(file_scanned_bytes(&morsel.file));
            self.stream = Some(
                self.source
                    .open_scan_batches(
                        Arc::clone(self.store),
                        self.config,
                        morsel.group_idx,
                        morsel.file,
                    )?
                    .await?,
            );
        }
    }

    /// Transfers the current stream without polling, replaying, or reopening it.
    pub(crate) fn into_remainder(self) -> Option<VortexBatchStream> {
        self.stream
    }
}
