//! Query-owned DataFusion memory-pool reservation helpers for `oracle/fused/`,
//! delegated to the single canonical owner in [`crate::oracle::memory`].

pub(crate) use crate::oracle::memory::{
    CancelOnDropGuard, MergePhaseGrant, OwnerRegionShare, RetainedBatchStream, RetainedBatches,
    TrackedReservation as FusedReservation, abort_and_drain_join_set,
    estimate_flat_tag_table_bytes,
};
