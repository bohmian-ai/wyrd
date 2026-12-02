//! Integration tests for `vala_sql::queries::usage::UsageAccounting`:
//! deployment `accounting_start`, Scribe `oldest_unemitted_usage_at`
//! watermark on `vala.cluster_nodes`, and `retained_cutoff`.

#[cfg(test)]
mod pg_tests {
    use chrono::{Duration, Utc};
    use uuid::Uuid;
    use vala_sql::TenantConn;
    use vala_sql::queries::usage::UsageAccounting;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::expiration::{ExpirationDeclaration, ExpirationHorizon};

    /// `UsageAccounting::state` reads `accounting_start` and the minimum
    /// `oldest_unemitted_usage_at` across live Scribe nodes in `vala.cluster_nodes`.
    ///
    /// # Panics
    /// Panics when the Postgres fixture or queries fail.
    #[tokio::test]
    async fn accounting_state_reads_start_and_live_scribe_watermark() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let accounting = UsageAccounting::new(fixture.operator_pool().clone());

        let initial = accounting.state().await.expect("state reads");
        assert!(initial.accounting_start <= Utc::now() + Duration::seconds(5));
        assert!(
            initial.oldest_unemitted_usage_at.is_none(),
            "no live Scribe nodes means no unemitted watermark"
        );

        let node_a = Uuid::now_v7();
        let node_b = Uuid::now_v7();
        let older = Utc::now() - Duration::minutes(5);
        let newer = Utc::now() - Duration::minutes(1);
        for (node_id, watermark) in [(node_a, Some(older)), (node_b, Some(newer))] {
            sqlx::query(
                "INSERT INTO vala.cluster_nodes \
                 (data_tenant_id, node_id, role, advertise_addr, fencing_token, started_at, heartbeat_at, oldest_unemitted_usage_at) \
                 VALUES ($1, $2, 'scribe', '127.0.0.1:1', 1, now(), now(), $3)",
            )
            .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
            .bind(node_id)
            .bind(watermark)
            .execute(fixture.operator_pool().pool())
            .await
            .expect("node inserts");
        }

        let with_nodes = accounting.state().await.expect("state reads with nodes");
        assert_eq!(
            with_nodes
                .oldest_unemitted_usage_at
                .map(|t| t.timestamp_micros()),
            Some(older.timestamp_micros()),
            "watermark is the oldest unemitted instant across live Scribes"
        );
    }

    /// `UsageAccounting::retained_cutoff` honors `ExpirationDeclaration::Tenant`
    /// minimums and returns `None` for `Retained`.
    ///
    /// # Panics
    /// Panics when the Postgres fixture or queries fail.
    #[tokio::test]
    async fn retained_cutoff_respects_declaration() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant conn");
        let retained = UsageAccounting::retained_cutoff(
            &mut conn,
            tenant,
            "bifrost.system.usage_hourly",
            ExpirationDeclaration::Retained,
        )
        .await
        .expect("retained cutoff reads");
        assert!(retained.is_none());

        let thirteen = Some(ExpirationHorizon::months(13));
        let bounded = UsageAccounting::retained_cutoff(
            &mut conn,
            tenant,
            "bifrost.system.usage_hourly",
            ExpirationDeclaration::Tenant {
                minimum: thirteen,
                default: thirteen,
            },
        )
        .await
        .expect("bounded cutoff reads");
        assert!(bounded.is_some());
        conn.commit().await.expect("commit");
    }
}
