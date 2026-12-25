mod pg_tests {
    //! Who can settle a subscription operation and what settling it grants.

    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::subscription::SubscriptionPlan;
    use wyrd_sql::queries::subscriptions::{
        Decision, Payment, Quote, Reservation, Settlement, confirm, cycles, operation, reserve,
        schedule, start_quote, status, undo,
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

    /// A plan called `name` for `fee` a month, limited to one member.
    ///
    /// # Panics
    /// Panics when the plan does not decode.
    fn plan(name: &str, fee: &str) -> SubscriptionPlan {
        serde_json::from_value(json!({
            "name": name,
            "label": name,
            "pricing": {
                "currency": "USD",
                "base_fee": fee,
                "bifrost_ingress": {
                    "included_bytes": 26_843_545_600_u64,
                    "overage": { "amount": "1", "per_bytes": 1_073_741_824_u64 }
                }
            },
            "resources": { "member_limit": 1 }
        }))
        .expect("plan decodes")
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
        let plan = plan("individual", "15");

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
            quoted_at: policy.effective_from,
        };
        let Reservation::Pending(reserved) = reserve(&mut conn, tenant, quote, |now| {
            Decision::Pay(&plan, start_quote(&plan, now.read_at))
        })
        .await
        .expect("reserves") else {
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
        let settled = confirm(&mut own, tenant, id, paid, &payment(anchor)).await;
        assert_eq!(refusal(settled).as_deref(), Some("42501"));
        drop(own);

        let operator = fixture.operator_pool();
        let mut granted = Vec::new();
        for at in [anchor, anchor + TimeDelta::days(40)] {
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            granted.push(
                confirm(&mut conn, tenant, id, paid, &payment(at))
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
        let term = status.cycle().expect("a paid cycle");
        let segment = term.latest().expect("terms");
        assert_eq!(
            segment.operation_id.map(|id| id.as_uuid()),
            Some(id),
            "the term names its operation"
        );
        assert_eq!(segment.plan, plan);
        assert_eq!(
            (term.starts_at, term.ends_at),
            (anchor, "2027-02-28T10:00:00Z".parse().expect("instant"))
        );
        assert_eq!(status.pending, None);
        let rewritten = sqlx::query(
            "INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments)
             SELECT data_tenant_id, ends_at, ends_at + interval '1 day', anchor_at, segments
               FROM wyrd.subscription_cycles",
        )
        .execute(&mut **conn.transaction())
        .await;
        assert_eq!(
            refusal(rewritten).as_deref(),
            Some("42501"),
            "a workspace cannot grant itself a cycle"
        );
        drop(conn);
        let mut foreign = fixture.tenant_conn_for(other).await.expect("connects");
        let from = DateTime::<Utc>::UNIX_EPOCH;
        assert_eq!(
            cycles(&mut foreign, tenant, from).await.expect("reads"),
            [],
            "another workspace sees no cycle"
        );
    }

    /// The authority's confirmation at `at`, without tax.
    fn payment(at: DateTime<Utc>) -> Payment {
        Payment {
            confirmed_at: at,
            tax: None,
            total: None,
        }
    }

    /// A plan paid for on January 30 renews on every later month's 30th, or
    /// its last day, however many renewals were missed, each cycle starting
    /// where the last ended with one full allowance. A cancellation can be
    /// undone without touching the cycle, another change cannot be scheduled
    /// beside it, and at the boundary it starts one free cycle on its own
    /// anniversary.
    ///
    /// # Panics
    /// Panics when the fixture fails or a boundary, plan or grant differs.
    #[tokio::test]
    async fn cycles_keep_their_anniversary_and_apply_one_scheduled_change() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let operator = fixture.operator_pool();
        let (individual, free) = (plan("individual", "15"), plan("free", "0"));
        let anchor: DateTime<Utc> = "2024-01-30T14:00:00Z".parse().expect("instant");

        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let quote = |revision, plan_name| Quote {
            request_id: Uuid::now_v7(),
            principal: Uuid::now_v7(),
            expected_revision: revision,
            catalog_revision: "r1",
            plan_name,
            quoted_at: anchor,
        };
        let revision = tenant_policy(&mut conn, tenant)
            .await
            .expect("policy reads")
            .expect("policy exists")
            .revision;
        let Reservation::Pending(reserved) =
            reserve(&mut conn, tenant, quote(revision, "individual"), |_| {
                Decision::Pay(&individual, start_quote(&individual, anchor))
            })
            .await
            .expect("reserves")
        else {
            panic!("the first quote is reserved");
        };
        let settlement = Settlement {
            provider_reference: "p1",
            version: 1,
        };
        assert!(
            confirm(
                &mut conn,
                tenant,
                reserved.operation_id,
                settlement,
                &payment(anchor)
            )
            .await
            .expect("confirms")
        );
        let mut found = cycles(&mut conn, tenant, anchor).await.expect("cycles");
        found.reverse();
        let starts: Vec<String> = found
            .iter()
            .take(15)
            .map(|cycle| cycle.starts_at.format("%F %H:%M").to_string())
            .collect();
        assert_eq!(
            starts,
            [
                "2024-01-30 14:00",
                "2024-02-29 14:00",
                "2024-03-30 14:00",
                "2024-04-30 14:00",
                "2024-05-30 14:00",
                "2024-06-30 14:00",
                "2024-07-30 14:00",
                "2024-08-30 14:00",
                "2024-09-30 14:00",
                "2024-10-30 14:00",
                "2024-11-30 14:00",
                "2024-12-30 14:00",
                "2025-01-30 14:00",
                "2025-02-28 14:00",
                "2025-03-30 14:00",
            ]
        );
        for pair in found.windows(2) {
            assert_eq!(pair[0].ends_at, pair[1].starts_at, "no gap or overlap");
            assert_eq!(pair[1].segments.len(), 1);
            assert_eq!(pair[1].segments[0].added_bytes, individual.included_bytes());
        }

        // Cancel, undo, cancel again.
        let before = status(&mut conn, tenant)
            .await
            .expect("reads")
            .expect("workspace");
        let current = before.cycle().expect("a cycle").clone();
        let cancel = quote(before.policy_revision, "free");
        assert!(
            schedule(&mut conn, tenant, cancel, &free)
                .await
                .expect("schedules")
        );
        assert!(
            !schedule(&mut conn, tenant, cancel, &free)
                .await
                .expect("answers"),
            "the quote is outdated once used"
        );
        let waiting = status(&mut conn, tenant)
            .await
            .expect("reads")
            .expect("workspace");
        let scheduled = waiting.cycle().and_then(|cycle| cycle.scheduled.clone());
        let scheduled = scheduled.expect("scheduled").schedule_id;
        for (schedule_id, undone) in [
            (cancel.request_id, false),
            (scheduled, true),
            (scheduled, false),
        ] {
            let answer = undo(&mut conn, tenant, schedule_id).await.expect("answers");
            assert_eq!(answer, undone, "only the scheduled change is undone");
        }
        let after = status(&mut conn, tenant)
            .await
            .expect("reads")
            .expect("workspace");
        assert_eq!(after.cycle(), Some(&current), "undo restores the cycle");
        assert_ne!(after.policy_revision, before.policy_revision);
        assert!(
            schedule(
                &mut conn,
                tenant,
                quote(after.policy_revision, "free"),
                &free
            )
            .await
            .expect("schedules")
        );
        // The boundary passes: the current cycle ends now.
        sqlx::query(
            "UPDATE wyrd.subscription_cycles
                SET ends_at = statement_timestamp()
              WHERE starts_at = $1",
        )
        .bind(current.starts_at)
        .execute(&mut **conn.transaction())
        .await
        .expect("time passes");
        for _ in 0..2 {
            wyrd_sql::queries::subscriptions::renew(&mut conn, tenant)
                .await
                .expect("renews");
        }
        let ended = status(&mut conn, tenant)
            .await
            .expect("reads")
            .expect("workspace");
        let [now_free, paid] = ended.cycles.as_slice() else {
            panic!("the free cycle follows the paid one");
        };
        assert_eq!(now_free.starts_at, paid.ends_at);
        assert_eq!(now_free.anchor_at, paid.ends_at, "its own anniversary");
        assert_eq!(now_free.latest().expect("terms").plan, free);
        assert_eq!(now_free.scheduled, None);
    }
}
