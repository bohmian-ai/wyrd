//! Governed output batch sizing and backing-reservation transfer for
//! [`super::VortexAggregateExec`].

use std::sync::Arc;

use arrow::record_batch::RecordBatch;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};

/// Output `RecordBatch` row count when streaming un-truncated groups.
pub(crate) const OUTPUT_BATCH_ROWS: usize = 8192;

/// Shares one pre-admitted output charge across all buffers of an immutable batch.
#[derive(Debug)]
struct OutputCharge(Arc<MemoryReservation>);

/// Arrow retains one handle per backing buffer, independent of slice count.
#[derive(Debug)]
struct BufferCharge {
    /// Keeps the entire output alive until the last shared buffer drops.
    _charge: Arc<MemoryReservation>,
    /// Buffer capacity reported to Arrow.
    bytes: usize,
}

impl arrow_buffer::MemoryReservation for BufferCharge {
    fn size(&self) -> usize {
        self.bytes
    }
    fn resize(&mut self, new_size: usize) {
        self.bytes = new_size;
    }
}

impl arrow_buffer::MemoryPool for OutputCharge {
    fn reserve(&self, size: usize) -> Box<dyn arrow_buffer::MemoryReservation> {
        Box::new(BufferCharge {
            _charge: Arc::clone(&self.0),
            bytes: size,
        })
    }
    fn available(&self) -> isize {
        0
    }
    fn used(&self) -> usize {
        self.0.size()
    }
    fn capacity(&self) -> usize {
        self.0.size()
    }
}

/// Reserves `batch.get_array_memory_size()` against `pool` and attaches the
/// [`MemoryReservation`] to `batch`'s backing buffers via [`RecordBatch::claim`]
/// so the charge stays live across downstream clones until every handle drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
/// output batch charge.
pub(crate) fn claim_batch_output_charge(
    batch: &RecordBatch,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<()> {
    let bytes = batch.get_array_memory_size();
    if bytes == 0 {
        return Ok(());
    }
    let charge = MemoryConsumer::new("VortexAggregateExec::output").register(pool);
    charge.try_grow(bytes)?;
    batch.claim(&OutputCharge(Arc::new(charge)));
    Ok(())
}
