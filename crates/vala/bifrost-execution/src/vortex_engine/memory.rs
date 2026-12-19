//! Shared DataFusion memory-pool reservation and accounting owners for the
//! Vortex aggregation engine, delegated to the single canonical owner in
//! [`crate::resources::memory`].

pub(crate) use crate::resources::memory::{IngestReservationPool, TrackedReservation};
