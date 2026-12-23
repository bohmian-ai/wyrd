#[global_allocator]
static TEST_ALLOCATOR: wyrd_dev_fixtures::alloc::CountingAllocator =
    wyrd_dev_fixtures::alloc::CountingAllocator::new();

mod ambiguous_retry;
mod backpressure;
mod budgets;
mod cross_shard;
mod describe;
mod fencing;
mod horizontal_ingest;
mod ingest_bounds;
mod key_flush;
mod lifecycle;
mod outbox_unit;
mod qualification;
mod recovery;
mod shared_wal;
mod source_boundary;
mod source_boundary_recovery;
mod staging;
mod support;
mod sustained;
mod telemetry;
mod usage;
mod write_read;
