//! Query-owned DataFusion memory-pool reservation helpers for `oracle/fused/`,
//! delegated to the single canonical owner in [`crate::resources::memory`].

pub(crate) use crate::resources::memory::{
    CancelOnDropGuard, RetainedBatchStream, RetainedBatches,
    TrackedReservation as FusedReservation, abort_and_drain_join_set,
    estimate_flat_tag_table_bytes,
};
