mod pg_tests {
    //! Who can settle a subscription operation and what settling it grants.

    use std::time::Duration;

    use chrono::{DateTime, SubsecRound as _, TimeDelta, Utc};
    use serde_json::json;
    use tracing::Instrument as _;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::subscription::{
        CycleDelinquency, DelinquencyStage, SubscriptionChange, SubscriptionPlan, SubscriptionQuote,
    };
    use wyrd_sql::TenantConn;
    use wyrd_sql::queries::subscriptions::{
        Decision, Payment, Quote, Reservation, Settlement, close, confirm, cycles, decline,
        delinquent, invoiced, operation, renew, reserve, schedule, start_quote, status,
        stop_renewal, undo,
    };
    use wyrd_sql::queries::tenant_policies::{tenant_policy, tenant_policy_entries};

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

    /// A closed workspace's new subscription ends its unpaid renewal when it was
    /// paid for up to the last moment before operator review, though Wyrd learns
    /// of it during the review. One paid for from then on is recorded as paid and
    /// leaves the review in force.
    ///
    /// # Panics
    /// Panics when the fixture fails, a payment in time leaves the workspace
    /// shut, or a late one reopens it or is lost.
    #[tokio::test]
    async fn only_a_payment_before_operator_review_ends_it() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        let plan = plan("individual", "15");
        let due_at = Utc::now().trunc_subsecs(6) - TimeDelta::days(91);
        let review_at = due_at + DelinquencyStage::Review.after();
        for (slug, paid_at, stands) in [
            ("in-time", review_at - TimeDelta::microseconds(1), false),
            ("late", review_at, true),
        ] {
            let tenant = fixture
                .seed_additional_tenant(slug)
                .await
                .expect("tenant seeds");
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            let mut bought = Vec::new();
            for at in [due_at - TimeDelta::days(32), paid_at] {
                let revision = tenant_policy(&mut conn, tenant)
                    .await
                    .expect("policy reads")
                    .expect("policy exists")
                    .revision;
                let quote = Quote {
                    request_id: Uuid::now_v7(),
                    principal: Uuid::now_v7(),
                    expected_revision: revision,
                    catalog_revision: "r1",
                    plan_name: "individual",
                    quoted_at: at,
                };
                let reserved = reserve(&mut conn, tenant, quote, |_| {
                    Decision::Pay(&plan, start_quote(&plan, at))
                });
                let Reservation::Pending(reserved) = reserved.await.expect("reserves") else {
                    panic!("the quote is reserved");
                };
                let settlement = Settlement {
                    provider_reference: "p1",
                    version: 1,
                };
                let id = reserved.operation_id;
                let paid = confirm(&mut conn, tenant, id, settlement, &payment(at)).await;
                assert!(paid.expect("confirms"), "{slug}");
                bought.push(id);
                if bought.len() == 1 {
                    let unpaid = CycleDelinquency {
                        due_at,
                        stage: DelinquencyStage::Review,
                        notices: Vec::new(),
                        ended: None,
                    };
                    sqlx::query(
                        "UPDATE wyrd.subscription_cycles SET delinquency = $2
                          WHERE data_tenant_id = $1 AND starts_at = (
                                SELECT min(starts_at) FROM wyrd.subscription_cycles
                                 WHERE data_tenant_id = $1)",
                    )
                    .bind(tenant.as_uuid())
                    .bind(sqlx::types::Json(unpaid))
                    .execute(&mut **conn.transaction())
                    .await
                    .expect("the renewal failed");
                    close(&mut conn, tenant).await.expect("closes");
                }
            }
            let held = delinquent(&mut conn, tenant).await.expect("reads");
            assert_eq!(held.is_some(), stands, "{slug}");
            let seen = status(&mut conn, tenant)
                .await
                .expect("reads")
                .expect("workspace");
            let latest = seen.cycle().expect("a cycle").latest().expect("terms");
            let recorded = latest.operation_id.map(|id| id.as_uuid());
            assert_eq!(recorded, bought.last().copied(), "{slug} is recorded");
        }
    }

    /// Reserves `plan` for `tenant` as quoted at `at` and returns the operation.
    ///
    /// # Panics
    /// Panics when it is not reserved.
    async fn reserved(
        conn: &mut TenantConn<'_>,
        tenant: DataTenantId,
        plan: &SubscriptionPlan,
        change: SubscriptionChange,
        at: DateTime<Utc>,
    ) -> Uuid {
        let revision = tenant_policy(conn, tenant)
            .await
            .expect("policy reads")
            .expect("policy exists")
            .revision;
        let quote = Quote {
            request_id: Uuid::now_v7(),
            principal: Uuid::now_v7(),
            expected_revision: revision,
            catalog_revision: "r1",
            plan_name: &plan.name,
            quoted_at: at,
        };
        let terms = SubscriptionQuote {
            change,
            ..start_quote(plan, at)
        };
        match reserve(conn, tenant, quote, |_| Decision::Pay(plan, terms))
            .await
            .expect("reserves")
        {
            Reservation::Pending(row) => row.operation_id,
            other => panic!("the quote is reserved: {other:?}"),
        }
    }

    /// The authority's answer in every case below.
    const ANSWER: Settlement<'static> = Settlement {
        provider_reference: "p1",
        version: 1,
    };

    /// An upgrade paid before its cycle ended, learned of only after the
    /// workspace's renewals were stopped and its free cycle opened, keeps what
    /// was paid and leaves the free cycle, its limits and its renewal alone.
    ///
    /// # Panics
    /// Panics when the free cycle becomes paid or the payment is lost.
    #[tokio::test]
    async fn a_late_upgrade_never_replaces_the_free_plan_that_followed() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (individual, team, free) = (
            plan("individual", "15"),
            plan("team", "49"),
            SubscriptionPlan {
                resources: serde_json::from_value(json!({ "member_limit": 3 })).expect("limits"),
                ..plan("free", "0")
            },
        );
        let operator = fixture.operator_pool();
        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let bought_at = Utc::now().trunc_subsecs(6) - TimeDelta::days(10);
        let first = reserved(
            &mut conn,
            tenant,
            &individual,
            SubscriptionChange::Start,
            bought_at,
        )
        .await;
        assert!(
            confirm(&mut conn, tenant, first, ANSWER, &payment(bought_at))
                .await
                .expect("confirms")
        );
        let paid_at = bought_at + TimeDelta::days(9);
        let upgrade = reserved(
            &mut conn,
            tenant,
            &team,
            SubscriptionChange::Upgrade,
            paid_at,
        )
        .await;
        stop_renewal(&mut conn, tenant, Uuid::now_v7(), &free)
            .await
            .expect("renewals stop");
        sqlx::query("UPDATE wyrd.subscription_cycles SET ends_at = statement_timestamp()")
            .execute(&mut **conn.transaction())
            .await
            .expect("time passes");
        renew(&mut conn, tenant).await.expect("renews");
        assert!(
            confirm(&mut conn, tenant, upgrade, ANSWER, &payment(paid_at))
                .await
                .expect("confirms")
        );

        let seen = status(&mut conn, tenant)
            .await
            .expect("reads")
            .expect("workspace");
        let [now_free, paid] = seen.cycles.as_slice() else {
            panic!("the free cycle follows the paid one: {:?}", seen.cycles);
        };
        assert_eq!(paid.latest().expect("terms").plan, team);
        assert_eq!(now_free.segments.len(), 1);
        assert_eq!(now_free.latest().expect("terms").plan, free);
        assert_eq!(now_free.scheduled, None);
        conn.commit().await.expect("commits");
        let entry = tenant_policy_entries(operator, &[tenant.as_uuid()])
            .await
            .expect("the policy reads")
            .remove(0);
        assert_eq!(entry.plan_resources.0, free.resources);
    }

    /// An upgrade whose terms were replaced after it was priced is not applied
    /// on top of the new ones: nothing is granted and the payment stays pending.
    ///
    /// # Panics
    /// Panics when it is applied or forgotten.
    #[tokio::test]
    async fn an_upgrade_priced_against_replaced_terms_is_not_applied() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let (individual, team) = (plan("individual", "15"), plan("team", "49"));
        let operator = fixture.operator_pool();
        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let at = Utc::now().trunc_subsecs(6) - TimeDelta::days(10);
        let first = reserved(
            &mut conn,
            tenant,
            &individual,
            SubscriptionChange::Start,
            at,
        )
        .await;
        confirm(&mut conn, tenant, first, ANSWER, &payment(at))
            .await
            .expect("confirms");
        let quoted_at = at + TimeDelta::days(1);
        let change = SubscriptionChange::Upgrade;
        let upgrade = reserved(&mut conn, tenant, &team, change, quoted_at).await;
        sqlx::query(
            "UPDATE wyrd.subscription_cycles
                SET segments = segments || jsonb_build_array(
                        jsonb_set(segments->0, '{effective_at}', to_jsonb($1::timestamptz)))",
        )
        .bind(quoted_at + TimeDelta::minutes(1))
        .execute(&mut **conn.transaction())
        .await
        .expect("the terms are replaced");
        conn.commit().await.expect("commits");

        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let paid = payment(quoted_at + TimeDelta::minutes(2));
        let refused = confirm(&mut conn, tenant, upgrade, ANSWER, &paid).await;
        assert!(refused.is_err(), "{refused:?}");
        drop(conn);
        let mut conn = fixture.tenant_conn().await.expect("connects");
        let seen = status(&mut conn, tenant).await.expect("reads");
        let seen = seen.expect("workspace");
        assert_eq!(
            seen.pending.as_ref().map(|row| row.operation_id),
            Some(upgrade)
        );
        let terms = seen.cycle().expect("a cycle").latest().expect("terms");
        assert_eq!(terms.plan, individual);
    }

    /// Two contradicting answers about one operation race: the refusal has not
    /// committed when the confirmation arrives. The one that wins the workspace's
    /// lock settles it, and the other grants nothing.
    ///
    /// # Panics
    /// Panics when a refused operation leaves a cycle, or the race never happens.
    #[tokio::test]
    async fn a_refusal_and_a_confirmation_never_both_apply() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let operator = fixture.operator_pool();
        let at = Utc::now().trunc_subsecs(6);
        let mut conn = operator.begin_platform_audited().await.expect("operator");
        let start = SubscriptionChange::Start;
        let bought = reserved(&mut conn, tenant, &plan("team", "49"), start, at).await;
        conn.commit().await.expect("commits");

        let mut refusing = operator.begin_platform_audited().await.expect("operator");
        assert!(
            decline(&mut refusing, tenant, bought, ANSWER)
                .await
                .expect("refuses")
        );
        let confirmed = async {
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            let granted = confirm(&mut conn, tenant, bought, ANSWER, &payment(at)).await;
            if granted.is_ok() {
                conn.commit().await.expect("commits");
            }
            granted
        };
        let refused = async {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()")
                    .execute(&mut **refusing.transaction())
                    .await
                    .expect("snapshot clears");
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database()
                        AND cardinality(pg_blocking_pids(pid)) > 0)",
                )
                .fetch_one(&mut **refusing.transaction())
                .await
                .expect("activity reads");
                if waiting {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "nothing waits");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            refusing.commit().await.expect("commits");
        };
        let (granted, ()) = tokio::join!(confirmed, refused);
        assert!(matches!(granted, Ok(false)), "{granted:?}");
        let mut conn = fixture.tenant_conn().await.expect("connects");
        let seen = status(&mut conn, tenant).await.expect("reads");
        let seen = seen.expect("workspace");
        assert_eq!((seen.cycle(), &seen.pending), (None, &None));
    }

    /// Finding the cycle of one invoice, as every signed invoice notice does,
    /// is one statement at 1 and 50 cycles, and finds only that one. The status
    /// names the oldest invoice still owed, however many later ones were paid,
    /// and never one for nothing.
    ///
    /// # Panics
    /// Panics when seeding fails, another cycle is found or owed, or the statement
    /// count grows with history.
    #[tokio::test]
    async fn an_invoice_is_found_in_one_statement_however_long_the_history() {
        let capture = StatementCapture::installed(&["invoiced"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        for (first, last) in [(1, 1), (2, 50)] {
            let operator = fixture.operator_pool();
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            sqlx::query(
                r#"INSERT INTO wyrd.subscription_cycles
                        (data_tenant_id, starts_at, ends_at, anchor_at, segments, invoice)
                 SELECT $1, 'epoch'::timestamptz + make_interval(months => g),
                        'epoch'::timestamptz + make_interval(months => g + 1), 'epoch',
                        jsonb_build_array(jsonb_build_object(
                            'operation_id', NULL, 'base_amount', '15', 'added_bytes', 0,
                            'effective_at', 'epoch'::timestamptz, 'receipt', NULL,
                            'plan', '{"name": "p", "label": "P", "resources": {},
                                      "pricing": {"currency": "USD", "base_fee": "15",
                                                  "bifrost_ingress": null}}'::jsonb)),
                        jsonb_build_object(
                            'invoice_id', lpad(g::text, 32, '0')::uuid, 'currency', 'USD',
                            'issued_at', 'epoch'::timestamptz, 'lines', '[]'::jsonb,
                            'subtotal', '15', 'excess_withheld', false, 'receipt', NULL)
                   FROM generate_series($2::int, $3::int) g"#,
            )
            .bind(tenant.as_uuid())
            .bind(first)
            .bind(last)
            .execute(&mut **conn.transaction())
            .await
            .expect("history seeds");
            conn.commit().await.expect("commits");
            let wanted: Uuid = format!("{last:032}").parse().expect("an invoice id");
            let mut conn = fixture.tenant_conn().await.expect("connects");
            capture.take();
            let found = invoiced(&mut conn, tenant, wanted)
                .instrument(tracing::info_span!("invoiced"))
                .await
                .expect("reads")
                .expect("the invoice is known");
            assert_eq!(found.invoice.map(|i| i.invoice_id), Some(wanted));
            let ran = capture.take();
            assert_eq!(ran.len(), 1, "{last} cycles: {ran:?}");
        }

        // The status finds the oldest one still owed behind all the later ones.
        let owed = async || {
            let mut conn = fixture.tenant_conn().await.expect("connects");
            let seen = status(&mut conn, tenant).await.expect("reads");
            let owed = seen.expect("workspace exists").owed;
            owed.and_then(|cycle| cycle.0.invoice.map(|i| i.invoice_id.as_u128()))
        };
        // Digits read as hexadecimal, so month 40 is `0x40`.
        for (settled, change, left) in [
            ("< 40", "{receipt,paid_at}", Some(0x40)),
            ("= 40", "{subtotal}", Some(0x41)),
            ("> 40", "{receipt,paid_at}", None),
        ] {
            let value = if change == "{subtotal}" {
                json!("0")
            } else {
                json!(Utc::now())
            };
            let operator = fixture.operator_pool();
            let mut conn = operator.begin_platform_audited().await.expect("operator");
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE wyrd.subscription_cycles
                    SET invoice = jsonb_set(invoice || jsonb_build_object('receipt',
                            jsonb_build_object('provider_reference', 'in', 'tax', NULL,
                                'total', NULL, 'paid_at', NULL, 'failed_at', NULL)), $1, $2)
                  WHERE ltrim(replace(invoice->>'invoice_id', '-', ''), '0')::int {settled}"
            )))
            .bind(
                change
                    .trim_matches(['{', '}'])
                    .split(',')
                    .collect::<Vec<_>>(),
            )
            .bind(value)
            .execute(&mut **conn.transaction())
            .await
            .expect("invoices settle");
            conn.commit().await.expect("commits");
            assert_eq!(owed().await, left, "{settled}");
        }
    }
}
