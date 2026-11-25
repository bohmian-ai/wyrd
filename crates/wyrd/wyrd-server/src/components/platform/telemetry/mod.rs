//! Platform telemetry: fleet metrics from the deployment's Prometheus-compatible
//! backend and the safe diagnostics this deployment's servers self-collect.
//!
//! Nothing here reads tenant data. Metrics come from fixed, server-owned
//! queries; diagnostics are the closed projection the server stages under the
//! reserved system owner and reads back only through that owner.

mod writer;

pub(crate) use writer::DiagnosticWriter;
pub use writer::PLATFORM_DIAGNOSTICS_DROPPED_TOTAL;
