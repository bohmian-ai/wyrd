//! The server's one writer of self-collected platform diagnostics.
//!
//! Telemetry hands each safe diagnostic over as its span ends (see
//! `wyrd_telemetry`'s diagnostic projection). The writer stamps this
//! replica's own boot identity, refuses a record over
//! [`RECORD_BYTES`], and stages it on the process Scribe outbox under the
//! system owner as one more server span write: the outbox's linger, frame
//! splitting, batching, retry and drain carry it, and its encoded size counts
//! against the outbox's memory budget. Staging returns at once; when the
//! writer's own permits are all held, the record is dropped and counted
//! rather than waited for.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Semaphore;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::platform_telemetry::{
    RECORD_BYTES, RESOURCE_REPLICA, RESOURCE_ROLE, RESOURCE_SERVICE_NAME, RESOURCE_SERVICE_VERSION,
    SERVER_SERVICE_NAME,
};
use wyrd_spec::vala::api::NodeId;
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::ResourceSpans;
use wyrd_tonic::prost::Message as _;

use crate::config::ServerTarget;
use crate::scribe_outbox::{ScribeOutbox, ScribeWrite};

/// Most diagnostics one process holds unwritten at once, independent of the
/// tenant span copies' own pool.
pub(crate) const DIAGNOSTIC_PERMITS: usize = 2_048;

/// Counter of diagnostics dropped before staging, by `reason`: `shed` when
/// every permit is held, `oversize` above [`RECORD_BYTES`], `unattached` when
/// one ends before boot has attached the writer.
pub const PLATFORM_DIAGNOSTICS_DROPPED_TOTAL: &str = "wyrd_platform_diagnostics_dropped_total";

/// Stages this replica's safe diagnostics under the system owner.
pub(crate) struct DiagnosticWriter {
    /// The replica identity stamped on every record, from boot metadata.
    resource: Resource,
    /// Permits for diagnostics staged and not yet written or abandoned.
    permits: Arc<Semaphore>,
    /// Records staged since start.
    staged: AtomicU64,
    /// Records dropped since start.
    dropped: AtomicU64,
}

impl DiagnosticWriter {
    /// A writer stamping `replica` and `role` and this build's version.
    pub(crate) fn new(replica: NodeId, role: ServerTarget) -> Self {
        let text = |key: &str, value: String| KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value)),
            }),
        };
        Self {
            resource: Resource {
                attributes: vec![
                    text(RESOURCE_SERVICE_NAME, SERVER_SERVICE_NAME.to_owned()),
                    text(
                        RESOURCE_SERVICE_VERSION,
                        env!("CARGO_PKG_VERSION").to_owned(),
                    ),
                    text(RESOURCE_REPLICA, replica.as_uuid().to_string()),
                    text(RESOURCE_ROLE, role.name().to_owned()),
                ],
                ..Resource::default()
            },
            permits: Arc::new(Semaphore::new(DIAGNOSTIC_PERMITS)),
            staged: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Stamp `span` with this replica's identity and stage it on `outbox`,
    /// or drop and count it when it is oversized or every permit is held.
    pub(crate) fn stage(&self, outbox: &ScribeOutbox, mut span: ResourceSpans) {
        span.resource = Some(self.resource.clone());
        if span.encoded_len() > RECORD_BYTES {
            self.drop_one("oversize");
            return;
        }
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            self.drop_one("shed");
            return;
        };
        outbox.stage(
            DataTenantId::SYSTEM_OWNER,
            ScribeWrite::ServerSpans {
                attribution: Attribution::unresolved(),
                spans: Box::new(span),
                permit,
            },
        );
        self.staged.fetch_add(1, Ordering::Relaxed);
    }

    /// Records staged and dropped since this process started.
    pub(crate) fn health(&self) -> (u64, u64) {
        (
            self.staged.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
        )
    }

    /// Count one record dropped for `reason`.
    fn drop_one(&self, reason: &'static str) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(PLATFORM_DIAGNOSTICS_DROPPED_TOTAL, "reason" => reason).increment(1);
    }
}
