//! Integration tests for usage custody between publication and the usage
//! table.
//!
//! Tests verify:
//! - a claim groups pending contributions by hour, source, and meter version
//!   into one delivery within its row and byte bounds, and further pending
//!   contributions wait for further bounded deliveries
//! - a contribution larger than the bounds is delivered alone
//! - a lapsed delivery is taken over with its identical id and rows, a live
//!   one blocks a second delivery of its tenant, and resolution happens once
//! - one tenant's held or retried delivery never keeps another tenant from
//!   being due and claimed
//! - freshness reports the pending backlog, its oldest age, and the latest
//!   resolution
//! - one statement reads the backlog with the retention cutoff the table's
//!   declaration and the tenant's policy bound

mod pg_tests {
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use serde_json::json;
    use uuid::Uuid;
    use vala_sql::TenantConn;
    use vala_sql::queries::olap_catalog::upsert_table;
    use vala_sql::queries::table_expiration::{
        clear, put, put_tenant_default, replace_operator_retention,
    };
    use vala_sql::queries::usage::{DeliveryBounds, UsageCustody, UsageDeliveryRow};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::expiration::{ExpirationDeclaration, ExpirationHorizon};

    use crate::pg_scribe_batch_commits::pg_tests::StatementLog;

    /// One hour, in microseconds.
    const HOUR: i64 = 3_600_000_000;

    /// The usage table whose retention a tenant state reads.
    const USAGE: &str = "bifrost.system.usage_hourly";

    /// Bounds of `max_rows` rows, a body large enough for them, and `lease`.
    fn bounds(max_rows: usize, lease: Duration) -> DeliveryBounds {
        DeliveryBounds {
            max_rows,
            max_bytes: 1 << 20,
            lease,
        }
    }

    /// Records one published contribution of `tenant` at `lsn` holding
    /// `entries` of `(hour, source, bytes)`, each one row and no object.
    ///
    /// # Panics
    ///
    /// Panics when the insert fails.
    async fn contribute(
        fixture: &PgFixture,
        tenant: DataTenantId,
        lsn: i64,
        entries: &[(i64, &str, u64)],
    ) {
        let entries = entries
            .iter()
            .map(|(hour, source, bytes)| {
                json!({ "hour_start_micros": hour * HOUR, "source": source,
                        "bytes": bytes, "rows": 1, "objects": 0 })
            })
            .collect::<Vec<_>>();
        sqlx::query(
            "INSERT INTO vala.usage_contributions \
               (data_tenant_id, node_id, writer_epoch, wal_lsn_min, wal_lsn_max, meter_version, entries) \
             VALUES ($1, $2, 1, $3, $3, 1, $4)",
        )
        .bind(tenant.as_uuid())
        .bind(Uuid::nil())
        .bind(lsn)
        .bind(serde_json::Value::Array(entries))
        .execute(fixture.operator_pool().pool())
        .await
        .expect("the contribution records");
    }

    /// `(hour, source, bytes, rows)` of each delivered row.
    fn sums(rows: &[UsageDeliveryRow]) -> Vec<(i64, &str, u64, u64)> {
        rows.iter()
            .map(|row| {
                (
                    row.hour_start_micros / HOUR,
                    row.source.as_str(),
                    row.bytes,
                    row.rows,
                )
            })
            .collect()
    }

    /// Pending contributions group into bounded deliveries.
    ///
    /// Three contributions sharing two keys sum into one delivery of two
    /// rows. Under a two-row bound, a contribution whose keys would cross it
    /// waits for the next delivery, as does one that would cross a byte
    /// bound, and a contribution wider than the bound
    /// is delivered alone rather than never.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, a statement fails, or a
    /// delivery holds other rows or crosses its bound.
    #[tokio::test]
    async fn a_claim_groups_contributions_within_its_bounds() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = fixture.data_tenant_id();
        let custody = UsageCustody::new(fixture.operator_pool().clone());
        let lease = Duration::from_secs(60);
        let claim = |max_rows| custody.claim(tenant, bounds(max_rows, lease));
        contribute(&fixture, tenant, 1, &[(10, "traces", 5), (11, "logs", 7)]).await;
        contribute(&fixture, tenant, 2, &[(10, "traces", 3)]).await;
        contribute(&fixture, tenant, 3, &[(11, "logs", 1)]).await;
        let grouped = claim(4_096)
            .await
            .expect("claim runs")
            .expect("a delivery is due");
        assert_eq!(
            sums(&grouped.rows),
            [(10, "traces", 8, 2), (11, "logs", 8, 2)],
            "matching keys sum into one row each"
        );
        custody
            .complete(tenant, grouped.delivery_id)
            .await
            .expect("resolves");

        contribute(&fixture, tenant, 4, &[(12, "metrics", 2)]).await;
        contribute(&fixture, tenant, 5, &[(13, "logs", 1), (14, "logs", 1)]).await;
        let bounded = claim(2)
            .await
            .expect("claim runs")
            .expect("a delivery is due");
        assert_eq!(
            sums(&bounded.rows),
            [(12, "metrics", 2, 1)],
            "a contribution that would cross the row bound waits"
        );
        custody
            .complete(tenant, bounded.delivery_id)
            .await
            .expect("resolves");
        let waited = claim(2)
            .await
            .expect("claim runs")
            .expect("the rest is due");
        assert_eq!(sums(&waited.rows), [(13, "logs", 1, 1), (14, "logs", 1, 1)]);
        custody
            .complete(tenant, waited.delivery_id)
            .await
            .expect("resolves");

        contribute(&fixture, tenant, 7, &[(15, "traces", 1)]).await;
        contribute(&fixture, tenant, 8, &[(16, "traces", 1)]).await;
        let small = DeliveryBounds {
            max_rows: 4_096,
            max_bytes: 300,
            lease,
        };
        let sized = custody
            .claim(tenant, small)
            .await
            .expect("claim runs")
            .expect("a delivery is due");
        assert_eq!(
            sums(&sized.rows),
            [(15, "traces", 1, 1)],
            "a contribution that would cross the byte bound waits"
        );
        assert!(
            serde_json::to_vec(&sized.rows).expect("body encodes").len() <= small.max_bytes,
            "the delivered body stays within its byte bound"
        );
        custody
            .complete(tenant, sized.delivery_id)
            .await
            .expect("resolves");
        let rest = custody
            .claim(tenant, small)
            .await
            .expect("claim runs")
            .expect("the rest is due");
        assert_eq!(sums(&rest.rows), [(16, "traces", 1, 1)]);
        custody
            .complete(tenant, rest.delivery_id)
            .await
            .expect("resolves");

        contribute(
            &fixture,
            tenant,
            6,
            &[(1, "traces", 1), (2, "traces", 1), (3, "traces", 1)],
        )
        .await;
        let wide = claim(2)
            .await
            .expect("claim runs")
            .expect("an oversized contribution is still delivered");
        assert_eq!(wide.rows.len(), 3, "it is delivered alone, whole");
        custody
            .complete(tenant, wide.delivery_id)
            .await
            .expect("resolves");
        assert!(
            claim(2).await.expect("claim runs").is_none(),
            "nothing is left to deliver"
        );
    }

    /// A delivery is taken over identical once its lease lapses, a live one
    /// blocks another of its tenant, and resolution is idempotent.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, a statement fails, a takeover
    /// differs from the original, or a second delivery is claimed while one
    /// is live.
    #[tokio::test]
    async fn a_lapsed_delivery_is_taken_over_identically_and_resolves_once() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = fixture.data_tenant_id();
        let custody = UsageCustody::new(fixture.operator_pool().clone());
        contribute(&fixture, tenant, 1, &[(10, "traces", 5)]).await;

        let original = custody
            .claim(tenant, bounds(4_096, Duration::ZERO))
            .await
            .expect("claim runs")
            .expect("a delivery is due");
        contribute(&fixture, tenant, 2, &[(10, "traces", 9)]).await;
        let taken = custody
            .claim(tenant, bounds(4_096, Duration::from_secs(60)))
            .await
            .expect("claim runs")
            .expect("the lapsed delivery is taken over");
        assert_eq!(taken, original, "a takeover resends the identical delivery");
        assert!(
            custody
                .claim(tenant, bounds(4_096, Duration::from_secs(60)))
                .await
                .expect("claim runs")
                .is_none(),
            "a live delivery blocks another of its tenant"
        );

        custody
            .complete(tenant, original.delivery_id)
            .await
            .expect("resolves");
        custody
            .complete(tenant, original.delivery_id)
            .await
            .expect("resolving again changes nothing");
        let next = custody
            .claim(tenant, bounds(4_096, Duration::from_secs(60)))
            .await
            .expect("claim runs")
            .expect("the later contribution is due");
        assert_eq!(
            sums(&next.rows),
            [(10, "traces", 9, 1)],
            "the resolved contribution is never delivered again"
        );
    }

    /// One tenant's held delivery never stalls another tenant, and each
    /// tenant's freshness reports only its own backlog.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot start, a statement fails, a due tenant
    /// is missing, or freshness reports another tenant's work.
    #[tokio::test]
    async fn one_tenants_retry_never_blocks_another() {
        let fixture = PgFixture::start().await.expect("fixture");
        let retrying = fixture.data_tenant_id();
        let other = fixture
            .seed_additional_tenant("usage-other")
            .await
            .expect("second tenant");
        let custody = UsageCustody::new(fixture.operator_pool().clone());
        contribute(&fixture, retrying, 1, &[(10, "traces", 5)]).await;
        custody
            .claim(retrying, bounds(4_096, Duration::ZERO))
            .await
            .expect("claim runs")
            .expect("a delivery is due");
        contribute(&fixture, other, 1, &[(10, "logs", 3)]).await;
        contribute(&fixture, other, 2, &[(11, "logs", 4)]).await;

        let due = custody.due_tenants(10).await.expect("due tenants read");
        assert_eq!(
            due,
            [retrying, other],
            "a lapsed retry and fresh work are both due, oldest first"
        );
        let delivered = custody
            .claim(other, bounds(4_096, Duration::from_secs(60)))
            .await
            .expect("claim runs")
            .expect("the other tenant is claimed while the first retries");
        assert_eq!(delivered.tenant, other);

        let mut conn = fixture
            .vala_postgres()
            .tenant_conn(retrying)
            .await
            .expect("tenant connection");
        let (backlog, _) =
            UsageCustody::tenant_state(&mut conn, retrying, USAGE, ExpirationDeclaration::Retained)
                .await
                .expect("freshness reads");
        conn.commit().await.expect("commit");
        assert_eq!(backlog.pending, 1, "only its own contribution is pending");
        assert!(backlog.oldest_pending_at.is_some());
        assert_eq!(backlog.last_projected_at, None, "nothing was recorded yet");

        custody
            .complete(other, delivered.delivery_id)
            .await
            .expect("resolves");
        let mut conn = fixture
            .vala_postgres()
            .tenant_conn(other)
            .await
            .expect("tenant connection");
        let (backlog, _) =
            UsageCustody::tenant_state(&mut conn, other, USAGE, ExpirationDeclaration::Retained)
                .await
                .expect("freshness reads");
        conn.commit().await.expect("commit");
        assert_eq!(
            (backlog.pending, backlog.oldest_pending_at),
            (0, None),
            "a resolved tenant has no backlog"
        );
        assert!(backlog.last_projected_at.is_some());
    }

    /// Reads `PostgreSQL`'s `statement_timestamp()`.
    async fn database_now(fixture: &PgFixture) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(fixture.operator_pool().pool())
            .await
            .expect("database time")
    }

    /// One tenant-state statement reads the backlog and the retention
    /// cutoff together: an absent policy keeps the default, a stored policy
    /// replaces it but never cuts past the minimum, an operator ceiling caps
    /// the tenant's horizon (a tenant retain included) but not the minimum
    /// or a deployment horizon, which ignores tenant state, and a retained
    /// table has no cutoff. Months are
    /// calendar months in UTC, as the spec's horizon derives them.
    ///
    /// # Panics
    ///
    /// Panics when a cutoff differs from the declaration's bounding horizons
    /// at database time, or one read costs more than one statement.
    #[tokio::test]
    async fn one_statement_reads_backlog_and_retention_cutoff() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = fixture.data_tenant_id();
        contribute(&fixture, tenant, 1, &[(10, "traces", 5)]).await;
        let thirteen = ExpirationHorizon::months(13);
        let tenant_owned = ExpirationDeclaration::Tenant {
            minimum: Some(thirteen),
            default: Some(thirteen),
        };
        let state = async |declaration| {
            let before = database_now(&fixture).await;
            let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
                .await
                .expect("tenant connection");
            let (read, log) = StatementLog::capture(UsageCustody::tenant_state(
                &mut conn,
                tenant,
                USAGE,
                declaration,
            ))
            .await;
            let (backlog, cutoff) = read.expect("tenant state reads");
            conn.commit().await.expect("commit");
            assert_eq!(log.count(""), 1, "one statement reads the tenant state");
            assert_eq!(backlog.pending, 1);
            (before, cutoff, database_now(&fixture).await)
        };
        let within = |(before, cutoff, after): (DateTime<Utc>, Option<DateTime<Utc>>, _),
                      horizon: ExpirationHorizon| {
            let cutoff = cutoff.expect("a cutoff");
            let (low, high) = (
                horizon.cutoff(before).expect("cutoff before"),
                horizon.cutoff(after).expect("cutoff after"),
            );
            assert!(
                low <= cutoff && cutoff <= high,
                "{low} <= {cutoff} <= {high}"
            );
        };

        within(state(tenant_owned).await, thirteen);
        assert_eq!(state(ExpirationDeclaration::Retained).await.1, None);
        assert_eq!(
            state(ExpirationDeclaration::Tenant {
                minimum: Some(ExpirationHorizon::days(30)),
                default: None,
            })
            .await
            .1,
            None,
            "a tenant table with no policy and no default keeps everything"
        );

        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        upsert_table(
            &mut conn,
            &[4_u8; 16],
            USAGE,
            &[7_u8; 32],
            &json!({
                "partition_granularity": "day",
                "time_column": "hour_start",
                "sort_keys": [],
                "bloom_columns": []
            }),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("registration");
        put(&mut conn, USAGE, Some(ExpirationHorizon::months(24)))
            .await
            .expect("put")
            .expect("the registered table takes a policy");
        conn.commit().await.expect("commit policy");

        within(state(tenant_owned).await, ExpirationHorizon::months(24));
        let seven = ExpirationHorizon::days(7);
        within(
            state(ExpirationDeclaration::Deployment { horizon: seven }).await,
            seven,
        );
        put_shorter(&fixture, tenant).await;
        within(state(tenant_owned).await, thirteen);

        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        put_tenant_default(&mut conn, Some(ExpirationHorizon::months(36)))
            .await
            .expect("store the tenant default");
        put(&mut conn, USAGE, None)
            .await
            .expect("put")
            .expect("the registered table takes an explicit retain");
        conn.commit().await.expect("commit retain");
        assert_eq!(
            state(tenant_owned).await.1,
            None,
            "an explicit retain never inherits the tenant default"
        );
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        assert!(
            clear(&mut conn, USAGE)
                .await
                .expect("clear the rule")
                .is_some()
        );
        conn.commit().await.expect("commit clear");
        within(state(tenant_owned).await, ExpirationHorizon::months(36));

        let eighteen = ExpirationHorizon::months(18);
        ceilings(&fixture, tenant, Some(eighteen), &[]).await;
        within(state(tenant_owned).await, eighteen);
        within(
            state(ExpirationDeclaration::Deployment { horizon: seven }).await,
            seven,
        );
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        put(&mut conn, USAGE, None)
            .await
            .expect("put")
            .expect("the registered table takes an explicit retain");
        conn.commit().await.expect("commit retain");
        within(state(tenant_owned).await, eighteen);
        ceilings(
            &fixture,
            tenant,
            Some(eighteen),
            &[(USAGE.to_owned(), Some(ExpirationHorizon::months(1)))],
        )
        .await;
        within(state(tenant_owned).await, thirteen);
        ceilings(
            &fixture,
            tenant,
            Some(eighteen),
            &[(USAGE.to_owned(), None)],
        )
        .await;
        assert_eq!(
            state(tenant_owned).await.1,
            None,
            "an operator rule without a horizon lifts the operator default"
        );
    }

    /// Replaces the operator's retention ceilings for `tenant`.
    async fn ceilings(
        fixture: &PgFixture,
        tenant: DataTenantId,
        default: Option<ExpirationHorizon>,
        rules: &[(String, Option<ExpirationHorizon>)],
    ) {
        let mut operator = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator transaction");
        replace_operator_retention(&mut operator, tenant, default, rules)
            .await
            .expect("operator ceilings");
        operator.commit().await.expect("commit ceilings");
    }

    /// Stores a one-month policy, shorter than the 13-month minimum.
    async fn put_shorter(fixture: &PgFixture, tenant: DataTenantId) {
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        put(&mut conn, USAGE, Some(ExpirationHorizon::months(1)))
            .await
            .expect("put")
            .expect("the registered table takes a policy");
        conn.commit().await.expect("commit policy");
    }
}
