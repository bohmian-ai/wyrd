mod pg_tests {
    //! Storage coverage: gaps land with the watermark that would hide them,
    //! lost servers end every tenant's proof, stale reducers change nothing,
    //! and only the operator session can write either table.
    //!
    //! Without a database these cases fail at fixture start rather than pass.

    use std::time::Duration;

    use chrono::{DateTime, TimeDelta, Utc};
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_sql::queries::storage::admin::coverage::{
        StorageCoverageRow, advance_storage_producer, begin_storage_coverage,
        claim_storage_revision, close_storage_producer, commit_storage_hours,
        expire_storage_producers, register_storage_producer, storage_coverage,
    };
    use wyrd_sql::queries::tenant_policies::{
        ReportedStorageRow, TenantStorageSummaryRow, read_tenant_storage_summary,
        upsert_tenant_storage_summary,
    };

    /// The largest clock difference these cases accept.
    const BOUND: Duration = Duration::from_secs(5);

    async fn seed(fixture: &PgFixture, name: &str) -> Uuid {
        let slug = format!("{name}-{}", DataTenantId::new_v7().as_uuid().simple());
        fixture
            .seed_additional_tenant(&slug)
            .await
            .expect("tenant seeds")
            .as_uuid()
    }

    async fn coverage(fixture: &PgFixture, tenant: Uuid) -> StorageCoverageRow {
        storage_coverage(fixture.operator_pool(), tenant)
            .await
            .expect("coverage reads")
    }

    /// Starts `tenant`'s coverage at `from` and returns the resulting row.
    async fn covered(fixture: &PgFixture, tenant: Uuid, from: DateTime<Utc>) -> StorageCoverageRow {
        let seen = coverage(fixture, tenant).await;
        assert!(
            begin_storage_coverage(fixture.operator_pool(), tenant, &seen, from)
                .await
                .expect("baseline runs"),
            "nothing raced the baseline"
        );
        coverage(fixture, tenant).await
    }

    /// PostgreSQL keeps microseconds; so must an instant compared with it.
    fn micros(at: DateTime<Utc>) -> DateTime<Utc> {
        DateTime::from_timestamp_micros(at.timestamp_micros()).expect("in range")
    }

    #[tokio::test]
    async fn the_frontier_is_the_slowest_server_and_a_gap_lands_with_the_watermark() {
        let fixture = PgFixture::start().await.expect("fixture");
        let operator = fixture.operator_pool();
        let (gapped, whole) = (
            seed(&fixture, "gapped").await,
            seed(&fixture, "whole").await,
        );

        let new = coverage(&fixture, gapped).await;
        assert_eq!(
            (new.covered_from, new.verified_through, new.frontier),
            (None, None, None),
            "a tenant starts unproven, and no server proves nothing"
        );
        assert!(new.uncertain_from.is_some());

        let (fast, slow) = (Uuid::now_v7(), Uuid::now_v7());
        for producer in [fast, slow] {
            register_storage_producer(operator, producer)
                .await
                .expect("producer registers");
        }
        let from = micros(new.read_at) - TimeDelta::hours(3);
        covered(&fixture, gapped, from).await;
        covered(&fixture, whole, from).await;

        let ahead = micros(Utc::now()) + TimeDelta::seconds(60);
        let gap = micros(Utc::now()) - TimeDelta::minutes(5);
        let moved = advance_storage_producer(
            operator,
            fast,
            ahead,
            coverage(&fixture, whole).await.read_at,
            BOUND,
            &[(gapped, gap)],
        )
        .await
        .expect("report runs");
        assert_eq!(moved, Some(ahead));
        assert_eq!(coverage(&fixture, gapped).await.uncertain_from, Some(gap));
        let other = coverage(&fixture, whole).await;
        assert_eq!(other.uncertain_from, None, "the gap is one tenant's");
        assert!(
            other.frontier.expect("two servers") < ahead,
            "the slower server holds the frontier"
        );

        // A clock outside the bound, or an earlier instant, never moves it.
        let now = coverage(&fixture, whole).await.read_at;
        for (through, clock) in [
            (ahead + TimeDelta::hours(1), now + TimeDelta::minutes(1)),
            (from, now),
        ] {
            assert_eq!(
                advance_storage_producer(operator, fast, through, clock, BOUND, &[])
                    .await
                    .expect("report runs"),
                Some(ahead)
            );
        }

        close_storage_producer(operator, slow)
            .await
            .expect("producer closes");
        let closed = coverage(&fixture, whole).await;
        assert_eq!(
            (closed.frontier, closed.uncertain_from),
            (Some(ahead), None),
            "a clean stop holds nothing back and is no gap"
        );
        assert_eq!(
            advance_storage_producer(operator, slow, ahead, now, BOUND, &[])
                .await
                .expect("report runs"),
            None,
            "a removed producer learns it must re-register"
        );
    }

    #[tokio::test]
    async fn a_silent_server_ends_every_tenants_proof_where_it_last_reported() {
        let fixture = PgFixture::start().await.expect("fixture");
        let operator = fixture.operator_pool();
        let tenants = [seed(&fixture, "one").await, seed(&fixture, "two").await];
        let producer = Uuid::now_v7();
        register_storage_producer(operator, producer)
            .await
            .expect("producer registers");
        let from = micros(Utc::now()) - TimeDelta::hours(3);
        for tenant in tenants {
            covered(&fixture, tenant, from).await;
        }
        let proven = coverage(&fixture, tenants[0]).await.frontier;

        assert_eq!(
            expire_storage_producers(operator, Duration::from_secs(3600))
                .await
                .expect("expiry runs"),
            0,
            "a recent report is not silence"
        );
        assert_eq!(coverage(&fixture, tenants[0]).await.uncertain_from, None);

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            expire_storage_producers(operator, Duration::from_millis(1))
                .await
                .expect("expiry runs"),
            2
        );
        for tenant in tenants {
            let row = coverage(&fixture, tenant).await;
            assert_eq!(row.uncertain_from, proven);
            assert_eq!(row.frontier, None);
        }
    }

    #[tokio::test]
    async fn a_stale_reducer_and_a_raced_baseline_change_nothing() {
        let fixture = PgFixture::start().await.expect("fixture");
        let operator = fixture.operator_pool();
        let tenant = seed(&fixture, "fenced").await;
        let producer = Uuid::now_v7();
        register_storage_producer(operator, producer)
            .await
            .expect("producer registers");
        let from = micros(Utc::now()) - TimeDelta::hours(5);

        // A gap reported after the baseline read its row wins.
        let seen = coverage(&fixture, tenant).await;
        advance_storage_producer(
            operator,
            producer,
            from,
            seen.read_at,
            BOUND,
            &[(tenant, from)],
        )
        .await
        .expect("report runs");
        assert!(
            !begin_storage_coverage(operator, tenant, &seen, from)
                .await
                .expect("baseline runs")
        );
        assert_eq!(coverage(&fixture, tenant).await.covered_from, None);

        let row = covered(&fixture, tenant, from).await;
        let (first, second) = (from + TimeDelta::hours(1), from + TimeDelta::hours(2));
        let stale = claim_storage_revision(operator, tenant, row.revision, from)
            .await
            .expect("claim runs")
            .expect("the first claim wins");
        assert_eq!(
            claim_storage_revision(operator, tenant, row.revision, from)
                .await
                .expect("claim runs"),
            None,
            "a second reducer of the same read loses"
        );
        let latest = claim_storage_revision(operator, tenant, stale, from)
            .await
            .expect("claim runs")
            .expect("the next claim wins");
        assert!(
            !commit_storage_hours(operator, tenant, stale, second, second, None)
                .await
                .expect("commit runs"),
            "a superseded revision verifies nothing"
        );
        assert_eq!(
            coverage(&fixture, tenant).await.verified_through,
            Some(from)
        );
        assert!(
            commit_storage_hours(operator, tenant, latest, second, second, None)
                .await
                .expect("commit runs")
        );
        let proven = coverage(&fixture, tenant).await;
        assert_eq!(
            (proven.verified_through, proven.uncertain_from),
            (Some(second), None)
        );

        // Reclaiming from an earlier hour withdraws it until committed again,
        // and facts without a provable order end the interval there.
        let correction = claim_storage_revision(operator, tenant, latest, first)
            .await
            .expect("claim runs")
            .expect("the claim wins");
        assert_eq!(
            coverage(&fixture, tenant).await.verified_through,
            Some(first)
        );
        assert!(
            commit_storage_hours(operator, tenant, correction, first, second, Some(first))
                .await
                .expect("commit runs")
        );
        assert_eq!(coverage(&fixture, tenant).await.uncertain_from, Some(first));
    }

    /// A report's one statement sees proof withdrawn as soon as a correction
    /// claims it or a server reports a gap, whatever the last capacity
    /// measurement was stored beside, and a slower measurement never replaces
    /// a newer one.
    #[tokio::test]
    async fn a_report_reads_the_proof_as_it_stands_and_the_newest_capacity() {
        let fixture = PgFixture::start().await.expect("fixture");
        let operator = fixture.operator_pool();
        let tenant = DataTenantId::new(seed(&fixture, "reported").await).expect("tenant id");
        let report = async || -> ReportedStorageRow {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            read_tenant_storage_summary(&mut conn, tenant)
                .await
                .expect("report reads")
                .expect("capacity is measured")
        };
        let measure = async |bytes, measured_at| {
            let summary = TenantStorageSummaryRow {
                data_tenant_id: tenant.as_uuid(),
                standalone_bytes: bytes,
                bifrost_bytes: 0,
                stored_bytes: bytes,
                measured_at,
            };
            upsert_tenant_storage_summary(operator, &summary)
                .await
                .expect("capacity upserts");
        };
        let now = micros(Utc::now());
        measure(10, now).await;
        assert_eq!(report().await.reconciled_through, None, "nothing is proven");

        let hour = |hours| {
            DateTime::from_timestamp(now.timestamp().div_euclid(3600) * 3600, 0).expect("in range")
                - TimeDelta::hours(hours)
        };
        let row = covered(&fixture, tenant.as_uuid(), hour(5)).await;
        let first = claim_storage_revision(operator, tenant.as_uuid(), row.revision, hour(5))
            .await
            .expect("claim runs")
            .expect("the claim wins");
        commit_storage_hours(operator, tenant.as_uuid(), first, hour(1), now, None)
            .await
            .expect("commit runs");
        measure(20, now + TimeDelta::seconds(1)).await;
        assert_eq!(report().await.reconciled_through, Some(hour(1)));

        // The correction is claimed and never committed; capacity is untouched.
        let second = claim_storage_revision(operator, tenant.as_uuid(), first, hour(3))
            .await
            .expect("claim runs")
            .expect("the claim wins");
        assert_eq!(report().await.reconciled_through, Some(hour(3)));

        // A slower measurement restores neither its bytes nor any proof.
        measure(10, now).await;
        let reported = report().await;
        assert_eq!(reported.summary.standalone_bytes, 20);
        assert_eq!(reported.reconciled_through, Some(hour(3)));

        // A gap inside an hour cuts the proof back to that hour's start.
        commit_storage_hours(operator, tenant.as_uuid(), second, hour(1), now, None)
            .await
            .expect("commit runs");
        let producer = Uuid::now_v7();
        register_storage_producer(operator, producer)
            .await
            .expect("producer registers");
        advance_storage_producer(
            operator,
            producer,
            now,
            now,
            BOUND,
            &[(tenant.as_uuid(), hour(4) + TimeDelta::minutes(30))],
        )
        .await
        .expect("report runs");
        assert_eq!(report().await.reconciled_through, Some(hour(4)));
        let gapped = coverage(&fixture, tenant.as_uuid()).await;
        assert!(
            begin_storage_coverage(operator, tenant.as_uuid(), &gapped, hour(0))
                .await
                .expect("baseline runs")
        );
        assert!(
            !commit_storage_hours(operator, tenant.as_uuid(), second, hour(1), now, None)
                .await
                .expect("commit runs"),
            "a publication from before the baseline cannot commit over it"
        );
    }

    #[tokio::test]
    async fn a_tenant_session_sees_only_its_own_coverage_and_no_server() {
        let fixture = PgFixture::start().await.expect("fixture");
        let operator = fixture.operator_pool();
        let tenant = DataTenantId::new(seed(&fixture, "mine").await).expect("tenant id");
        let other = seed(&fixture, "theirs").await;
        register_storage_producer(operator, Uuid::now_v7())
            .await
            .expect("producer registers");
        for id in [tenant.as_uuid(), other] {
            coverage(&fixture, id).await;
        }

        for table in ["storage_coverage", "storage_producers"] {
            let forced: bool = sqlx::query_scalar(
                "SELECT relrowsecurity AND relforcerowsecurity FROM pg_class
                  WHERE oid = ('wyrd.' || $1)::regclass",
            )
            .bind(table)
            .fetch_one(operator.pool())
            .await
            .expect("catalog reads");
            assert!(forced, "wyrd.{table} forces row-level security");
        }
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let seen: Vec<Uuid> =
            sqlx::query_scalar("SELECT data_tenant_id FROM wyrd.storage_coverage")
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("tenant reads coverage");
        assert_eq!(seen, [tenant.as_uuid()]);
        // Either no rows or no privilege; never another scope's rows.
        let producers: Result<Vec<Uuid>, _> =
            sqlx::query_scalar("SELECT producer_id FROM wyrd.storage_producers")
                .fetch_all(&mut **conn.transaction())
                .await;
        assert_eq!(producers.unwrap_or_default(), Vec::<Uuid>::new());
    }
}
