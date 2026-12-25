mod pg_tests {
    //! Who can settle a subscription operation and what settling it grants.

    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::subscription::SubscriptionPlan;
    use wyrd_sql::queries::subscriptions::{
        Quote, Reservation, Settlement, confirm, operation, reserve, status,
    };
    use wyrd_sql::queries::tenant_policies::tenant_policy;

    /// The SQLSTATE of a refused statement.
    ///
    /// # Panics
    /// Panics when the statement ran.
    fn refusal<T: std::fmt::Debug>(outcome: Result<T, sqlx::Error>) -> Option<String> {
        outcome
            .expect_err("the statement is refused")
            .as_database_error()
            .and_then(|error| error.code().map(Into::into))
    }

    /// A workspace reserves a change that no other workspace sees and that it
    /// cannot settle itself. Settling grants the reserved terms for one month
    /// from the confirmation, ending on a short month's last day, and does so
    /// once; nobody rewrites the terms or the settlement afterwards.
    ///
    /// # Panics
    /// Panics when the fixture fails or an outcome differs.
    #[tokio::test]
    async fn only_an_operator_session_settles_and_only_once() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let other = fixture
            .seed_additional_tenant("other")
            .await
            .expect("tenant seeds");
        let plan: SubscriptionPlan = serde_json::from_value(json!({
            "name": "individual",
            "label": "Individual",
            "pricing": {
                "currency": "USD",
                "base_fee": "15",
                "bifrost_ingress": {
                    "included_bytes": 26_843_545_600_u64,
                    "overage": { "amount": "1", "per_bytes": 1_073_741_824_u64 }
                }
            },
            "resources": { "member_limit": 1 }
        }))
        .expect("plan decodes");

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("connects");
        let policy = tenant_policy(&mut conn, tenant)
            .await
            .expect("policy reads")
            .expect("policy exists");
        let quote = Quote {
            request_id: Uuid::now_v7(),
            principal: Uuid::now_v7(),
            expected_revision: policy.revision,
            catalog_revision: "r1",
            plan_name: "individual",
            plan: Some(&plan),
        };
        let Reservation::Pending(reserved) =
            reserve(&mut conn, tenant, quote).await.expect("reserves")
        else {
            panic!("the first quote is reserved");
        };
        conn.commit().await.expect("commits");
        let id = reserved.operation_id;

        let mut foreign = fixture.tenant_conn_for(other).await.expect("connects");
        let seen = operation(&mut foreign, tenant, id).await.expect("reads");
        assert_eq!(seen, None, "another workspace sees nothing");
        drop(foreign);

        let paid = Settlement {
            provider_reference: "p1",
            version: 2,
        };
        let anchor: DateTime<Utc> = "2027-01-31T10:00:00Z".parse().expect("instant");
        let mut own = fixture.tenant_conn_for(tenant).await.expect("connects");
        let settled = confirm(&mut own, tenant, id, paid, anchor).await;
        assert_eq!(refusal(settled).as_deref(), Some("42501"));
        drop(own);

        let operator = fixture.operator_pool();
        let mut granted = Vec::new();
        for at in [anchor, anchor + TimeDelta::days(40)] {
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            granted.push(
                confirm(&mut conn, tenant, id, paid, at)
                    .await
                    .expect("settles"),
            );
            conn.commit().await.expect("commits");
        }
        assert_eq!(granted, [true, false], "only the first confirmation grants");

        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let rewritten = sqlx::query(
            "UPDATE wyrd.subscription_operations SET ends_at = ends_at + interval '1 year'",
        )
        .execute(&mut **conn.transaction())
        .await;
        assert_eq!(refusal(rewritten).as_deref(), Some("42501"));
        drop(conn);

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("connects");
        let status = status(&mut conn, tenant)
            .await
            .expect("status reads")
            .expect("workspace exists");
        let term = status.term.expect("a paid term");
        assert_eq!((term.operation_id, &term.plan.0), (id, &plan));
        assert_eq!(term.starts_at, Some(anchor));
        assert_eq!(
            term.ends_at,
            Some("2027-02-28T10:00:00Z".parse().expect("instant"))
        );
        assert_eq!(status.pending, None);
    }
}
