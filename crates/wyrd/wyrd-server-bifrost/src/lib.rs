//! Server-side Bifrost integration: role lifecycle, composition, Oracle peer
//! services, shared gRPC query stream framing, and already-authorized query
//! execution and settlement.
//!
//! Server-tier dependencies: [`wyrd_server_foundation`] and
//! [`wyrd_server_outbox`] only.

pub mod compose;
pub mod config;
pub mod data_root;
pub mod error;
pub mod grpc_stream;
pub mod oracle;
pub mod query;
pub mod state;

#[cfg(any(test, feature = "test-support"))]
pub use compose::compose_bifrost_with_test_controls;
pub use compose::{compose_bifrost, forge_compaction_worker_config, resolve_forge_config};
pub use config::{
    BifrostPeerConfig, BifrostResourceConfig, BifrostRoles, BifrostRuntimeConfig,
    BifrostRuntimeRole, BifrostStorageIoConfig, ForgeRuntimeConfig, OracleRuntimeConfig,
    PeerTlsBundle, ScribeRuntimeConfig, load_oracle_admission_translation,
};
pub use data_root::{BifrostDataRoot, BifrostDataRootError};
pub use error::BifrostBootError;
pub use grpc_stream::{QueryGrpcStream, query_status, query_stream_response};
#[cfg(any(test, feature = "test-support"))]
pub use oracle::running_entry;
pub use query::{
    AuthorizedQueryRunner, ScheduledQueryOutcome, TABLE_NOT_FOUND, arrow_decode_error,
    dispatch_authorized_query, namespace_from_wire, query_profile_recorder, register_dataset_table,
    sql_quote_text, terminal_error,
};
#[cfg(any(test, feature = "test-support"))]
pub use state::{
    ArmedQueryStreamFault, BifrostTestControls, QueryStreamFault, QueryStreamFaultController,
    QueryStreamProbeCapture, QueryStreamStall,
};
pub use state::{
    Bifrost, BifrostBuildInputs, BifrostComposition, BifrostShutdownReport, ComposedBifrost, Forge,
    ForgeCompactionRuntime, Oracle, OracleBuildInputs, RoleLifecycle, Scribe, ScribeBuildInputs,
    ScribeCoordinationRuntime, ServerGate,
};
