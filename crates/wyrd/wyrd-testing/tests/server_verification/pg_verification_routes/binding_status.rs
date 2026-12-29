//! Who may read a binding, whom its last execution is named to, and what the
//! read costs.

use super::*;

/// A binding's definition is readable through `cards:read` on its owner Card
/// alone, at family or exact-version scope, and the execution it last created
/// is named only with `executions:read` on the Card that execution judged.
/// HTTP and MCP answer every caller alike; a caller whose Card scope misses
/// the owner cannot tell the binding from an absent one.
///
/// # Panics
/// Panics when the server or fixture fails, no execution is scheduled, or a
/// caller's answer differs on either surface.
#[tokio::test(flavor = "current_thread")]
async fn binding_status_follows_owner_and_execution_scopes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    answers_follow_scopes(server, false).await;
}

/// As [`binding_status_follows_owner_and_execution_scopes`], once the last
/// execution's job is gone: the binding still names it, to the same callers.
///
/// # Panics
/// As [`binding_status_follows_owner_and_execution_scopes`].
#[tokio::test(flavor = "current_thread")]
async fn binding_status_follows_the_same_scopes_after_its_last_job_is_removed() {
    let server = WyrdTestServer::builder()
        .with_verification_retirement_for_test()
        .start_in_process()
        .await
        .expect("test server starts");
    answers_follow_scopes(server, true).await;
}

/// Ask `server` for one binding's status as callers of every scope, first
/// removing the job of its last execution when `removed`.
///
/// # Panics
/// As [`binding_status_follows_owner_and_execution_scopes`].
async fn answers_follow_scopes(server: WyrdTestServer, removed: bool) {
    let fixture = Fixture::seed(&server).await;
    let seed = &fixture.seed;
    let (owner, account) = seed.service("vr-owner").await.expect("owner registers");
    let (sibling, _) = seed
        .release("vr-owner", "2.0.0")
        .await
        .expect("sibling version registers");
    let (judged, _) = seed.service("vr-judged").await.expect("subject registers");
    let binding = seed
        .bind_schedule(&owner, &judged, &fixture.drift, "0 2 * * *", Vec::new())
        .await
        .expect("binding projects");
    seed.activate(account, &owner)
        .await
        .expect("owner activates");
    let execution = scheduled_run(&server, binding).await;
    if removed {
        remove_job(&server, execution).await;
    }

    for (role, resource) in [("vr_defs", "cards"), ("vr_runs", "executions")] {
        server
            .seed_role(role, &[json!({ "resource": resource, "action": "read" })])
            .await
            .expect("role seeds");
    }
    let family = |name: &str| {
        PermissionScope::Card(CardPermissionScope::family(
            CardKind::Service,
            CardName::new(name).expect("a Card name"),
        ))
    };
    let exact = async |card: &CardUid| {
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        PermissionScope::Card(
            card_scopes(&mut conn, std::slice::from_ref(card))
                .await
                .expect("the Card scope reads")
                .remove(card)
                .expect("the Card is registered"),
        )
    };
    let named = Ok(json!(execution));
    let unnamed = Ok(Value::Null);
    let hidden = Err((
        StatusCode::NOT_FOUND,
        "WYRD_VERIFICATION_404_BINDING_NOT_FOUND",
    ));
    let refused = Err((StatusCode::FORBIDDEN, "WYRD_PERMISSION_403_DENIED_RBAC"));
    let cases = [
        (
            "family",
            vec![
                ("vr_defs", family("vr-owner")),
                ("vr_runs", family("vr-judged")),
            ],
            named.clone(),
        ),
        (
            "exact",
            vec![
                ("vr_defs", exact(&owner).await),
                ("vr_runs", exact(&judged).await),
            ],
            named,
        ),
        (
            "definition",
            vec![("vr_defs", exact(&owner).await)],
            unnamed.clone(),
        ),
        (
            "owner-runs",
            vec![
                ("vr_defs", exact(&owner).await),
                ("vr_runs", exact(&owner).await),
            ],
            unnamed,
        ),
        (
            "sibling",
            vec![
                ("vr_defs", exact(&sibling).await),
                ("vr_runs", exact(&judged).await),
            ],
            hidden.clone(),
        ),
        (
            "unrelated",
            vec![
                ("vr_defs", family("vr-judged")),
                ("vr_runs", family("vr-judged")),
            ],
            hidden,
        ),
        ("runs", vec![("vr_runs", exact(&judged).await)], refused),
    ];
    let uri = format!("/v1/tenants/test-tenant-1/verification/bindings/{binding}");
    for (name, grants, expected) in cases {
        let (id, jwt) = user(&server, &format!("vr-scope-{name}"), &[]).await;
        for (role, scope) in &grants {
            server
                .grant_role_at(&as_user(id, &jwt), role, scope)
                .await
                .expect("the role binds");
        }
        let (status, body) = get(&server, &jwt, &uri).await;
        let answer = mcp_tool(
            &server,
            &jwt,
            "wyrd.read",
            "verification.get_binding",
            &json!({ "binding_id": binding }),
        )
        .await;
        match expected {
            Ok(last) => {
                assert_eq!(status, StatusCode::OK, "{name}: {body}");
                assert_eq!(body["owner_card_uid"], json!(owner), "{name}: {body}");
                assert_eq!(body["last_execution_id"], last, "{name}: {body}");
                assert_eq!(
                    answer["result"]["structuredContent"], body,
                    "{name}: {answer}"
                );
            }
            Err((refusal, code)) => {
                assert_eq!(
                    (status, &body["code"]),
                    (refusal, &json!(code)),
                    "{name}: {body}"
                );
                assert_eq!(answer["error"]["data"]["code"], code, "{name}: {answer}");
            }
        }
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Remove the queued job of `execution`, as retirement does.
///
/// # Panics
/// Panics when the delete fails or it has none.
async fn remove_job(server: &WyrdTestServer, execution: ExecutionId) {
    let superuser = server.pg_fixture().superuser_pool();
    let gone = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(execution.as_uuid())
        .execute(&superuser.expect("superuser pool opens"))
        .await
        .expect("the last job is removed");
    assert_eq!(gone.rows_affected(), 1);
}

/// Bring the active `binding` due and run one real scheduler pass; returns
/// the execution it created once the queue accepted it.
///
/// # Panics
/// Panics when the pass fails, creates anything but one execution, or the
/// queue refuses it.
async fn scheduled_run(server: &WyrdTestServer, binding: BindingId) -> ExecutionId {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.verification_bindings \
            SET next_run_at = statement_timestamp() - INTERVAL '1 minute' WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the binding comes due");
    conn.commit().await.expect("the due time commits");
    let state = server.state();
    let ticks = VerificationScheduler::new(
        state.postgres.wyrd().clone(),
        server.operator_pool(),
        VerifierExecutionQueue::default(),
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
        DriftEngine::new(state.verification_state().clone(), Duration::from_secs(30)),
        Arc::clone(&state.tenant_policies),
        Duration::from_secs(1),
    )
    .pass(&CancellationToken::new())
    .await
    .expect("the scheduler pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(execution),
            ..
        },
    ] = ticks[..]
    else {
        panic!("one due binding creates one execution: {ticks:?}");
    };
    // An acknowledged input is offered for admission just after it leaves the
    // outbox, so the row itself is what says the execution was admitted.
    let pool = server.pg_fixture().superuser_pool();
    let pool = pool.expect("superuser pool opens");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let admitted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM wyrd.verification_queue WHERE execution_id = $1)",
        )
        .bind(execution.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("the queue reads");
        if admitted {
            return execution;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the queue never accepts {execution}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// One binding read, authentication included, issues the same statements
/// whether the tenant holds the fixture's bindings or 50 more on the same
/// owner, and serves its own cadence either way: its activity gate, its
/// status and the commit, three in all.
///
/// # Panics
/// Panics when the server or fixture fails, a read is refused or serves
/// another cadence, or the count is not three at either size.
#[tokio::test(flavor = "current_thread")]
async fn binding_read_costs_the_same_however_many_bindings_exist() {
    use tracing::Instrument as _;

    let capture = wyrd_testing::StatementCapture::installed(&["binding.request", "get_binding"]);
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, reader) = user(&server, "vr-budget-reader", &["viewer"]).await;
    let uri = format!(
        "/v1/tenants/test-tenant-1/verification/bindings/{}",
        fixture.ready_binding
    );
    let read = async || {
        capture.take();
        let (status, body) = get(&server, &reader, &uri)
            .instrument(tracing::info_span!("binding.request"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["schedule"],
            json!({ "cron": "0 2 * * *", "tz": "UTC" })
        );
        capture
            .take()
            .into_iter()
            .map(|(_, sql)| sql)
            .collect::<Vec<_>>()
    };
    // Authentication reads are cached after the first request.
    read().await;
    let small = read().await;
    assert!(
        small
            .iter()
            .any(|sql| sql.contains("wyrd.verification_bindings")),
        "the binding read is observed: {small:?}"
    );
    for n in 0..50 {
        let (owner, _) = fixture
            .seed
            .release("vr-service", &format!("2.{n}.0"))
            .await
            .expect("owner version registers");
        fixture
            .seed
            .bind_schedule(&owner, &owner, &fixture.drift, "0 3 * * *", Vec::new())
            .await
            .expect("binding projects");
    }
    assert_eq!(
        small.len(),
        3,
        "one activity read, one status read and the commit: {small:#?}"
    );
    assert_eq!(read().await, small, "the read does not grow with bindings");
    server.shutdown().await.expect("test server shuts down");
}

/// Naming a binding's last execution once its job is gone takes one read of
/// the binding and none of the queue, whether the tenant holds one binding
/// with such an execution or fifty.
///
/// # Panics
/// Panics when the server or fixture fails, a read is refused or names another
/// execution, or its statements differ in number or table at either size.
#[tokio::test(flavor = "current_thread")]
async fn naming_a_removed_last_execution_costs_one_read() {
    use tracing::Instrument as _;

    let capture = wyrd_testing::StatementCapture::installed(&["binding.request", "get_binding"]);
    let server = WyrdTestServer::builder()
        .with_verification_retirement_for_test()
        .start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let seed = &fixture.seed;
    let (_, reader) = user(&server, "vr-identity-reader", &["viewer"]).await;
    let mut named = Vec::new();
    let mut costs = Vec::new();
    for size in [1, 50] {
        for n in named.len()..size {
            let service = seed.service(&format!("vr-named-{n}")).await;
            let (owner, account) = service.expect("owner registers");
            let binding = seed
                .bind_schedule(&owner, &owner, &fixture.drift, "0 2 * * *", Vec::new())
                .await
                .expect("binding projects");
            seed.activate(account, &owner)
                .await
                .expect("owner activates");
            let execution = scheduled_run(&server, binding).await;
            remove_job(&server, execution).await;
            named.push((binding, execution));
        }
        let (binding, execution) = named[size - 1];
        let uri = format!("/v1/tenants/test-tenant-1/verification/bindings/{binding}");
        // Authentication reads are cached after the first request.
        for _ in 0..2 {
            capture.take();
            let (status, body) = get(&server, &reader, &uri)
                .instrument(tracing::info_span!("binding.request"))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["last_execution_id"], json!(execution), "{body}");
        }
        let statements = capture.take();
        let naming = |name: &str| {
            let named = statements.iter().filter(|(_, sql)| sql.contains(name));
            named.count()
        };
        assert_eq!(naming("last_execution_id"), 1, "{statements:#?}");
        assert_eq!(naming("verification_queue"), 0, "{statements:#?}");
        costs.push(statements.len());
    }
    assert_eq!(
        costs,
        [3, 3],
        "the activity read, the status read, the commit"
    );
    server.shutdown().await.expect("test server shuts down");
}
