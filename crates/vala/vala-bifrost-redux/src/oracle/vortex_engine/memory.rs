//! Shared DataFusion memory-pool reservation and accounting owners for the
//! Vortex aggregation engine, delegated to the single canonical owner in
//! [`crate::oracle::memory`].

pub(crate) use crate::oracle::memory::{
    IngestReservationPool, ScatterAccounting, TrackedReservation,
};
