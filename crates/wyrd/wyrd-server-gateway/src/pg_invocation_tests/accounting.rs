//! Limits, budgets, and usage: admission exposure, settlement, and
//! synchronization across replicas.

use super::*;

/// Stores another server's committed tenant spend of `[start, end)`, as a
/// server that stopped with that spend would have left it.
///
/// # Panics
/// Panics when the tenant connection, write, or commit fails.
async fn seed_spend(
    fixture: &PgFixture,
    tenant: DataTenantId,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
    spend: &str,
) {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query(
        "INSERT INTO wyrd.gateway_usage_spend \
         (data_tenant_id, subject, target, period_start, period_end, server_id, spend) \
         VALUES (wyrd.current_tenant(), '\"tenant\"', '\"all\"', $1, $2, $3, $4::numeric)",
    )
    .bind(start)
    .bind(end)
    .bind(Uuid::now_v7())
    .bind(spend)
    .execute(&mut **conn.transaction())
    .await
    .expect("spend seeds");
    conn.commit().await.expect("spend seed commits");
}

/// Attempt that fails before reaching the provider, so nothing is billed.
fn failed_before_dispatch() -> AttemptResult {
    AttemptResult::Failed {
        class: FailureClass::BeforeDispatch,
        usage: AttemptUsage::default(),
    }
}

/// Sums tokens every server persisted across every limit window of `tenant`.
async fn window_tokens(fixture: &PgFixture, tenant: DataTenantId) -> i64 {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let tokens: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(tokens), 0)::bigint FROM wyrd.gateway_usage_windows",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("window tokens read");
    conn.commit().await.expect("window read commits");
    tokens
}

/// Two replicas share limits and budgets once their usage synchronizes: a
/// parked call's concurrency and reservation on one replica, persisted in the
/// background, refuse admission on the other before any dispatch, settlement
/// releases the unused reservation, and an unbounded call is rejected where a
/// budget applies.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_admission_shares_limits_and_budgets_once_synchronized() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, second) = (Scripted::shared(), Scripted::shared());
    let a = replica(&fixture, first.clone()).await;
    let b = replica(&fixture, second.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Principal {
            principal_id: principal(1),
        },
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes");
    configure(
        &a,
        tenant,
        json!([limit]),
        daily_budget("0.02"),
        "allow_unpriced",
    )
    .await;
    let held = invoker(tenant, 1, [open_access()]);
    let other = invoker(tenant, 2, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    first.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (a, held, request) = (a.clone(), held.clone(), bounded());
        async move { GatewayInvocation::new(&a).invoke(&held, request).await }
    });
    first.entered().await;
    sync(&a, tenant).await;
    GatewayAdministration::new(&b).warm(tenant).await;

    let on_b = GatewayInvocation::new(&b);
    match on_b.invoke(&held, bounded()).await {
        Err(WyrdError::GatewayLimitExceeded { details, .. }) => {
            let retry = details["retry_after_seconds"]
                .as_i64()
                .expect("retry after");
            assert!((1..=60).contains(&retry), "{details}");
        }
        other => panic!("expected the lease on replica A to refuse replica B: {other:?}"),
    }
    let over = on_b
        .invoke(&other, bounded())
        .await
        .expect_err("reservation spans replicas");
    assert!(
        matches!(over, WyrdError::GatewayBudgetExceeded { .. }),
        "{over:?}"
    );
    let unbounded = on_b
        .invoke(&other, request("dep-a/a", None, Duration::from_secs(30)))
        .await
        .expect_err("a budget requires a cost bound");
    assert!(
        matches!(unbounded, WyrdError::GatewayCostUnbounded { .. }),
        "{unbounded:?}"
    );
    assert!(
        second.seen().is_empty(),
        "refused admissions never dispatch"
    );

    first.release(1);
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&a).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0006").expect("cost"),
        "settlement replaces the hold with the actual cost"
    );

    second.push(Step::Return(completed(100, 50)));
    second.push(Step::Return(completed(100, 50)));
    sync(&b, tenant).await;
    on_b.invoke(&other, bounded())
        .await
        .expect("settlement frees the budget");
    drain_gateway(&b).await;
    on_b.invoke(&held, bounded())
        .await
        .expect("accounting releases the lease");
    assert_eq!(second.seen(), ["dep-a", "dep-a"]);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
}

/// Admission never assumes an unloaded tenant is unlimited and never
/// refuses it for being unloaded: a replica started after configuration
/// reads the tenant's snapshot and usage through on its first call and
/// admits it without a retry; a restarted replica sees a running call's
/// committed concurrency; and a policy change another replica writes
/// applies once its notification reloads the snapshot.
///
/// # Panics
///
/// Panics when the fixture or a call fails, a cold call is refused or
/// dispatches more than once, or a limit applies differently.
#[tokio::test]
async fn usage_cache_bounds_staleness_restarts_and_policy_changes() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, cold_dispatch) = (Scripted::shared(), Scripted::shared());
    let a = replica(&fixture, first.clone()).await;
    let concurrency = |calls: u64| {
        json!([serde_json::to_value(GatewayLimit {
            subject: GatewayLimitSubject::Tenant,
            target: GatewayPolicyTarget::All,
            requests_per_minute: None,
            tokens_per_minute: None,
            concurrent_calls: NonZeroU64::new(calls),
        })
        .expect("limit encodes")])
    };
    configure(&a, tenant, concurrency(1), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    let cold = replica(&fixture, cold_dispatch.clone()).await;
    cold_dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&cold)
        .invoke(&caller, call())
        .await
        .expect("an unloaded tenant's first call reads through and is admitted");
    assert_eq!(
        cold_dispatch.seen(),
        ["dep-a"],
        "only the admitted call dispatched"
    );
    drain_gateway(&cold).await;

    first.push(Step::Park(completed(10, 5)));
    let parked = tokio::spawn({
        let (a, caller, request) = (a.clone(), caller.clone(), call());
        async move { GatewayInvocation::new(&a).invoke(&caller, request).await }
    });
    first.entered().await;
    sync(&a, tenant).await;
    let dispatch = Scripted::shared();
    let restarted = replica(&fixture, dispatch.clone()).await;
    warm(&restarted, [tenant]).await;
    let over = GatewayInvocation::new(&restarted)
        .invoke(&caller, call())
        .await
        .expect_err("the running call holds the limit");
    assert!(
        matches!(over, WyrdError::GatewayLimitExceeded { .. }),
        "{over:?}"
    );

    configure(&a, tenant, concurrency(2), json!([]), "allow_unpriced").await;
    reloaded(&restarted, tenant, |snapshot| {
        snapshot.governance.limits.len() == 1
            && snapshot.governance.limits[0].concurrent_calls == NonZeroU64::new(2)
    })
    .await;
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&restarted)
        .invoke(&caller, call())
        .await
        .expect("the raised limit admits beside the running call");

    first.release(1);
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&a).await;
    drain_gateway(&restarted).await;
}

/// Shutdown drain retries usage a failed write left unpersisted: a write
/// that fails while storage recovers before the deadline commits each
/// server's usage once and reports a clean drain, and one that keeps
/// failing returns at its deadline reporting an incomplete drain.
///
/// Each replica's background work stops first, as in server shutdown, so
/// only drain writes. Storage fails by the usage window table disappearing.
///
/// # Panics
/// Panics when the fixture or a call fails, drain misreports, overruns its
/// deadline, or a server's usage is persisted other than once.
#[tokio::test]
async fn gateway_drain_retries_usage_writes_until_commit_or_deadline() {
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    let failures = || {
        traces
            .text()
            .matches("gateway usage synchronization failed")
            .count()
    };
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let limits = json!([serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: NonZeroU64::new(100),
        tokens_per_minute: None,
        concurrent_calls: None,
    })
    .expect("limit encodes")]);
    let (recovering, lost) = (Scripted::shared(), Scripted::shared());
    let recovering_state = replica(&fixture, recovering.clone()).await;
    let lost_state = replica(&fixture, lost.clone()).await;
    configure(
        &recovering_state,
        tenant,
        limits,
        json!([]),
        "allow_unpriced",
    )
    .await;
    warm(&lost_state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    for (state, dispatch) in [(&recovering_state, &recovering), (&lost_state, &lost)] {
        dispatch.push(Step::Return(completed(10, 5)));
        GatewayInvocation::new(state)
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)))
            .await
            .expect("the call is admitted");
        state.shutdown_token.cancel();
    }

    let admin = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query(sql)
                .execute(&admin)
                .await
                .expect("usage window table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_usage_windows RENAME TO gateway_usage_windows_hidden").await;

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(500);
    assert!(
        !lost_state
            .gateway
            .drain(lost_state.postgres.wyrd(), deadline)
            .await,
        "usage still unpersisted at the deadline is an incomplete drain"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drain returns at its deadline"
    );

    let before = failures();
    let restore = async {
        while failures() == before {
            tokio::task::yield_now().await;
        }
        rename("ALTER TABLE wyrd.gateway_usage_windows_hidden RENAME TO gateway_usage_windows")
            .await;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (drained, ()) = tokio::join!(
        recovering_state
            .gateway
            .drain(recovering_state.postgres.wyrd(), deadline),
        restore,
    );
    assert!(drained, "a write that recovers before the deadline drains");
    assert_eq!(
        window_requests(&fixture, tenant).await,
        1,
        "the recovered server's call is persisted once and the lost one never"
    );
}

/// Another server's committed spend keeps counting after that server
/// stops, and a deadline-exceeded call captures unknown usage and cost and
/// keeps its full reserved cost.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_ledger_settles_unknown_cost_at_reservation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    configure(&state, tenant, json!([]), daily_budget("0.01"), "reject").await;
    capture_metadata(&state, tenant).await;
    let day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc();
    seed_spend(&fixture, tenant, day, day + TimeDelta::days(1), "0.005").await;

    dispatch.push(Step::Hang);
    let error = GatewayInvocation::new(&state)
        .invoke(
            &invoker(tenant, 1, [open_access()]),
            request("dep-a/a", Some((100, 100)), Duration::from_millis(300)),
        )
        .await
        .expect_err("the attempt outlives the deadline");
    let WyrdError::GatewayDeadlineExceeded { details, .. } = &error else {
        panic!("expected deadline exceeded: {error:?}");
    };
    let call_id: GatewayCallId =
        serde_json::from_value(details["call_id"].clone()).expect("call id detail");
    assert_eq!(dispatch.seen(), ["dep-a"], "it timed out after dispatch");

    drain_gateway(&state).await;
    let row = captured(&scribe, call_id);
    assert_eq!(row["outcome"], "timed_out", "{row}");
    assert!(
        row.get("usage").is_none() && row.get("cost").is_none(),
        "{row}"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.007").expect("cost"),
        "the stopped server's spend plus the full 0.002 hold"
    );
}

/// A reservation covers every billable `(candidate, deployment)` attempt, a
/// longer period's spend sharing the day's start never counts against the
/// day budget, and a call that bills nothing releases its whole reservation.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_budget_reservations_cover_attempts_in_exact_periods() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), daily_budget("0.03"), "reject").await;
    let day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc();
    seed_spend(&fixture, tenant, day, day + TimeDelta::days(31), "0.025").await;
    warm(&state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(1000, 500)));
    GatewayInvocation::new(&state)
        .invoke(&caller, bounded())
        .await
        .expect("the day budget ignores the longer period's spend");
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.012").expect("cost"),
        "both billable attempts are charged"
    );

    // A fresh replica attempts both deployments.
    let fresh = replica(&fixture, dispatch.clone()).await;
    warm(&fresh, [tenant]).await;
    dispatch.push(Step::Return(failed_before_dispatch()));
    dispatch.push(Step::Return(failed_before_dispatch()));
    let error = GatewayInvocation::new(&fresh)
        .invoke(&caller, bounded())
        .await
        .expect_err("no attempt reaches a provider");
    assert!(
        matches!(error, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{error:?}"
    );
    drain_gateway(&fresh).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.012").expect("cost"),
        "an unbilled call releases its whole reservation"
    );
    drain_gateway(&state).await;
}

/// Each `(subject, target)` budget's committed spend of today's day
/// periods, summed over servers, as `(subject, target, spend)` JSON text
/// triples sorted bytewise.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn day_spend_by_budget(
    fixture: &PgFixture,
    tenant: DataTenantId,
) -> Vec<(String, String, String)> {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let mut rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT subject::text, target::text, SUM(spend)::text FROM wyrd.gateway_usage_spend \
         WHERE period_end - period_start = interval '1 day' GROUP BY subject, target",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("spend reads");
    conn.commit().await.expect("spend read commits");
    rows.sort();
    rows
}

/// Budgets with Tenant, Principal, and Role subjects over All, Deployment,
/// and Model targets each charge the actual provider attempts their target
/// covers, through in-memory reservation and settlement with no SQL on the
/// warm path:
///
/// 1. a billed failure on the requested deployment and its fallback's
///    completion charge the deployment and model budgets one attempt each,
///    and the tenant-wide budget their sum once;
/// 2. a report-only budget past its amount admits, while an exhausted
///    rejecting deployment budget removes only the candidate it covers, so
///    the call falls back before dispatch and the rejecting budget is not
///    charged;
/// 3. an unbounded call drops the candidate a rejecting budget covers, is
///    admitted where only report-only budgets apply, and its known actual
///    cost is still charged.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn gateway_budgets_charge_actual_attempts_by_target_and_action() {
    let capture = wyrd_dev_fixtures::statements::StatementCapture::installed(&["gateway_cache"]);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let caller_id = principal(1);
    configure(
        &state,
        tenant,
        json!([]),
        json!([
            {"subject": "tenant", "target": "all", "period": "calendar_day_utc",
             "amount": "0.001", "currency": "USD"},
            {"subject": {"principal": {"principal_id": caller_id}},
             "target": {"deployment": {"deployment": "dep-a"}},
             "period": "calendar_day_utc", "amount": "0.008", "currency": "USD",
             "on_exhaustion": "reject"},
            {"subject": {"role": {"role_name": "ops"}},
             "target": {"model": {"model": model("dep-b/b")}},
             "period": "calendar_day_utc", "amount": "1", "currency": "USD",
             "on_exhaustion": "allow_and_report"},
        ]),
        "allow_unpriced",
    )
    .await;
    warm(&state, [tenant]).await;
    let mut caller = invoker(tenant, 1, [open_access()]);
    caller
        .principal
        .roles
        .push(wyrd_runtime::RoleRef::new("ops").expect("role name"));
    let invocation = GatewayInvocation::new(&state);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));
    let expect = |all: &str, deployment: &str, model: &str| {
        let caller_id = caller_id.as_uuid();
        let mut rows = vec![
            (
                "\"tenant\"".to_owned(),
                "\"all\"".to_owned(),
                all.to_owned(),
            ),
            (
                format!("{{\"principal\": {{\"principal_id\": \"{caller_id}\"}}}}"),
                "{\"deployment\": {\"deployment\": \"dep-a\"}}".to_owned(),
                deployment.to_owned(),
            ),
            (
                "{\"role\": {\"role_name\": \"ops\"}}".to_owned(),
                "{\"model\": {\"model\": {\"model\": \"b\", \"deployment\": \"dep-b\"}}}"
                    .to_owned(),
                model.to_owned(),
            ),
        ];
        rows.sort();
        rows
    };
    let span = || tracing::info_span!("gateway_cache_budgets");

    // Settlement runs in the call's own `gateway.execute` span, so the
    // capture must see SQL there for its later silence to mean anything.
    let settling = span().in_scope(|| tracing::info_span!("gateway.execute"));
    capture.take();
    day_spend(&fixture, tenant).instrument(settling).await;
    assert!(
        capture
            .take()
            .iter()
            .any(|(_, sql)| sql.contains("gateway_usage_spend")),
        "a read during a measured call is captured"
    );

    // Each bounded attempt costs 1000 * 2 / 1M + 500 * 8 / 1M = 0.006.
    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(1000, 500)));
    capture.take();
    invocation
        .invoke(&caller, bounded())
        .instrument(span())
        .await
        .expect("a report-only budget past its amount admits");
    assert_eq!(capture.take(), Vec::new(), "warm budgets issue no SQL");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-b"]);
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.012", "0.006", "0.006"),
        "each attempt charges the budgets its actual deployment and model match"
    );

    // dep-a's budget holds 0.006 of 0.008: another 0.006 cannot fit.
    dispatch.push(Step::Return(completed(100, 50)));
    capture.take();
    invocation
        .invoke(&caller, bounded())
        .instrument(span())
        .await
        .expect("the uncovered fallback is admitted");
    assert_eq!(capture.take(), Vec::new(), "warm budgets issue no SQL");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-b", "dep-b"],
        "the exhausted rejecting budget's candidate is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.0126", "0.006", "0.0066"),
        "the fallback's 0.0006 is charged where its target matches"
    );

    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("report-only budgets admit an unbounded call");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-b", "dep-b", "dep-b"],
        "a rejecting budget's unbounded candidate is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.0132", "0.006", "0.0072"),
        "a known actual cost is charged though it was unbounded at admission"
    );
}

/// Every Tenant, Principal, and Role subject budget over All, Deployment,
/// and Model targets charges exactly the attempts its target covers: a billed
/// failure on `dep-a/a` (0.006) and its `dep-b/b` fallback's completion
/// (0.0006) charge each All budget their sum, each `dep-a` Deployment budget
/// the first attempt, and each `dep-b/b` Model budget the second, while
/// budgets of another principal or role are not charged.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn gateway_budgets_charge_every_subject_and_target_combination() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let caller_id = principal(1);
    let subjects = [
        json!("tenant"),
        json!({"principal": {"principal_id": caller_id}}),
        json!({"role": {"role_name": "ops"}}),
    ];
    let targets = [
        (json!("all"), "0.0066"),
        (json!({"deployment": {"deployment": "dep-a"}}), "0.006"),
        (json!({"model": {"model": model("dep-b/b")}}), "0.0006"),
    ];
    let budget = |subject: &Value, target: &Value| {
        json!({"subject": subject, "target": target, "period": "calendar_day_utc",
            "amount": "1", "currency": "USD"})
    };
    let mut budgets: Vec<Value> = subjects
        .iter()
        .flat_map(|subject| targets.iter().map(|(target, _)| budget(subject, target)))
        .collect();
    budgets.push(budget(
        &json!({"principal": {"principal_id": principal(2)}}),
        &json!("all"),
    ));
    budgets.push(budget(
        &json!({"role": {"role_name": "other"}}),
        &json!("all"),
    ));
    configure(&state, tenant, json!([]), json!(budgets), "allow_unpriced").await;
    warm(&state, [tenant]).await;
    let mut caller = invoker(tenant, 1, [open_access()]);
    caller
        .principal
        .roles
        .push(wyrd_runtime::RoleRef::new("ops").expect("role name"));

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
        )
        .await
        .expect("the fallback answers");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-b"]);
    drain_gateway(&state).await;

    let mut expected: Vec<(Value, Value, GatewayCost)> = subjects
        .iter()
        .flat_map(|subject| {
            targets.iter().map(|(target, spend)| {
                (
                    subject.clone(),
                    target.clone(),
                    GatewayCost::parse(spend).expect("cost"),
                )
            })
        })
        .collect();
    let mut charged: Vec<(Value, Value, GatewayCost)> = day_spend_by_budget(&fixture, tenant)
        .await
        .into_iter()
        .map(|(subject, target, spend)| {
            (
                serde_json::from_str(&subject).expect("subject json"),
                serde_json::from_str(&target).expect("target json"),
                GatewayCost::parse(&spend).expect("spend decodes"),
            )
        })
        .collect();
    let order = |row: &(Value, Value, GatewayCost)| (row.0.to_string(), row.1.to_string());
    expected.sort_by_key(order);
    charged.sort_by_key(order);
    assert_eq!(
        charged, expected,
        "each applicable budget charges exactly the attempts its target covers"
    );
}

/// A report-only budget is charged only the known cost of the attempts its
/// target covers, so an unpriced attempt's cost stays unknown rather than
/// being spent as zero or as the bound of a candidate that never ran, and the
/// separately configured `reject` unknown-cost policy still refuses an
/// unpriced candidate where only report-only budgets apply.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn report_only_budgets_leave_unpriced_cost_unknown() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    let report_only = json!([{"subject": "tenant", "target": "all",
        "period": "calendar_day_utc", "amount": "1", "currency": "USD"}]);
    configure(
        &state,
        tenant,
        json!([]),
        report_only.clone(),
        "allow_unpriced",
    )
    .await;
    capture_metadata(&state, tenant).await;
    warm(&state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    // `dep-a/u` has no price; its `dep-b/b` fallback bounds at 0.006.
    let unpriced = || request("dep-a/u", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Return(completed(1000, 500)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("a report-only budget admits an unpriced call");
    assert_eq!(dispatch.seen(), ["dep-a"]);
    drain_gateway(&state).await;
    let row = scribe
        .calls()
        .last()
        .cloned()
        .expect("the call is recorded");
    assert_eq!(row["outcome"], "succeeded", "{row:?}");
    assert!(row.get("cost").is_none(), "its cost stays unknown: {row:?}");
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::zero(),
        "neither zero nor the fallback's bound is spent as its cost"
    );

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("the priced fallback answers");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a", "dep-b"]);
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0006").expect("cost"),
        "only the priced fallback's known cost is spent"
    );

    configure(&state, tenant, json!([]), report_only, "reject").await;
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("the priced fallback answers");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-a", "dep-b", "dep-b"],
        "the unknown-cost policy drops the unpriced candidate before dispatch"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0012").expect("cost")
    );
}

/// A token limit holds the call's bounded token exposure at admission so a
/// concurrent call cannot oversubscribe it, rejects unbounded exposure, and
/// settles actual tokens into the admission window even after that minute.
/// Settlement prunes only windows older than the previous minute, so the
/// late call is admitted one minute back.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_token_limits_hold_exposure_in_the_admission_window() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(3200),
        concurrent_calls: None,
    })
    .expect("limit encodes");
    configure(&state, tenant, json!([limit]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    // 1500 bounded tokens per attempt over two deployments hold 3000.
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    dispatch.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), bounded());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered().await;
    sync(&state, tenant).await;
    assert_eq!(window_tokens(&fixture, tenant).await, 3000);
    let invocation = GatewayInvocation::new(&state);
    let held = invocation
        .invoke(&caller, bounded())
        .await
        .expect_err("the hold refuses a second exposure");
    assert!(
        matches!(held, WyrdError::GatewayLimitExceeded { .. }),
        "{held:?}"
    );
    let unbounded = invocation
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)))
        .await
        .expect_err("unbounded exposure cannot pass a token limit");
    assert!(
        matches!(unbounded, WyrdError::GatewayCostUnbounded { .. }),
        "{unbounded:?}"
    );
    dispatch.release(1);
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&state).await;
    assert_eq!(window_tokens(&fixture, tenant).await, 150);
    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&caller, bounded())
        .await
        .expect("settlement frees the unused hold");
    drain_gateway(&state).await;

    // Settle a call admitted a minute ago: its hold and actual tokens stay in
    // its own window, never the accounting minute.
    let snapshot = GatewayAdministration::new(&state)
        .snapshot(tenant)
        .await
        .expect("snapshot");
    let admitted_at = Utc::now() - TimeDelta::minutes(1);
    let usage_bound = [amount("input_tokens", 1000), amount("output_tokens", 500)];
    let call = LedgerCall {
        call_id: GatewayCallId::new_v7(),
        tenant,
        principal: &caller.principal,
        attribution: caller.attribution(),
        snapshot: &snapshot,
        catalog: None,
        usage_bound: Some(&usage_bound),
        pricing_context: wyrd_gateway::PricingContext::default(),
        admitted_at,
    };
    let mut plan = CallPlan::new(
        &snapshot,
        call.call_id,
        GatewayOperation::ChatCompletions,
        model("dep-a/a"),
        None,
    );
    let ledger = GatewayLedger::new(state.gateway.usage());
    let mut admission = ledger
        .admit(&call, &mut plan)
        .expect("past admission")
        .expect("the view is current");
    let execution = CallExecution {
        outcome: GatewayCallOutcome::Succeeded,
        response: None,
        resolved: Some(model("dep-a/a")),
        attempts: vec![AttemptRecord {
            ordinal: NonZeroU32::MIN,
            deployment: ProviderDeploymentName::new("dep-a").expect("name"),
            model: model("dep-a/a"),
            provider: "openai",
            outcome: GatewayCallOutcome::Succeeded,
            failure: None,
            billable: true,
            usage: usage(40, 2),
            started_at: Utc::now(),
            terminal_at: Utc::now(),
        }],
        refusal: None,
        capture: None,
        attempt_span: tracing::Span::none(),
        timing: ExecutionTiming::default(),
        credential_pending: false,
    };
    let mut accounted =
        Accounted::new(&call, &admission, &execution).expect("late accounting prices");
    GatewayLedger::settle(&mut admission, &mut accounted);
    sync(&state, tenant).await;
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let admitted_window: i64 = sqlx::query_scalar(
        "SELECT tokens FROM wyrd.gateway_usage_windows WHERE window_start = date_trunc('minute', $1::timestamptz)",
    )
    .bind(admitted_at)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("admission window read");
    conn.commit().await.expect("window read commits");
    assert_eq!(admitted_window, 42);
    assert_eq!(window_tokens(&fixture, tenant).await, 150 + 150 + 42);
    drain_gateway(&state).await;
}

/// Model-targeted token limits settle only the attempts their target covers:
/// a requested-model failure followed by a fallback charges each window its
/// own attempt's tokens, a covered attempt with unknown usage keeps that
/// window's hold, and an unrelated unknown attempt leaves another window's
/// settlement exact.
///
/// # Panics
///
/// Panics when the Postgres fixture, tenant setup, or ledger reads fail, or
/// when a call outcome or window settlement differs from its covered attempts.
#[tokio::test]
async fn gateway_targeted_token_limits_settle_covered_attempts_only() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let state = replica(&fixture, Scripted::shared()).await;
    let target = |served: &str| GatewayPolicyTarget::Model {
        model: model(served),
    };
    let limit = |served: &str| GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: target(served),
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(100_000),
        concurrent_calls: None,
    };
    configure(
        &state,
        tenant,
        serde_json::to_value([limit("dep-a/a"), limit("dep-b/b")]).expect("limits encode"),
        json!([]),
        "allow_unpriced",
    )
    .await;
    let caller = invoker(tenant, 1, [open_access()]);
    let snapshot = GatewayAdministration::new(&state)
        .snapshot(tenant)
        .await
        .expect("snapshot");
    let admitted_at = Utc::now();
    let usage_bound = [amount("input_tokens", 1000), amount("output_tokens", 500)];
    let attempt = |ordinal: u32, served: &str, usage: AttemptUsage| AttemptRecord {
        ordinal: NonZeroU32::new(ordinal).expect("ordinal"),
        deployment: ProviderDeploymentName::new(if served == "dep-a/a" {
            "dep-a"
        } else {
            "dep-b"
        })
        .expect("name"),
        model: model(served),
        provider: "openai",
        outcome: GatewayCallOutcome::Succeeded,
        failure: None,
        billable: true,
        usage,
        started_at: admitted_at,
        terminal_at: admitted_at,
    };
    let window = |served: &str| {
        let key = serde_json::to_value((GatewayLimitSubject::Tenant, target(served)))
            .expect("key encodes")
            .to_string();
        let fixture = &fixture;
        async move {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            let tokens: i64 = sqlx::query_scalar(
                "SELECT tokens FROM wyrd.gateway_usage_windows WHERE limit_key = $1",
            )
            .bind(key)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("window read");
            conn.commit().await.expect("window read commits");
            tokens
        }
    };
    let fallbacks = [
        vec![
            attempt(1, "dep-a/a", usage(100, 0)),
            attempt(2, "dep-b/b", usage(40, 2)),
        ],
        vec![
            attempt(1, "dep-a/a", AttemptUsage::default()),
            attempt(2, "dep-b/b", usage(40, 2)),
        ],
    ];
    // Each call holds 1500 bounded tokens in each model's window.
    let expected = [(100, 42), (100 + 1500, 42 + 42)];
    for (attempts, expected) in fallbacks.into_iter().zip(expected) {
        let call = LedgerCall {
            call_id: GatewayCallId::new_v7(),
            tenant,
            principal: &caller.principal,
            attribution: caller.attribution(),
            snapshot: &snapshot,
            catalog: None,
            usage_bound: Some(&usage_bound),
            pricing_context: wyrd_gateway::PricingContext::default(),
            admitted_at,
        };
        let mut plan = CallPlan::new(
            &snapshot,
            call.call_id,
            GatewayOperation::ChatCompletions,
            model("dep-a/a"),
            None,
        );
        let ledger = GatewayLedger::new(state.gateway.usage());
        let mut admission = ledger
            .admit(&call, &mut plan)
            .expect("admission")
            .expect("the view is current");
        let mut accounted = Accounted::new(
            &call,
            &admission,
            &CallExecution {
                outcome: GatewayCallOutcome::Succeeded,
                response: None,
                resolved: Some(model("dep-b/b")),
                attempts,
                refusal: None,
                capture: None,
                attempt_span: tracing::Span::none(),
                timing: ExecutionTiming::default(),
                credential_pending: false,
            },
        )
        .expect("accounting prices");
        GatewayLedger::settle(&mut admission, &mut accounted);
        sync(&state, tenant).await;
        assert_eq!((window("dep-a/a").await, window("dep-b/b").await), expected);
    }
    drain_gateway(&state).await;
}

/// Races [`RACE_CALLS`] bounded, priced calls on one serving replica under
/// `limits` and `budgets` while background usage persistence cannot write,
/// returning how many dispatched and every rejection once every admitted
/// call has answered.
///
/// A superuser `SHARE` lock on the usage tables and the accounting ledger
/// blocks every write the replica's background synchronization makes, and is
/// held until each call has been admitted or refused and every admitted call
/// has answered its caller, so no admission, dispatch, or buffered answer can
/// have waited for Postgres.
///
/// # Panics
///
/// Panics when the Postgres fixture, tenant setup, or ledger lock fails, or
/// when a racing task panics or an admitted call fails.
async fn race_admissions(limits: Value, budgets: Value) -> (usize, Vec<WyrdError>) {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let held = Scripted::repeating(|| Step::Park(completed(100, 50)));
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, limits, budgets, "allow_unpriced").await;

    let superuser = fixture.superuser_pool().expect("superuser pool");
    let mut barrier = superuser.begin().await.expect("barrier begins");
    sqlx::query(
        "LOCK TABLE wyrd.gateway_usage_spend, wyrd.gateway_usage_windows, \
         wyrd.gateway_usage_concurrency IN SHARE MODE",
    )
    .execute(&mut *barrier)
    .await
    .expect("usage writes held");
    let mut calls = JoinSet::new();
    for n in 0..RACE_CALLS {
        let state = state.clone();
        let caller = invoker(tenant, n as u128, [open_access()]);
        calls.spawn(async move {
            GatewayInvocation::new(&state)
                .invoke(
                    &caller,
                    request("dep-a/a", Some((1000, 500)), Duration::from_secs(30)),
                )
                .await
        });
    }

    let (mut admitted, mut rejected) = (0, Vec::new());
    while admitted + rejected.len() < RACE_CALLS {
        tokio::select! {
            () = held.entered() => admitted += 1,
            Some(joined) = calls.join_next() => match joined.expect("call task joins") {
                Err(error) => rejected.push(error),
                Ok(response) => panic!("an unreleased call cannot finish: {:?}", response.status),
            },
        }
    }
    held.release(RACE_CALLS);
    while let Some(joined) = calls.join_next().await {
        let response = joined
            .expect("call task joins")
            .expect("admitted call answers while usage writes are held");
        assert_eq!(response.status, 200);
    }
    barrier.commit().await.expect("barrier releases");
    drain_gateway(&state).await;
    (admitted, rejected)
}

/// Calls raced by [`race_admissions`].
const RACE_CALLS: usize = 6;

/// With warm governance state and background Postgres writes held, one
/// server's simultaneous admissions dispatch exactly a tenant concurrency
/// limit's capacity, and exactly a daily budget's capacity, answering every
/// admitted call and rejecting the rest before dispatch with the stable limit
/// or budget error, because local admissions charge memory atomically.
///
/// # Panics
///
/// Panics when the admitted count differs from capacity, an admitted call
/// waits for the held writes, or a rejection is not the stable error.
#[tokio::test]
async fn warm_governance_uses_local_reservations_without_database_waits() {
    const CAPACITY: usize = 2;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(CAPACITY as u64),
    })
    .expect("limit encodes");
    let (admitted, rejected) = race_admissions(json!([limit]), daily_budget("100")).await;
    assert_eq!(admitted, CAPACITY, "{rejected:?}");
    assert_eq!(rejected.len(), RACE_CALLS - CAPACITY);
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, WyrdError::GatewayLimitExceeded { .. })),
        "{rejected:?}"
    );

    // Each call reserves 0.012 over its two attempts; 0.024 covers two.
    let (admitted, rejected) = race_admissions(json!([]), daily_budget("0.024")).await;
    assert_eq!(admitted, CAPACITY, "{rejected:?}");
    assert_eq!(rejected.len(), RACE_CALLS - CAPACITY);
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, WyrdError::GatewayBudgetExceeded { .. })),
        "{rejected:?}"
    );
}

/// Background usage persistence combines servers' contributions and never
/// counts a charge twice: a buffered call answers, and its request metric and
/// published Metadata call row say `succeeded`, while persistence of its
/// settlement is refused; the refused batch keeps its charges and the next
/// synchronization commits its spend total once; a replayed (uncertain)
/// write of the same absolute rows and totals adds nothing; two
/// servers' window tokens accumulate rather than overwrite; and a call ended
/// by its deadline frees its local concurrency for the next call.
///
/// Persistence is refused by a `NOT VALID` check constraint on the fixture's
/// own database refusing any spend.
///
/// # Panics
///
/// Panics when a fixture or the fault fails, an answered call fails, or a
/// metric series, published row, log line, persisted window, or spend
/// total differs from those outcomes.
#[tokio::test]
async fn background_usage_reconciles_retries_and_remote_updates() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, second) = (Scripted::shared(), Scripted::shared());
    let (a, scribe) =
        crate::state::test_support::attach_recording_scribe(replica(&fixture, first.clone()).await);
    let b = replica(&fixture, second.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(1_000_000),
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes");
    configure(&a, tenant, json!([limit]), daily_budget("1"), "reject").await;
    capture_metadata(&a, tenant).await;
    GatewayAdministration::new(&b).warm(tenant).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    let superuser = fixture.superuser_pool().expect("superuser pool");
    sqlx::query(
        "ALTER TABLE wyrd.gateway_usage_spend ADD CONSTRAINT settlement_fault \
         CHECK (spend = 0) NOT VALID",
    )
    .execute(&superuser)
    .await
    .expect("settlement fault installs");
    first.push(Step::Return(completed(10, 5)));
    let response = GatewayInvocation::new(&a)
        .invoke(&caller, bounded())
        .await
        .expect("refused persistence never fails the answered call");
    assert_eq!(response.status, 200);
    drain_gateway(&a).await;
    assert!(
        traces
            .text()
            .contains("gateway usage synchronization failed"),
        "the refused persistence is logged"
    );
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        series
            .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=succeeded}")
            && !series
                .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=failed}"),
        "{series}"
    );
    let row = captured(&scribe, response.call_id);
    assert!(
        row["outcome"] == "succeeded" && row["usage"].is_array(),
        "{row}"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0").expect("cost"),
        "nothing settled is persisted while refused"
    );

    sqlx::query("ALTER TABLE wyrd.gateway_usage_spend DROP CONSTRAINT settlement_fault")
        .execute(&superuser)
        .await
        .expect("settlement fault removes");
    persist(&a).await;
    persist(&a).await;
    let settled = GatewayCost::parse("0.00006").expect("cost");
    assert_eq!(day_spend(&fixture, tenant).await, settled, "committed once");
    assert_eq!(window_tokens(&fixture, tenant).await, 15);

    // An uncertain commit is retried with the same absolute rows and totals.
    {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let rows: Vec<(Uuid, chrono::DateTime<Utc>, i64, i64)> = sqlx::query_as(
            "SELECT server_id, window_start, requests, tokens FROM wyrd.gateway_usage_windows",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("windows read");
        let (server_id, window_start, requests, tokens) = rows[0];
        let key = serde_json::to_value((GatewayLimitSubject::Tenant, GatewayPolicyTarget::All))
            .expect("key encodes")
            .to_string();
        let spend: Vec<wyrd_sql::queries::gateway_admission::GatewayBudgetSpend> = sqlx::query_as(
            "SELECT subject, target, period_start, period_end, spend::text AS spend \
                 FROM wyrd.gateway_usage_spend",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("spend reads");
        wyrd_sql::queries::gateway_admission::sync_gateway_usage(
            &mut conn,
            &wyrd_sql::queries::gateway_admission::GatewayUsageWrite {
                server_id,
                windows: &[wyrd_sql::queries::gateway_admission::GatewayUsageWindow {
                    limit_key: key,
                    window_start,
                    requests,
                    tokens,
                }],
                window_floor: window_start,
                concurrency: &[],
                concurrency_lease_seconds: 30.0,
                spend: &spend,
                publish: true,
            },
        )
        .await
        .expect("replay writes");
        conn.commit().await.expect("replay commits");
    }
    assert_eq!(
        day_spend(&fixture, tenant).await,
        settled,
        "a replay adds no spend"
    );
    assert_eq!(
        window_tokens(&fixture, tenant).await,
        15,
        "a replay adds nothing"
    );

    second.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&b)
        .invoke(&caller, bounded())
        .await
        .expect("the other server admits");
    drain_gateway(&b).await;
    assert_eq!(
        window_tokens(&fixture, tenant).await,
        30,
        "servers' contributions accumulate"
    );

    first.push(Step::Hang);
    let error = GatewayInvocation::new(&a)
        .invoke(
            &caller,
            request("dep-a/a", Some((10, 10)), Duration::from_millis(300)),
        )
        .await
        .expect_err("the attempt outlives the deadline");
    assert!(
        matches!(error, WyrdError::GatewayDeadlineExceeded { .. }),
        "{error:?}"
    );
    drain_gateway(&a).await;
    first.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&a)
        .invoke(&caller, bounded())
        .await
        .expect("an ended call frees its concurrency");
    drain_gateway(&a).await;
}
