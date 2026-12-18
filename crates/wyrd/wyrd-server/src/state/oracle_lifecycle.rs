//! Oracle role lifecycle: construction, peer activation, readiness drain,
//! bounded shutdown, and the fatal residual check on its settlement report.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;
use vala_bifrost_redux::catalog::BifrostCatalog;
use vala_bifrost_redux::cluster::{ClusterRegistry, ClusterTask, RegisteredRole};
use vala_bifrost_redux::oracle::Oracle as OracleEngine;
#[cfg(feature = "test-support")]
use vala_bifrost_redux::oracle::OracleRuntimeInspection;
use vala_bifrost_redux::oracle::{OracleShutdownReport, RunningQueryRegistry};
use vala_bifrost_redux::resources::OracleResources;

use super::{OracleBuildInputs, RoleLifecycle, stop_role_task};
use wyrd_spec::vala::error::BifrostError;

use crate::boot::ServerBootError;

/// Owns one retained Oracle and its independent fenced server lifecycle.
#[derive(Clone)]
pub struct Oracle {
    /// Retained leader/worker query engine used by every Gate query dispatch.
    engine: Arc<OracleEngine>,
    /// Oracle-owned private peer execution service.
    peer: Arc<crate::oracle::OraclePeerRuntime>,
    /// Process-wide owner-local active-query registry.
    running_queries: Arc<RunningQueryRegistry>,
    /// Tenant-scoped controls over the exact running-query registry.
    query_controls: crate::oracle::RunningQueryControls,
    /// Root-derived Oracle resource capability.
    pub(super) resources: OracleResources,
    /// Shared current-ready cluster registry.
    pub(super) cluster: Arc<ClusterRegistry>,
    /// Exact Oracle fence registered after worker dependencies became ready.
    pub(super) registered_role: RegisteredRole,
    /// Monotonic registered-role lifecycle.
    lifecycle: RoleLifecycle,
    /// Shared tenant-qualified catalog retained by the selected data subsystem.
    pub(super) catalog: Arc<BifrostCatalog>,
    /// Process drain signal; cancelled when the supervised drain begins.
    process_drain: CancellationToken,
    /// This role's fenced heartbeat, stopped only at final role shutdown or
    /// abort so the role stays fenced, though unready, while the process drains.
    pub(super) heartbeat: Arc<ClusterTask>,
    /// Readiness value preserved by heartbeats during transport drain.
    advertise_ready: Arc<AtomicBool>,
    /// Canonical authenticated transport for owner-local lifecycle fanout.
    lifecycle_transport: Arc<crate::oracle::OracleLifecycleTransport>,
}

impl Oracle {
    /// Reports whether the injected process shutdown token reached Oracle lifecycle work.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn process_shutdown_observed_for_test(&self) -> bool {
        self.process_drain.is_cancelled() && self.engine.process_shutdown_observed_for_test()
    }

    /// Returns the exact registered Oracle role identity and fence.
    #[must_use]
    pub(crate) const fn registered_role(&self) -> &RegisteredRole {
        &self.registered_role
    }

    /// Cancels Oracle work and explicitly aborts retained role tasks without awaiting.
    ///
    /// Used only after the process deadline is exhausted. It closes role
    /// activity synchronously, aborts the heartbeat, starts no registry
    /// operation, and leaves incomplete durable cleanup to existing recovery.
    pub(crate) fn abort_shutdown(&self) {
        self.lifecycle.begin_stopping();
        self.process_drain.cancel();
        self.heartbeat.abort();
        self.engine.begin_shutdown();
    }
    /// Creates the retained query lifecycle.
    ///
    /// # Errors
    ///
    /// Returns [`wyrd_spec::vala::error::BifrostError`] when the retained role
    /// composition cannot be completed.
    ///
    /// # Panics
    ///
    /// Panics if the engine was composed without its distributed fragment
    /// dispatcher, which production Oracle composition always installs.
    pub fn new(inputs: OracleBuildInputs) -> Result<Self, wyrd_spec::vala::error::BifrostError> {
        let OracleBuildInputs {
            engine,
            catalog,
            registered_role,
            cluster,
            lifecycle_transport,
            resources,
            peer,
            process_drain,
            activated,
        } = inputs;
        let advertise_ready = Arc::new(AtomicBool::new(activated));
        let lifecycle = RoleLifecycle::serving();
        let heartbeat = Arc::new(
            Arc::clone(&cluster)
                .start_readiness_heartbeat(registered_role.clone(), Arc::clone(&advertise_ready)),
        );
        let running_queries = Arc::clone(engine.running_queries());
        // The engine already owns the distributed dispatcher, so assert the
        // composition invariant here rather than retaining a second handle that
        // nothing reads.
        assert!(
            engine.fragment_dispatcher().is_some(),
            "production Oracle composition requires its distributed dispatcher"
        );
        let query_controls = crate::oracle::RunningQueryControls::new(
            Some(Arc::clone(&running_queries)),
            Arc::clone(&lifecycle_transport),
            Arc::clone(&cluster),
        );
        Ok(Self {
            engine,
            peer,
            running_queries,
            query_controls,
            resources,
            cluster,
            registered_role,
            lifecycle,
            catalog,
            process_drain,
            heartbeat,
            advertise_ready,
            lifecycle_transport,
        })
    }

    /// Borrows the Oracle-owned private peer service.
    #[must_use]
    pub const fn peer(&self) -> &Arc<crate::oracle::OraclePeerRuntime> {
        &self.peer
    }

    /// Borrows the retained Oracle used by local Gate dispatch.
    #[must_use]
    pub fn engine(&self) -> &Arc<OracleEngine> {
        &self.engine
    }

    /// Borrows the retained query engine for existing route adapters.
    #[must_use]
    pub fn oracle(&self) -> &Arc<OracleEngine> {
        &self.engine
    }

    /// Borrows the one process-wide owner-local active-query registry.
    #[must_use]
    pub fn running_queries(&self) -> &Arc<RunningQueryRegistry> {
        &self.running_queries
    }

    /// Borrows the one boot-constructed authenticated lifecycle transport.
    #[must_use]
    pub fn lifecycle_transport(&self) -> &Arc<crate::oracle::OracleLifecycleTransport> {
        &self.lifecycle_transport
    }

    /// Returns the shared cluster registry retained by Oracle.
    #[must_use]
    pub fn cluster(&self) -> Arc<ClusterRegistry> {
        Arc::clone(&self.cluster)
    }

    /// Borrows the one tenant-authorized logical lifecycle facade.
    #[must_use]
    pub const fn query_controls(&self) -> &crate::oracle::RunningQueryControls {
        &self.query_controls
    }

    /// Captures Oracle resource reservations.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn oracle_runtime_inspection(&self) -> OracleRuntimeInspection {
        self.engine.runtime_inspection()
    }

    /// Reports startup reconciliation and lifecycle readiness, excluding saturation.
    ///
    /// Ready also requires this role's own fenced lease in the live membership
    /// snapshot, so a peer-mode Oracle restarted beside a live one is not ready
    /// until its activation publishes the lease peers route by.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.lifecycle.is_serving()
            && self.engine.is_ready()
            && self
                .cluster
                .snapshot()
                .live_oracle_at_fence(
                    self.registered_role.key.node_id,
                    self.registered_role.fencing_token,
                )
                .is_some()
    }

    /// Synchronously closes local Oracle readiness before transport cancellation.
    pub(crate) fn start_draining(&self) {
        if self.lifecycle.begin_draining() {
            metrics::gauge!("bifrost_role_ready", "role" => "oracle").set(0.0);
            self.advertise_ready.store(false, Ordering::Release);
        }
    }

    /// Activates a peer-mode Oracle fence once its private listener serves.
    ///
    /// Boot leaves a peer-mode Oracle reserved but unready so no replica routes
    /// to an unreachable socket. This advertises readiness to the heartbeat,
    /// marks the exact fence ready, republishes membership into the local
    /// engine, and requires the engine to report ready. On any failure it
    /// withdraws the advertisement and marks the fence unready again.
    ///
    /// # Errors
    ///
    /// Returns [`ServerBootError::OraclePeer`] when the role is no
    /// longer serving, the fence cannot be activated or published, or the
    /// engine is not ready after publication.
    pub async fn activate(&self) -> Result<(), ServerBootError> {
        if !self.lifecycle.is_serving() {
            return Err(ServerBootError::OraclePeer(
                "Oracle stopped serving before peer activation".to_owned(),
            ));
        }
        self.advertise_ready.store(true, Ordering::Release);
        let published = match self.cluster.activate(&self.registered_role).await {
            Ok(()) => self.cluster.refresh_snapshot().await,
            Err(error) => Err(error),
        };
        self.engine.refresh_membership(&self.cluster.snapshot());
        let activated = match published {
            Ok(()) if self.engine.is_ready() => Ok(()),
            Ok(()) => Err("Oracle role did not become ready after activation".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        if activated.is_err() {
            self.advertise_ready.store(false, Ordering::Release);
            if let Err(error) = self.cluster.deactivate(&self.registered_role).await {
                tracing::warn!(%error, "failed to withdraw Oracle readiness after activation failure");
            }
        }
        activated.map_err(ServerBootError::OraclePeer)
    }

    /// Removes durable readiness before transport draining begins.
    ///
    /// # Errors
    ///
    /// Returns the registry error when the exact Oracle fence cannot be marked
    /// unready. Local readiness still closes so the process fails closed.
    pub async fn begin_shutdown(&self) -> Result<(), vala_bifrost_redux::cluster::ClusterError> {
        self.start_draining();
        self.cluster.deactivate(&self.registered_role).await
    }

    /// Stops heartbeat, rejects/cancels Oracle work, drains, and unregisters.
    ///
    /// This method mutates only the exact Oracle fence retained at construction;
    /// a colocated Scribe role is never advanced or removed.
    ///
    /// # Cancellation
    ///
    /// Cancellation after readiness removal can leave accepted Oracle work
    /// for durable recovery. Cleanup is best-effort and never extends the
    /// caller-owned process deadline.
    pub async fn shutdown(&self, deadline: Instant) {
        let _ = self.shutdown_owner(deadline).await;
        let _ = self.shutdown_registry(deadline).await;
    }

    /// Stops Oracle-owned work and retained role tasks within `deadline`.
    ///
    /// Cancellation first closes new work. Maintenance and role tasks then
    /// drain against the unchanged process deadline; partial progress is
    /// retained for recovery when the future reaches or is dropped at expiry.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`](wyrd_spec::vala::error::BifrostError::Internal)
    /// when the heartbeat task is aborted at `deadline`, or when the engine
    /// retains admitted queries, queued queries, reserved memory, or a
    /// running peer after its drain.
    pub(crate) async fn shutdown_owner(
        &self,
        deadline: Instant,
    ) -> Result<(), wyrd_spec::vala::error::BifrostError> {
        self.lifecycle.begin_stopping();
        self.process_drain.cancel();
        let report = self.engine.shutdown(deadline).await;
        stop_role_task(&self.heartbeat, deadline, "oracle heartbeat").await?;
        require_settled(report)
    }

    /// Unregisters the exact Oracle fence within `deadline`.
    ///
    /// No registry await starts after expiry. Failure or timeout leaves the
    /// lifecycle unfinished and observable in logs rather than claiming cleanup.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`](wyrd_spec::vala::error::BifrostError::Internal)
    /// when `deadline` has already passed, or the registry unregistration
    /// fails or does not finish before it.
    pub(crate) async fn shutdown_registry(
        &self,
        deadline: Instant,
    ) -> Result<(), wyrd_spec::vala::error::BifrostError> {
        if tokio::time::Instant::now() < tokio::time::Instant::from_std(deadline) {
            match timeout_at(
                tokio::time::Instant::from_std(deadline),
                self.cluster.shutdown_role(self.registered_role.clone()),
            )
            .await
            {
                Ok(Ok(())) => {
                    self.lifecycle.finish();
                    Ok(())
                }
                Ok(Err(_)) | Err(_) => Err(wyrd_spec::vala::error::BifrostError::Internal {
                    detail: "Oracle role registry shutdown failed".to_owned(),
                }),
            }
        } else {
            Err(wyrd_spec::vala::error::BifrostError::Internal {
                detail: "Oracle role registry shutdown exceeded its deadline".to_owned(),
            })
        }
    }
}

/// Fails shutdown when `report` carries any residual Oracle ownership.
///
/// Every field is outstanding state: a live or queued query, a running peer
/// reservation, or a governed byte still held after caches and parked
/// regions were released. None is subtracted or explained away.
///
/// # Errors
///
/// Returns [`BifrostError::Internal`] naming every nonzero field.
fn require_settled(report: OracleShutdownReport) -> Result<(), BifrostError> {
    if report == OracleShutdownReport::default() {
        return Ok(());
    }
    tracing::error!(
        active_queries = report.active_queries,
        queued_queries = report.queued_queries,
        reserved_memory_bytes = report.reserved_memory_bytes,
        peer_running = report.peer_running,
        "Oracle shutdown retained admission, resource, or peer state"
    );
    Err(BifrostError::Internal {
        detail: format!(
            "Oracle shutdown retained admission, resource, or peer state: \
             active_queries={} queued_queries={} reserved_memory_bytes={} peer_running={}",
            report.active_queries,
            report.queued_queries,
            report.reserved_memory_bytes,
            report.peer_running
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each outstanding report field alone fails shutdown; only an empty
    /// report settles.
    ///
    /// # Panics
    /// Panics when a residual field reads as settled or a clean report fails.
    #[test]
    fn reset_1a_server_residual_failure() {
        assert!(require_settled(OracleShutdownReport::default()).is_ok());
        let residuals = [
            OracleShutdownReport {
                active_queries: 1,
                ..Default::default()
            },
            OracleShutdownReport {
                queued_queries: 1,
                ..Default::default()
            },
            OracleShutdownReport {
                reserved_memory_bytes: 1,
                ..Default::default()
            },
            OracleShutdownReport {
                peer_running: 1,
                ..Default::default()
            },
        ];
        for report in residuals {
            let Err(BifrostError::Internal { detail }) = require_settled(report) else {
                panic!("{report:?} must fail shutdown");
            };
            assert!(detail.contains("retained"), "{detail}");
        }
    }
}
