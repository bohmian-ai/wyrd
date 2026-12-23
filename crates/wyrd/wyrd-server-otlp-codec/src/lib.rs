//! OTLP protobuf and JSON preflight, bounded decoding, and decoder-local
//! pooling for traces, metrics, and logs.
//!
//! Depends on no other server-tier crate and on no storage crate: ingress supplies
//! every ceiling and projected width as a [`DecodeBudget`]. Admission and `ServerGate`
//! preparation remain at the server ingress boundary.

pub mod otlp_decode;
pub mod otlp_json;
pub mod otlp_logs_decode;
pub mod otlp_logs_json;
pub mod otlp_metrics_decode;
pub mod otlp_metrics_json;
pub mod otlp_trace_json;
#[cfg(any(test, feature = "test-support"))]
pub mod projection_fixtures;

pub use otlp_decode::{
    DecodeBudget, DecodeError, DecodedTrace, OtlpDecodePlan, TracePoolCounts, decode_trace,
    preflight_trace_protobuf,
};
pub use otlp_json::{
    JsonDecodePlan, preflight_logs_json, preflight_metrics_json, preflight_trace_json,
};
pub use otlp_logs_decode::{DecodedLogs, LogPoolCounts, decode_logs, preflight_logs_protobuf};
pub use otlp_logs_json::decode_logs_json;
pub use otlp_metrics_decode::{decode_metrics_protobuf, preflight_metrics_protobuf};
pub use otlp_metrics_json::decode_metrics_json;
pub use otlp_trace_json::decode_trace_json;
