//! Non-blocking audit collaborator for rejected Oracle peer tickets.

use std::sync::Arc;

use bifrost_oracle::oracle::peer::{PeerSecurityAudit, PeerSecurityAuditError};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_outbox::{ScribeOutbox, audit_event_unauthenticated};
use wyrd_spec::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{
    AuditDetail, AuditOutcome, BifrostSecurityPhase, BifrostSecurityViolationKind,
};

/// Server-owned peer-security auditor staging on the process Scribe outbox.
#[derive(Clone)]
pub struct PostgresPeerSecurityAudit {
    /// The process Scribe outbox every rejection is staged on.
    audit: Arc<ScribeOutbox>,
}

impl PostgresPeerSecurityAudit {
    /// Verifies the exact durable system sentinel before enabling peer auditing.
    ///
    /// The sentinel must exist because unverified rejections stage on the
    /// platform/system chain; `audit` is the process outbox they stage on.
    ///
    /// # Errors
    /// Returns [`PeerSecurityAuditError`] when the operator capability is absent,
    /// the sentinel cannot be read, or any canonical attribute differs.
    pub async fn try_new(
        postgres: &ServerPostgres,
        audit: Arc<ScribeOutbox>,
    ) -> Result<Self, PeerSecurityAuditError> {
        let operator = postgres.operator_pool().ok_or(PeerSecurityAuditError)?;
        let sentinel: Option<(
            String,
            String,
            String,
            Option<chrono::DateTime<chrono::Utc>>,
        )> = sqlx::query_as(
            "SELECT slug, display_name, status, deleted_at
                   FROM platform.tenants
                  WHERE data_tenant_id = $1",
        )
        .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
        .fetch_optional(operator.pool())
        .await
        .map_err(|_| PeerSecurityAuditError)?;
        if sentinel
            != Some((
                "wyrd-system".to_owned(),
                "Wyrd System".to_owned(),
                "active".to_owned(),
                None,
            ))
        {
            return Err(PeerSecurityAuditError);
        }
        Ok(Self { audit })
    }

    /// Stages one scrubbed rejection under the selected trusted audit tenant.
    ///
    /// Returns immediately; the outbox commits the row in the background and
    /// counts a failed commit instead of reporting it.
    fn stage(&self, tenant_id: DataTenantId, violation: BifrostSecurityViolationKind) {
        let event = audit_event_unauthenticated(
            RequestId::now_v7(),
            "bifrost.query.security_violation",
            "bifrost.oracle.peer",
            "bifrost:query:peer_execute",
            AuditOutcome::Denied,
        )
        .with_detail(AuditDetail::BifrostSecurityViolation {
            violation,
            phase: BifrostSecurityPhase::Peer,
            query_digest: None,
            // A rejected peer or tail presenter never became an authenticated
            // Wyrd caller, so there is no verified chain to attribute.
            delegation_chain: Vec::new(),
        });
        self.audit.stage(tenant_id, event);
    }
}

impl PeerSecurityAudit for PostgresPeerSecurityAudit {
    /// Stages an untrusted-ticket rejection on the platform/system audit chain.
    fn stage_unverified_ticket_rejection(&self, violation: BifrostSecurityViolationKind) {
        self.stage(DataTenantId::SYSTEM_OWNER, violation);
    }

    /// Stages a signed-ticket rejection on the cryptographically verified tenant chain.
    fn stage_verified_ticket_violation(
        &self,
        tenant_id: DataTenantId,
        violation: BifrostSecurityViolationKind,
    ) {
        self.stage(tenant_id, violation);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use arrow::array::{Array as _, AsArray as _};
    use arrow::ipc::reader::StreamReader;
    use bifrost_oracle::catalog::{TableRef, TableUid};
    use bifrost_oracle::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
    use bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES;
    use wyrd_queue::variant::variant_cell_to_json;
    use wyrd_server_outbox::{ScribeSink, payload_ipc};
    use wyrd_spec::auth::PLATFORM_AUDIT_PRINCIPAL;

    /// One decoded row of a staged audit frame.
    struct AuditDecisionRow {
        tenant: DataTenantId,
        operation: String,
        sub_principal_id: uuid::Uuid,
        sub_principal_kind: String,
        permission: String,
        outcome: String,
        detail: Option<serde_json::Value>,
    }

    /// Scribe that acknowledges audit frames and keeps their decoded rows.
    #[derive(Default)]
    struct AuditCapturingScribe {
        decisions: Mutex<Vec<AuditDecisionRow>>,
    }

    impl AuditCapturingScribe {
        /// Take every decision captured so far.
        ///
        /// # Panics
        /// Panics when the capture lock is poisoned.
        fn audit_decisions(&self) -> Vec<AuditDecisionRow> {
            self.decisions
                .lock()
                .expect("decisions")
                .drain(..)
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl Scribe for AuditCapturingScribe {
        fn is_ready(&self) -> bool {
            true
        }

        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let ipc = payload_ipc(&frame.payload);
            let mut rows = 0_usize;
            for batch in StreamReader::try_new(std::io::Cursor::new(ipc), None).expect("ipc") {
                let batch = batch.expect("batch");
                rows += batch.num_rows();
                let ops = batch
                    .column_by_name("operation")
                    .expect("operation")
                    .as_string::<i32>();
                let subs = batch
                    .column_by_name("sub_principal_id")
                    .expect("sub")
                    .as_string::<i32>();
                let kinds = batch
                    .column_by_name("sub_principal_kind")
                    .expect("kind")
                    .as_string::<i32>();
                let perms = batch
                    .column_by_name("permission")
                    .expect("perm")
                    .as_string::<i32>();
                let outcomes = batch
                    .column_by_name("outcome")
                    .expect("outcome")
                    .as_string::<i32>();
                let details = batch.column_by_name("detail").expect("detail");
                let mut guard = self.decisions.lock().expect("decisions");
                for row in 0..batch.num_rows() {
                    let detail = if details.is_null(row) {
                        None
                    } else {
                        variant_cell_to_json(details.as_ref(), row).ok()
                    };
                    guard.push(AuditDecisionRow {
                        tenant: frame.authenticated_tenant,
                        operation: ops.value(row).to_owned(),
                        sub_principal_id: subs.value(row).parse().expect("uuid"),
                        sub_principal_kind: kinds.value(row).to_owned(),
                        permission: perms.value(row).to_owned(),
                        outcome: outcomes.value(row).to_owned(),
                        detail,
                    });
                }
            }
            Ok(FrameAdmission {
                batch_id: frame.batch_id,
                rows_accepted: u64::try_from(rows).unwrap_or(u64::MAX),
                receipt_micros: 0,
                first_commit: true,
            })
        }

        async fn resolve_write_table(
            &self,
            _tenant: DataTenantId,
            _table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            Err(ScribeError::Internal {
                detail: "test mock".to_owned(),
            })
        }
    }

    /// Production peer audit stages exact system and verified-tenant identities.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, the sentinel is rejected, the
    /// staged rejections are not written, or a written row is misattributed.
    #[tokio::test]
    async fn oracle_peer_postgres_audit_routes_security_identity_and_detail() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts");
        let postgres = ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        );
        let scribe = Arc::new(AuditCapturingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let writer = PostgresPeerSecurityAudit::try_new(&postgres, Arc::clone(&outbox))
            .await
            .expect("exact sentinel enables peer audit");
        writer.stage_unverified_ticket_rejection(BifrostSecurityViolationKind::PeerUnknownKey);
        writer.stage_verified_ticket_violation(
            fixture.data_tenant_id(),
            BifrostSecurityViolationKind::PeerAudience,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(outbox.shutdown(deadline).await, 0, "both rejections commit");

        let rows: Vec<_> = scribe
            .audit_decisions()
            .into_iter()
            .filter(|row| row.operation == "bifrost.query.security_violation")
            .collect();

        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.sub_principal_id, PLATFORM_AUDIT_PRINCIPAL.as_uuid());
            assert_eq!(row.sub_principal_kind, "service");
            assert_eq!(row.permission, "bifrost:query:peer_execute");
            assert_eq!(row.outcome, "denied");
        }
        let violation = |tenant: DataTenantId| {
            rows.iter()
                .find(|row| row.tenant == tenant)
                .and_then(|row| row.detail.as_ref())
                .and_then(|detail| detail["violation"].as_str())
                .map(ToOwned::to_owned)
        };
        assert_eq!(
            violation(DataTenantId::SYSTEM_OWNER).as_deref(),
            Some("peer_unknown_key"),
            "system audit row"
        );
        assert_eq!(
            violation(fixture.data_tenant_id()).as_deref(),
            Some("peer_audience"),
            "verified tenant audit row"
        );
    }

    /// Missing or incompatible system state prevents peer audit readiness.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, the sentinel cannot be changed,
    /// or construction succeeds without the exact sentinel.
    #[tokio::test]
    async fn oracle_peer_postgres_audit_rejects_missing_or_incompatible_sentinel() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts");
        let postgres = ServerPostgres::from_parts(
            fixture.wyrd_postgres().clone(),
            fixture.vala_postgres().clone(),
        );
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
            .execute(fixture.operator_pool().pool())
            .await
            .expect("remove sentinel");
        assert!(
            PostgresPeerSecurityAudit::try_new(
                &postgres,
                ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES)
            )
            .await
            .is_err(),
            "missing sentinel must prevent peer runtime construction"
        );

        sqlx::query(
            "INSERT INTO platform.tenants
                (data_tenant_id, slug, display_name, status)
             VALUES ($1, 'wyrd-system', 'Wrong System', 'active')",
        )
        .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
        .execute(fixture.operator_pool().pool())
        .await
        .expect("stage incompatible sentinel");
        assert!(
            PostgresPeerSecurityAudit::try_new(
                &postgres,
                ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES)
            )
            .await
            .is_err(),
            "incompatible sentinel must prevent peer runtime construction"
        );
    }
}
