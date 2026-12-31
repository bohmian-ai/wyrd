//! Authorization, attribution, and snapshot refusals decided before dispatch.

use super::*;

/// Public handler and internal seam share one pipeline: the requested model
/// is authorized and audited before dispatch, an unauthorized fallback is
/// skipped and audited, fallback preserves requested and resolved identity,
/// and billed failed and successful attempts are priced on the captured row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_invocation_authorizes_each_model_and_accounts_attempts() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let scribe = Arc::new(RecordingScribe::default());
    let state = crate::state::test_support::record_scribe(
        &scribe,
        replica(&fixture, dispatch.clone()).await,
    );
    let limits = json!([{"subject": "tenant", "target": "all", "requests_per_minute": 9}]);
    configure(&state, tenant, limits, daily_budget("1"), "reject").await;
    capture_metadata(&state, tenant).await;
    let invocation = GatewayInvocation::new(&state);
    let decision = |outcome: &str| ("gateway.invoke".to_owned(), outcome.to_owned());
    // Setup's policy write is another request on another outbox lane, so only
    // invoke decisions, each drained before the next request, have an order.
    let invokes = || {
        audit_decisions(&scribe, tenant)
            .into_iter()
            .filter(|(operation, _)| operation == "gateway.invoke")
            .collect::<Vec<_>>()
    };

    let refused = routes::chat_completions(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(invoker(tenant, 1, []))),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(
            json!({"model": "dep-a/a", "max_tokens": 10, "messages": []}),
        )),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(refused).await["error"]["type"],
        "permission_error",
        "public refusals use the OpenAI error envelope"
    );
    assert!(dispatch.seen().is_empty(), "a denial never dispatches");
    drain_gateway(&state).await;
    assert_eq!(invokes(), [decision("denied")]);
    assert_eq!(
        (
            window_requests(&fixture, tenant).await,
            day_spend(&fixture, tenant).await
        ),
        (0, GatewayCost::parse("0").expect("cost")),
        "a denial reserves nothing under an active limit and budget"
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;

    dispatch.push(Step::Return(failed(1000, 0)));
    let narrow = invoker(tenant, 1, [model_access("dep-a/a")]);
    let error = invocation
        .invoke(&narrow, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect_err("the only authorized candidate fails");
    assert!(
        matches!(error, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{error:?}"
    );
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "unauthorized dep-b/b is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        invokes(),
        [decision("denied"), decision("allowed"), decision("denied")]
    );

    dispatch.push(Step::Return(failed(1000, 0)));
    dispatch.push(Step::Return(completed(100, 50)));
    let broad = invoker(tenant, 1, [open_access()]);
    // A fresh replica attempts dep-a again before falling back.
    let fresh = crate::state::test_support::record_scribe(
        &scribe,
        replica(&fixture, dispatch.clone()).await,
    );
    warm(&fresh, [tenant]).await;
    let response = GatewayInvocation::new(&fresh)
        .invoke(
            &broad,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
        )
        .await
        .expect("fallback completes");
    assert_eq!(
        (response.requested, response.resolved),
        (model("dep-a/a"), model("dep-b/b"))
    );
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a", "dep-b"]);
    drain_gateway(&fresh).await;
    assert_eq!(
        invokes()[3..],
        [decision("allowed"), decision("allowed")],
        "one audit each for the requested and the fallback model"
    );
    let row = captured(&scribe, response.call_id);
    assert_eq!(
        (&row["outcome"], &row["attempt_count"]),
        (&json!("succeeded"), &json!(2)),
        "{row}"
    );
    assert_cost(&row_cost(&row), "0.0026");
    assert_eq!(
        row["pricing_versions"],
        json!(["a-v1", "b-v1"]),
        "both billed attempts are priced: {row}"
    );

    dispatch.push(Step::Return(completed(10, 5)));
    let public = routes::chat_completions(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(broad)),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(
            json!({"model": "dep-a/a", "max_tokens": 10, "messages": []}),
        )),
    )
    .await;
    assert_eq!(public.status(), StatusCode::OK);
    assert_eq!(body_json(public).await, json!({"id": "chatcmpl-test"}));
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        4,
        "internal and public calls, and the authenticated refusal, share one accounting"
    );
}

/// A warm tenant whose covering limit cannot be checked because its shared
/// usage cannot be read is refused with the retryable 503 before dispatch,
/// and the refusal is still recorded as one refused metadata row with the
/// stable code and no attempts under the metadata policy, which captures no
/// payload; once storage recovers the next call reads through and runs.
///
/// The unreadable usage is a replica whose snapshot was reloaded directly,
/// without the usage synchronization `warm` also runs, while the shared
/// window table is renamed away.
///
/// # Panics
/// Panics when the fixture or a call fails, the refused call dispatches, or
/// the refusal is not recorded exactly once.
#[tokio::test]
async fn warm_unhealthy_policy_refusal_is_recorded() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let limit = json!([serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes")]);
    let setup = replica(&fixture, Scripted::shared()).await;
    configure(&setup, tenant, limit, json!([]), "allow_unpriced").await;
    capture_metadata(&setup, tenant).await;
    drain_gateway(&setup).await;

    let (dispatch, scribe) = (Scripted::shared(), Arc::new(RecordingScribe::default()));
    let state = crate::state::test_support::record_scribe(
        &scribe,
        replica(&fixture, dispatch.clone()).await,
    );
    let snapshots = state.gateway.snapshots();
    while !snapshots
        .reload(state.postgres.wyrd(), state.gateway.config(), tenant)
        .await
        .expect("snapshot loads")
    {}
    assert!(snapshots.cached(tenant).is_some(), "the snapshot is warm");
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));
    let superuser = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let superuser = superuser.clone();
        async move {
            sqlx::query(sql)
                .execute(&superuser)
                .await
                .expect("usage window table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_usage_windows RENAME TO gateway_usage_windows_hidden").await;
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("unreadable usage refuses the covered call");
    assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
    assert!(
        dispatch.seen().is_empty(),
        "a refused call never dispatches"
    );

    rename("ALTER TABLE wyrd.gateway_usage_windows_hidden RENAME TO gateway_usage_windows").await;
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("recovered storage admits the next call");
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "only the admitted call dispatched"
    );
    drain_gateway(&state).await;

    let rows = scribe.calls();
    let first = rows.first().cloned().map(Value::Object).expect("a row");
    assert_eq!(first["refused"], json!(true), "{first}");
    assert_eq!(first["outcome"], json!("failed"), "{first}");
    assert_eq!(
        first["error_code"],
        json!("WYRD_SERVER_503_SERVICE_UNAVAILABLE"),
        "{first}"
    );
    assert_eq!(first["attempt_count"], json!(0), "{first}");
    assert!(
        first["payload_object_refs"].is_null() || first["payload_object_refs"] == json!([]),
        "a refusal carries no payload: {first}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row["refused"] == json!(false))
            .count(),
        1,
        "the recovered call is recorded as executed: {rows:?}"
    );
}

/// A snapshot reload that fails on storage stops serving the stale policy
/// with the retryable 503 before any dispatch, and background retry installs
/// the committed configuration once storage recovers, with no further edit.
///
/// The failure is the pricing table disappearing from the snapshot query
/// while another server's change notification arrives; renaming it back
/// sends no notification.
///
/// # Panics
/// Panics when the fixture or a call fails, the stale policy keeps serving,
/// a refused call dispatches, or the snapshot does not recover.
#[tokio::test]
async fn snapshot_reload_recovers_from_a_transient_load_failure() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));
    let snapshots = state.gateway.snapshots();
    assert!(
        snapshots.cached(tenant).is_some(),
        "configured tenant serves"
    );

    let admin = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query(sql)
                .execute(&admin)
                .await
                .expect("pricing table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_model_pricing RENAME TO gateway_model_pricing_hidden").await;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(crate::snapshots::SNAPSHOT_CHANNEL)
        .bind(tenant.as_uuid().to_string())
        .execute(&admin)
        .await
        .expect("change notifies");
    tokio::time::timeout(Duration::from_secs(10), async {
        while snapshots.cached(tenant).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a failed reload stops serving the stale snapshot");
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a tenant without a usable snapshot is refused");
    assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
    assert!(
        dispatch.seen().is_empty(),
        "a refused call never dispatches"
    );

    rename("ALTER TABLE wyrd.gateway_model_pricing_hidden RENAME TO gateway_model_pricing").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while snapshots.cached(tenant).is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("background retry reloads once storage recovers");
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("the recovered snapshot admits");
    assert_eq!(dispatch.seen(), ["dep-a"]);
    drain_gateway(&state).await;
}

/// Proves a call's Run and Card UID attribution is authorized before
/// dispatch and recorded on its captured row.
///
/// A caller bound to no Card attributes a registered Agent by UID: the call
/// row's `card_uid` is that UID, its `run_id` is the Run, and Scribe receives
/// the frame scoped to exactly that Card. An unregistered UID from an unbound
/// caller, and a registered UID outside a Card-bound Agent's signed scope,
/// are both refused with `WYRD_VALA_403_BIFROST_CARD_SCOPE`; neither refusal
/// dispatches or captures.
///
/// # Panics
///
/// Panics when the fixture, an answer, a refusal code, the dispatch count, or
/// a captured correlation value differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_correlation_is_authorized_before_dispatch_and_captured() {
    use arrow::array::AsArray as _;
    use wyrd_spec::auth::CardAccess;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::vala::ids::RunId;

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            },
        )
        .await
        .expect("metadata policy stores");
    let agent: CardRef = "Agent/support-agent@1.0.0".parse().expect("agent ref");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    wyrd_dev_fixtures::cards::seed_backing_card(&mut conn, &agent, Uuid::now_v7()).await;
    let uid = wyrd_sql::queries::cards::get_card_by_ref(
        &mut conn,
        agent.kind.clone(),
        &agent.name,
        &agent.version,
    )
    .await
    .expect("agent registered")
    .card_uid;
    conn.commit().await.expect("seed commits");
    let run = RunId::new();
    let call = |card_uid: &CardUid| GatewayCallRequest {
        subject: Some(GatewayCallAttribution::Requested(
            wyrd_server_outbox::GatewayCallContext {
                run_id: Some(run.clone()),
                subject_card_uid: Some(card_uid.clone()),
                ..wyrd_server_outbox::GatewayCallContext::default()
            },
        )),
        ..request("dep-a/a", Some((1000, 500)), Duration::from_secs(10))
    };
    let invocation = GatewayInvocation::new(&state);
    let unbound = invoker(tenant, 1, [open_access()]);

    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&unbound, call(&uid))
        .await
        .expect("an attributed call completes");
    drain_gateway(&state).await;
    let received = scribe.received();
    let calls = received
        .iter()
        .find(|frame| frame.table == "bifrost.gateway.calls")
        .expect("the call row delivers");
    assert_eq!(
        calls.card_scope,
        std::slice::from_ref(&uid),
        "Scribe stamps subject_card_uid from exactly the attributed Agent"
    );
    let row =
        arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(calls.ipc.clone()), None)
            .expect("the call stream opens")
            .next()
            .expect("one batch")
            .expect("the batch decodes");
    let text = |name: &str| {
        row.column_by_name(name)
            .expect(name)
            .as_string::<i32>()
            .value(0)
            .to_owned()
    };
    assert_eq!(text("subject_card_uid"), uid.as_str());
    assert_eq!(text("run_id"), run.as_str());

    let ghost = CardUid::new(Uuid::now_v7().to_string()).expect("a UUID is a Card UID");
    let scoped = Caller {
        principal: Principal::new(
            principal(2),
            PrincipalKind::Service,
            tenant,
            PermissionSet::from_iter([open_access()]),
        )
        .with_card_access(
            CardAccess::Scoped {
                cards: vec![ghost.clone()],
            },
            Some(ghost.clone()),
        ),
        ..invoker(tenant, 2, [])
    };
    for (caller, card_uid) in [(&unbound, &ghost), (&scoped, &uid)] {
        let refused = invocation
            .invoke(caller, call(card_uid))
            .await
            .expect_err("an unauthorized attribution is refused");
        assert_eq!(refused.code(), "WYRD_VALA_403_BIFROST_CARD_SCOPE");
    }
    drain_gateway(&state).await;
    assert_eq!(
        dispatch.seen().len(),
        1,
        "no refused attribution dispatched"
    );
    assert_eq!(
        scribe.calls().len(),
        3,
        "each refused attribution is recorded beside the dispatched call"
    );
    let refused = scribe
        .calls()
        .into_iter()
        .filter(|row| row["refused"] == json!(true))
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(
        refused.iter().all(
            |row| row["error_code"] == json!("WYRD_VALA_403_BIFROST_CARD_SCOPE")
                && row["attempt_count"] == json!(0)
        ),
        "a refusal records its code and no attempt: {refused:?}"
    );
}
