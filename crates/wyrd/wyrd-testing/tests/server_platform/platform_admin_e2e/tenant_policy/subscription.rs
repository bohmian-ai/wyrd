//! Hosted subscriptions against a real server and a loopback billing
//! authority: one change per workspace, charged and applied once whatever is
//! raced, interrupted, replayed or forged, and nothing at all commercial on a
//! deployment without an authority.

use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, TimeZone as _, Utc};
use wyrd_spec::ids::SubscriptionOperationId;
use wyrd_spec::subscription::SubscriptionStatus;
use wyrd_testing::StatementCapture;
use wyrd_testing::billing::{BillingSimulator, CHECKOUT_LIFETIME, fixture_catalog, send_notice};
use wyrd_testing::gateway_capture::GatewayCapture;
use wyrd_testing::principal::within_propagation;

use super::*;

/// Upgrades, renewals, invoices and scheduled changes.
pub(crate) mod cycles;
/// A failed renewal: its notices, restriction, closure and recovery.
pub(crate) mod nonpayment;

/// The fixture workspace's subscription route.
const SUBSCRIPTION: &str = "/v1/tenants/test-tenant-1/tenant/subscription";
/// The fixture workspace's policy route.
const POLICY: &str = "/v1/tenants/test-tenant-1/tenant/policy";
/// Longest a settled operation may take to show, past one reconcile interval.
const SETTLE_DEADLINE: Duration = Duration::from_secs(40);

/// A bound server selling the fixture plans through `simulator`.
///
/// # Panics
/// Panics when the server does not start.
async fn selling(simulator: &BillingSimulator) -> WyrdTestServer {
    WyrdTestServer::builder()
        .with_billing_for_test(simulator)
        .start_bound()
        .await
        .expect("server starts")
}

/// The workspace's subscription as `admin` reads it.
///
/// # Panics
/// Panics when the read is refused or does not decode.
pub(super) async fn status(srv: &WyrdTestServer, admin: &str) -> SubscriptionStatus {
    let (status, body) = tenant(srv, admin, Method::GET, SUBSCRIPTION, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_value(body).expect("the status decodes")
}

/// What `seen` holds the workspace to, without what every read prices or
/// measures again.
fn settled_terms(seen: &SubscriptionStatus) -> Value {
    let mut term = json!(seen.term);
    if let Some(term) = term.as_object_mut() {
        term.remove("usage");
    }
    json!([seen.policy_revision, term, seen.pending, seen.invoice])
}

/// A request for `plan` at the quote `quoted` shows, accepting its retention.
pub(super) fn quote(quoted: &SubscriptionStatus, plan: &str) -> Value {
    json!({
        "request_id": Uuid::now_v7(),
        "plan": plan,
        "catalog_revision": quoted.catalog_revision,
        "expected_revision": quoted.policy_revision,
        "quoted_at": quoted.quoted_at,
        "acknowledge_shorter_retention": true,
    })
}

/// Sends a start request as `admin`.
///
/// # Panics
/// Panics when the route does not respond.
pub(super) async fn start(
    srv: &WyrdTestServer,
    admin: &str,
    request: &Value,
) -> (StatusCode, Value) {
    tenant(
        srv,
        admin,
        Method::POST,
        SUBSCRIPTION,
        Some(request.clone()),
    )
    .await
}

/// The operation a successful start reserved.
///
/// # Panics
/// Panics when the start was refused.
pub(super) fn started((status, body): (StatusCode, Value)) -> SubscriptionOperationId {
    assert_eq!(status, StatusCode::CREATED, "{body}");
    serde_json::from_value(body["checkout"]["operation_id"].clone()).expect("an operation id")
}

/// The effective policy document.
///
/// # Panics
/// Panics when the read is refused.
async fn policy(srv: &WyrdTestServer, admin: &str) -> Value {
    let (status, body) = tenant(srv, admin, Method::GET, POLICY, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The plan defaults the workspace is held to.
///
/// # Panics
/// Panics when the policy row cannot be read.
async fn plan_defaults(srv: &WyrdTestServer) -> TenantResourcePolicyV1 {
    tenant_policy_entries(&srv.operator_pool(), &[srv.data_tenant_id().as_uuid()])
        .await
        .expect("the policy reads")
        .remove(0)
        .plan_resources
        .0
}

/// Two administrators race Individual for a Free workspace at one revision:
/// one reserves it, the other is told to read again, and the authority is
/// asked once. While the authority is being asked, the reservation is already
/// committed and holds no lock. Nothing short of the authority's own record
/// grants the plan: not the browser's return, a forged or missigned notice, a
/// notice for another workspace, or a record with other terms, a grant of
/// which would let a workspace choose its price. The confirmed term is the
/// quote exactly, for a full month from payment, and it changes only the plan
/// source: the operator's and the workspace's own limits stay.
///
/// # Panics
/// Panics when a response, the provider's log or the stored term differs from
/// that contract.
#[tokio::test]
async fn racing_administrators_reserve_one_change_and_only_the_authority_grants_it() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let base = srv.base_url().expect("bound").to_owned();
    let first = user(&srv, "billing-first", &["admin"]).await;
    let second = user(&srv, "billing-second", &["admin"]).await;
    let viewer = user(&srv, "billing-viewer", &["viewer"]).await;
    let session = operator(&srv).await;

    // Limits the change must not touch.
    let own = json!({ "expected_revision": policy(&srv, &first).await["revision"],
                      "resources": { "member_limit": 40 } });
    let own_uri = format!("{POLICY}/resources");
    let (code_, body) = tenant(&srv, &first, Method::PUT, &own_uri, Some(own)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    let operator_uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let override_ = json!({ "expected_revision": body["revision"],
                            "resources": { "member_limit": 30 } });
    let stale = body["revision"].clone();
    let (code_, body) = platform(&srv, &session, Method::PUT, &operator_uri, Some(override_)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");

    for method in [Method::GET, Method::POST] {
        let (code_, body) = tenant(&srv, &viewer, method, SUBSCRIPTION, Some(json!({}))).await;
        assert_eq!(code_, StatusCode::FORBIDDEN, "{body}");
    }
    let quoted = status(&srv, &first).await;
    let accepted = quoted
        .offers
        .iter()
        .find(|offer| offer.plan.name == "individual")
        .expect("Individual is offered")
        .clone();
    let offered: Vec<_> = quoted.offers.iter().map(|o| o.plan.clone()).collect();
    assert_eq!(offered, fixture_catalog().plans);
    assert_eq!(accepted.amount_due.as_str(), "15");
    assert_eq!(
        accepted.limits.member_limit,
        Some(30),
        "the operator's limit replaces the plan's one seat"
    );
    assert!(accepted.shorter_retention.is_some());
    let accepted = accepted.plan;
    assert!(quoted.term.is_none() && quoted.pending.is_none());
    for (field, value) in [
        ("expected_revision", stale),
        ("catalog_revision", json!("fixture-0")),
        ("plan", json!("enterprise")),
    ] {
        let mut request = quote(&quoted, "individual");
        request[field] = value;
        let (code_, body) = start(&srv, &first, &request).await;
        assert_eq!(code_, StatusCode::CONFLICT, "a stale {field}: {body}");
    }
    let mut silent = quote(&quoted, "individual");
    silent["acknowledge_shorter_retention"] = json!(false);
    let (code_, body) = start(&srv, &first, &silent).await;
    assert_eq!(code_, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["details"]["field"], "acknowledge_shorter_retention");
    let mut priced = quote(&quoted, "individual");
    priced["base_fee"] = json!("1");
    assert_eq!(
        start(&srv, &first, &priced).await.0,
        StatusCode::BAD_REQUEST,
        "a client cannot name a price"
    );
    assert_eq!(simulator.requests(), [], "a refused start asks nothing");

    // The race, with the authority's answer to the winner held.
    let held = simulator.hold_next_answer();
    let (mine, theirs) = (quote(&quoted, "individual"), quote(&quoted, "individual"));
    let observe = async {
        held.arrived().await;
        let seen = status(&srv, &second).await;
        let pending = seen.pending.expect("the reservation is committed");
        assert_eq!(pending.plan, accepted, "the reservation pins the quote");
        assert!(seen.offers.is_empty(), "nothing else can be started");
        sqlx::query(
            "SELECT 1 FROM wyrd.tenant_policies WHERE data_tenant_id = $1 FOR UPDATE NOWAIT",
        )
        .bind(srv.data_tenant_id().as_uuid())
        .execute(srv.operator_pool().pool())
        .await
        .expect("no transaction is open while the authority answers");
        held.release();
    };
    let (one, two, ()) = tokio::join!(
        start(&srv, &first, &mine),
        start(&srv, &second, &theirs),
        observe
    );
    let (won, lost, request, winner) = if one.0 == StatusCode::CREATED {
        (one, two, mine, &first)
    } else {
        (two, one, theirs, &second)
    };
    assert_eq!(lost.0, StatusCode::CONFLICT, "{}", lost.1);
    assert_eq!(code(&lost.1), "WYRD_SPEC_409_CONFLICT");
    let checkout = won.1["checkout"]["url"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        checkout.starts_with(simulator.origin().as_str()),
        "{checkout}"
    );
    let operation = started(won);
    let submissions = || {
        simulator
            .requests()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .collect::<Vec<_>>()
    };
    assert_eq!(submissions().len(), 1, "one administrator reached checkout");

    // The same request continues the same operation; another quote under its
    // identity does not.
    assert_eq!(started(start(&srv, winner, &request).await), operation);
    let mut reused = request.clone();
    reused["plan"] = json!("team");
    assert_eq!(
        start(&srv, winner, &reused).await.0,
        StatusCode::BAD_REQUEST
    );

    // Nothing below is the authority's confirmation, so nothing is granted.
    let other = srv
        .seed_tenant("billing-other")
        .await
        .expect("a second workspace seeds");
    let (body, signature) = simulator.notice(srv.data_tenant_id(), operation);
    for (sent, signed, expected) in [
        (body.clone(), "00".repeat(32), StatusCode::UNAUTHORIZED),
        (
            body.replace(&operation.to_string(), &Uuid::now_v7().to_string()),
            signature.clone(),
            StatusCode::UNAUTHORIZED,
        ),
        {
            let (body, signature) = simulator.notice(other, operation);
            (body, signature, StatusCode::NOT_FOUND)
        },
        (body, signature, StatusCode::NO_CONTENT),
    ] {
        let answer = send_notice(&base, sent, &signed).await.expect("answers");
        assert_eq!(answer, expected);
    }
    let returned = "/t/test-tenant-1/settings/usage?state=confirmed&plan=growth";
    let _ = srv
        .oneshot(
            Request::get(returned)
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("the console answers");
    assert!(status(&srv, &first).await.term.is_none());

    // Paid, but the record names a cheaper plan than was reserved.
    let paid = Utc
        .with_ymd_and_hms(2027, 1, 31, 9, 30, 0)
        .single()
        .expect("a UTC instant");
    simulator.set_now(paid);
    simulator.confirm(operation);
    let honest = simulator.record(operation).expect("recorded");
    simulator.tamper(operation, |record| {
        record.plan.pricing.base_fee = "0".parse().expect("a decimal");
    });
    assert_eq!(
        simulator.notify(&base, operation).await.expect("answers"),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(status(&srv, &first).await.term.is_none());
    assert_eq!(
        plan_defaults(&srv).await,
        TenantResourcePolicyV1::default(),
        "no plan limit before confirmation"
    );
    simulator.tamper(operation, |record| *record = honest);

    assert_eq!(
        simulator.notify(&base, operation).await.expect("answers"),
        StatusCode::NO_CONTENT
    );
    let term = status(&srv, &second).await.term.expect("the paid term");
    assert_eq!(term.operation_id, Some(operation));
    assert_eq!(term.plan, accepted, "the term is the accepted quote");
    let ends: DateTime<Utc> = "2027-02-28T09:30:00Z".parse().expect("an instant");
    assert_eq!(
        (term.starts_at, term.ends_at),
        (paid, ends),
        "a full month from payment, clamped to a short month"
    );
    assert_eq!(plan_defaults(&srv).await, accepted.resources);
    assert_eq!(
        policy(&srv, &first).await["document"]["spec"]["resources"]["member_limit"],
        40
    );
    let (_, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(body["resources"]["member_limit"], 30);
    assert_eq!(simulator.charges().len(), 1);
    let (code_, body) = start(&srv, &first, &quote(&quoted, "team")).await;
    assert_eq!(code_, StatusCode::CONFLICT, "the quote is stale: {body}");
    assert_eq!(submissions().len(), 2, "one submission and its retry");
}

/// The server stops after the authority took payment and before the grant
/// commits. The restarted server finds the operation by itself and grants the
/// term at the pinned price and allowance, though the operator had meanwhile
/// changed the policy. Replayed and concurrent notices, a repeated start and
/// a later outage then change nothing: one operation, one charge, one term,
/// one policy revision, the same price and anchor.
///
/// # Panics
/// Panics when the operation is lost, applied twice or charged twice.
#[tokio::test]
async fn a_confirmation_interrupted_before_commit_is_applied_once_after_restart() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let base = srv.base_url().expect("bound").to_owned();
    let admin = srv
        .bootstrap_user("restart-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let jwt = admin.jwt().expect("a token").to_owned();
    let quoted = status(&srv, &jwt).await;
    let accepted = fixture_catalog()
        .plan("individual")
        .expect("Individual is sold")
        .clone();
    let request = quote(&quoted, "individual");
    let operation = started(start(&srv, &jwt, &request).await);

    let held = simulator.hold_next_answer();
    simulator.confirm(operation);
    let record = simulator.record(operation).expect("recorded");
    let interrupted = tokio::spawn({
        let (simulator, base) = (simulator.clone(), base.clone());
        async move { simulator.notify(&base, operation).await }
    });
    held.arrived().await;
    assert!(
        status(&srv, &jwt).await.pending.is_some(),
        "payment is confirmed and nothing is committed"
    );
    let session = operator(&srv).await;
    let operator_uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let raise = json!({ "expected_revision": quoted.policy_revision,
                        "resources": { "member_limit": 7 } });
    let (code_, body) = platform(&srv, &session, Method::PUT, &operator_uri, Some(raise)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    let srv = srv
        .restart_bound(WyrdTestServer::builder().with_billing_for_test(&simulator))
        .await
        .expect("server restarts");
    assert!(
        !matches!(interrupted.await, Ok(Ok(StatusCode::NO_CONTENT))),
        "the interrupted notice was never acknowledged"
    );
    held.release();

    let base = srv.base_url().expect("bound").to_owned();
    let jwt = user(&srv, "restart-reader", &["admin"]).await;
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    let granted = loop {
        let seen = status(&srv, &jwt).await;
        if seen.term.is_some() {
            break seen;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the restarted server never found the paid operation"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let term = granted.term.clone().expect("the paid term");
    assert_eq!(term.operation_id, Some(operation));
    assert_eq!(
        (&term.plan.pricing, &term.plan.resources),
        (&accepted.pricing, &accepted.resources),
        "the price and full allowance are the quote's"
    );
    assert!(granted.pending.is_none());
    let (_, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
    assert_eq!(
        body["resources"]["member_limit"], 7,
        "the override made after the quote is kept: {body}"
    );

    // Replay after commit, twice at once, then again during an outage.
    let asked = simulator.requests();
    let (one, two) = tokio::join!(
        simulator.notify(&base, operation),
        simulator.notify(&base, operation)
    );
    for answer in [one, two] {
        assert_eq!(answer.expect("answers"), StatusCode::NO_CONTENT);
    }
    let (code_, body) = start(&srv, &jwt, &request).await;
    assert_eq!(code_, StatusCode::CONFLICT, "{body}");
    simulator.set_outage(true);
    assert_eq!(
        simulator.notify(&base, operation).await.expect("answers"),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        settled_terms(&status(&srv, &jwt).await),
        settled_terms(&granted),
        "neither replay nor an outage changes the term or its revision"
    );
    assert_eq!(
        simulator.requests(),
        asked,
        "a settled operation asks nothing"
    );
    assert_eq!(simulator.record(operation), Some(record));
    let charges = simulator.charges();
    assert_eq!(charges.len(), 1, "{charges:?}");
    assert_eq!(charges[0].amount, "15");
    srv.shutdown().await.expect("server stops");
}

/// An outage at checkout refuses the start but keeps the reservation, so the
/// same request finishes it once the authority is back; a refused payment
/// frees the workspace to choose again on unchanged terms, and a notice that
/// arrives after the refusal changes nothing. Only the administrator who
/// started the change continues it, and no longer once they lapsed.
///
/// # Panics
/// Panics when an outage loses or repeats a change, or another administrator
/// continues it.
#[tokio::test]
async fn an_outage_pauses_only_checkout() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let bystander = BillingSimulator::start().expect("a second simulator starts");
    assert_ne!(simulator.origin(), bystander.origin());
    let srv = selling(&simulator).await;
    let base = srv.base_url().expect("bound").to_owned();
    let lapsed = srv
        .bootstrap_service_in_tenant(srv.data_tenant_id(), "outage-lapsed", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = srv
        .exchange_api_key(lapsed.api_key().expect("a key"))
        .await
        .expect("the key exchanges");
    let admin = user(&srv, "outage-admin", &["admin"]).await;
    let quoted = status(&srv, &admin).await;
    let request = quote(&quoted, "team");
    simulator.set_outage(true);
    let (code_, body) = start(&srv, &token, &request).await;
    assert_eq!(code_, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["details"]["dependency"], "billing");

    simulator.set_outage(false);
    for (reader, own) in [(&token, true), (&admin, false)] {
        let pending = status(&srv, reader).await.pending.expect("reserved");
        assert_eq!(pending.can_continue, own);
    }
    let asked = simulator.requests();
    let (code_, body) = start(&srv, &admin, &request).await;
    assert_eq!(
        (code_, &body["details"]["field"]),
        (StatusCode::CONFLICT, &json!("started_by_another")),
        "{body}"
    );
    assert_eq!(simulator.requests(), asked, "a refusal asks nothing");
    let refused = started(start(&srv, &token, &request).await);
    srv.revoke_role(&lapsed, "admin")
        .await
        .expect("the role is revoked");
    let continued = within_propagation(&StatusCode::FORBIDDEN, || async {
        start(&srv, &token, &request).await.0
    })
    .await;
    assert_eq!(continued, StatusCode::FORBIDDEN);
    simulator.decline(refused);
    for _ in 0..2 {
        assert_eq!(
            simulator.notify(&base, refused).await.expect("answers"),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        settled_terms(&status(&srv, &admin).await),
        settled_terms(&quoted),
        "a refused payment leaves the workspace as it was"
    );
    let again = started(start(&srv, &admin, &quote(&quoted, "individual")).await);
    assert_ne!(again, refused);
    assert_eq!(simulator.charges(), []);
    assert_eq!(bystander.requests(), [], "simulators share nothing");
}

/// Exports one OTLP span as `admin` and returns the answer.
///
/// # Panics
/// Panics when the route does not respond.
async fn export(srv: &WyrdTestServer, admin: &str) -> (StatusCode, Value) {
    let now = Utc::now()
        .timestamp_nanos_opt()
        .expect("now fits")
        .to_string();
    let traces = json!({ "resourceSpans": [{
        "resource": { "attributes": [
            { "key": "service.name", "value": { "stringValue": "billing" } }
        ] },
        "scopeSpans": [{ "spans": [{
            "traceId": "5b8efff798038103d269b633813fc60c",
            "spanId": "eee19b7ec3c1b174",
            "name": "live work",
            "kind": 1,
            "startTimeUnixNano": now,
            "endTimeUnixNano": now,
        }] }],
    }] });
    tenant(srv, admin, Method::POST, "/v1/traces", Some(traces)).await
}

/// Registers a Service and a Verifier, and returns the Service's Card UID with a
/// request that judges it and passes.
///
/// # Panics
/// Panics when either is refused.
async fn judgeable(srv: &WyrdTestServer) -> (String, Value) {
    let seed = srv
        .verification_fixture()
        .await
        .expect("verification fixture provisions");
    let (service, _) = seed
        .service("billing-service")
        .await
        .expect("Service registers");
    let verifier = seed
        .verifier(
            "billing-verifier",
            &json!({
                "inputs": { "answer": { "type": "json" } },
                "requirements": [{
                    "id": "answer-is-one",
                    "statement": "The answer is one.",
                    "check": { "kind": "assert", "path": "inputs.answer",
                               "operator": "equals", "expected": 1 }
                }]
            }),
        )
        .await
        .expect("Verifier registers");
    let judged = json!({
        "verifier_card_uid": verifier,
        "card_uid": service,
        "inputs": { "answer": { "kind": "json", "value": 1 } }
    });
    (service.to_string(), judged)
}

/// Drives one request through every live boundary of a workspace as its
/// administrator, each answered with its ordinary success: an OTLP export, a
/// query, a direct and a queued verification, an upload admitted against the
/// storage budget, and a model call the Gateway's provider answers.
///
/// # Panics
/// Panics when any of them is refused.
async fn live_work(capture: &GatewayCapture, admin: &str) {
    let srv = &capture.server;
    let (code_, body) = export(srv, admin).await;
    assert_eq!(code_, StatusCode::OK, "ingest: {body}");
    let query = Request::post("/v1/tenants/test-tenant-1/query")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.executions" })
                .to_string(),
        ))
        .expect("request builds");
    let answer = srv
        .oneshot_authenticated(admin, query)
        .await
        .expect("query responds");
    assert_eq!(answer.status(), StatusCode::OK);
    axum::body::to_bytes(answer.into_body(), 1 << 20)
        .await
        .expect("query answer drains");

    let (service, judged) = judgeable(srv).await;
    let verification = "/v1/tenants/test-tenant-1/verification";
    let (code_, body) = tenant(
        srv,
        admin,
        Method::POST,
        &format!("{verification}/execute"),
        Some(judged.clone()),
    )
    .await;
    assert_eq!(code_, StatusCode::OK, "direct execution: {body}");
    assert_eq!(body["outcome"]["verdict"], "passed", "{body}");
    let (code_, body) = tenant(
        srv,
        admin,
        Method::POST,
        &format!("{verification}/enqueue"),
        Some(judged),
    )
    .await;
    assert_eq!(code_, StatusCode::ACCEPTED, "queued execution: {body}");
    let queued = format!(
        "{verification}/executions/{}",
        body["execution_id"].as_str().expect("an execution id")
    );
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    loop {
        let (_, body) = tenant(srv, admin, Method::GET, &queued, None).await;
        if body["status"] == "completed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the queued execution never completed: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (code_, body) = tenant(
        srv,
        admin,
        Method::POST,
        "/v1/tenants/test-tenant-1/cards/upload/init",
        Some(json!({
            "card_uid": service,
            "relative_path": "live.json",
            "expected_sha256": base64::engine::general_purpose::STANDARD.encode([0_u8; 32]),
            "expected_size_bytes": 2,
        })),
    )
    .await;
    assert_eq!(code_, StatusCode::OK, "storage admission: {body}");

    capture
        .capture_call()
        .await
        .expect("the Gateway answers through its provider");
}

/// A workspace's live work never asks the billing authority, whose outage it
/// therefore survives on the terms already confirmed. The reconciler asks only
/// about pending operations and this workspace's one is settled, so any
/// request logged while the work runs is that work's own; the log is shown to
/// record both the purchase's submission and its read.
///
/// # Panics
/// Panics when live work is refused, asks the authority anything, or the
/// confirmed terms change.
#[tokio::test(flavor = "multi_thread")]
async fn live_work_never_asks_the_billing_authority() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let capture = GatewayCapture::start_with(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_billing_for_test(&simulator),
    )
    .await
    .expect("server starts");
    let srv = &capture.server;
    let admin = user(srv, "live-admin", &["admin"]).await;
    let quoted = status(srv, &admin).await;
    let operation = started(start(srv, &admin, &quote(&quoted, "team")).await);
    simulator.confirm(operation);
    let base = srv.base_url().expect("bound").to_owned();
    assert_eq!(
        simulator.notify(&base, operation).await.expect("answers"),
        StatusCode::NO_CONTENT
    );
    let paid = status(srv, &admin).await;
    assert!(paid.term.is_some() && paid.pending.is_none());
    let asked = simulator.requests();
    for method in ["PUT", "GET"] {
        assert!(
            asked.iter().any(|request| request.method == method),
            "the log sees every {method}: {asked:?}"
        );
    }

    simulator.set_outage(true);
    live_work(&capture, &admin).await;
    assert_eq!(simulator.requests(), asked, "live work asked the authority");
    assert_eq!(
        settled_terms(&status(srv, &admin).await),
        settled_terms(&paid)
    );
}

/// A checkout link stops working after its short life, charging and granting
/// nothing, and sending the same request again opens a new link to the same
/// operation, which replaces the old one and is charged once.
///
/// # Panics
/// Panics when an expired or replaced link still settles, the continuation is
/// another operation, or it is charged other than once.
#[tokio::test]
async fn an_expired_checkout_continues_under_the_same_operation() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let base = srv.base_url().expect("bound").to_owned();
    simulator.send_notices_to(Some(&base));
    let admin = user(&srv, "expiry-admin", &["admin"]).await;
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds");
    let page = async |link: &str| {
        let answer = browser.get(link).send().await.expect("the page answers");
        answer.status().as_u16()
    };
    let pay = async |link: &str| {
        let form = browser
            .post(format!("{link}/settle"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body("outcome=confirm");
        let answer = form.send().await.expect("the form answers");
        answer.status().as_u16()
    };
    let link = |(code_, body): (StatusCode, Value)| {
        let url = body["checkout"]["url"].as_str().map(str::to_owned);
        (started((code_, body)), url.expect("a checkout link"))
    };

    let opened = Utc::now();
    simulator.set_now(opened);
    let request = quote(&status(&srv, &admin).await, "individual");
    let (operation, first) = link(start(&srv, &admin, &request).await);
    simulator.set_now(opened + CHECKOUT_LIFETIME - chrono::TimeDelta::seconds(1));
    assert_eq!(page(&first).await, 200, "the link works for its whole life");
    simulator.set_now(opened + CHECKOUT_LIFETIME);
    assert_eq!((page(&first).await, pay(&first).await), (410, 410));
    assert_eq!(simulator.charges(), [], "an expired link charges nothing");
    let waiting = status(&srv, &admin).await;
    assert!(waiting.term.is_none());
    assert_eq!(
        waiting.pending.map(|pending| pending.operation_id),
        Some(operation)
    );

    let (continued, second) = link(start(&srv, &admin, &request).await);
    assert_eq!(continued, operation);
    assert_ne!(second, first);
    assert_eq!(pay(&first).await, 410, "the old link stays dead");
    assert_eq!(simulator.charges(), []);
    assert_eq!((pay(&second).await, pay(&second).await), (303, 303));
    let term = status(&srv, &admin).await.term.expect("the paid term");
    assert_eq!(term.operation_id, Some(operation));
    assert_eq!(simulator.charges().len(), 1);
}

/// A first purchase whose call to the authority was lost, and that nobody
/// returns to, does not keep the workspace waiting forever: the background pass
/// hands over the reserved terms under the same operation, and once they expire
/// unpaid the authority refuses them, charging nothing, so another administrator
/// can buy a plan.
///
/// # Panics
/// Panics when the operation is never handed over or never ends, other terms
/// are sent, or the workspace cannot choose again.
#[tokio::test]
async fn an_abandoned_checkout_frees_the_workspace() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let gone = user(&srv, "abandoning-admin", &["admin"]).await;
    let other = user(&srv, "remaining-admin", &["admin"]).await;
    simulator.set_outage(true);
    let request = quote(&status(&srv, &gone).await, "individual");
    let (code_, body) = start(&srv, &gone, &request).await;
    assert_eq!(code_, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let pending = status(&srv, &other).await.pending.expect("reserved");
    let operation = pending.operation_id;
    assert_eq!(simulator.record(operation), None, "it never got there");

    simulator.set_outage(false);
    cycles::reconciled(&srv, &other, |_| simulator.record(operation).is_some()).await;
    let record = simulator.record(operation).expect("handed over");
    assert_eq!(
        (&record.plan, &record.amount_due),
        (&pending.plan, &pending.quote.amount_due)
    );
    assert!(
        status(&srv, &other).await.pending.is_some(),
        "still payable"
    );

    let expires_at = pending.quote.expires_at.expect("a purchase expires");
    simulator.set_now(expires_at);
    let freed = cycles::reconciled(&srv, &other, |seen| seen.pending.is_none()).await;
    assert_eq!(freed.term, None);
    assert_eq!(simulator.charges(), []);
    simulator.set_now(Utc::now());
    let again = started(start(&srv, &other, &quote(&freed, "team")).await);
    assert_ne!(again, operation);
}

/// A deployment with no authority sells nothing, and setting usage prices does
/// not change that: there is no subscription or notice route and the browser
/// session offers no billing, while the priced usage report still works. The
/// same session on a selling deployment offers it to administrators alone.
///
/// # Panics
/// Panics when an ordinary install exposes anything commercial.
#[tokio::test]
async fn only_a_configured_authority_makes_a_deployment_commercial() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let offered = async |srv: &WyrdTestServer, role: &str| {
        let (_, name, password) = srv
            .bootstrap_password_user_in_tenant(
                srv.data_tenant_id(),
                &format!("session-{role}"),
                &[role],
            )
            .await
            .expect("user bootstraps");
        let cookie = wyrd_testing::human_login::oneshot_password_cookie(
            srv,
            &srv.public_origin(),
            "test-tenant-1",
            &name,
            secrecy::ExposeSecret::expose_secret(&password),
        )
        .await
        .expect("signs in");
        let answer = srv
            .oneshot(
                Request::get("/auth/browser/session")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("route responds");
        assert_eq!(answer.status(), StatusCode::OK);
        body_json(answer).await["sessions"][0]["hosted_billing"].clone()
    };

    let ordinary = WyrdTestServer::builder()
        .with_public_url_for_test(super::super::SOCIAL_ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let admin = user(&ordinary, "ordinary-admin", &["admin"]).await;
    let session = operator(&ordinary).await;
    let pricing = format!("/platform/tenants/{}/pricing", ordinary.data_tenant_id());
    for priced in [false, true] {
        if priced {
            let document = json!({ "schema_version": "1",
                "spec": fixture_catalog().plans[0].pricing });
            let (code_, body) =
                platform(&ordinary, &session, Method::PUT, &pricing, Some(document)).await;
            assert_eq!(code_, StatusCode::OK, "{body}");
            ordinary
                .backdate_usage_pricing_for_test(ordinary.data_tenant_id(), 1)
                .await
                .expect("the pricing takes effect");
        }
        for (method, uri) in [
            (Method::GET, SUBSCRIPTION),
            (Method::POST, SUBSCRIPTION),
            (
                Method::DELETE,
                "/v1/tenants/test-tenant-1/tenant/subscription/scheduled/01890000-0000-7000-8000-000000000000",
            ),
            (Method::POST, "/v1/billing/notices"),
        ] {
            let (code_, body) =
                tenant(&ordinary, &admin, method.clone(), uri, Some(json!({}))).await;
            assert_eq!(code_, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
        }
    }
    assert_eq!(offered(&ordinary, "admin").await, false);

    let srv = selling(&simulator).await;
    assert_eq!(offered(&srv, "admin").await, true);
    assert_eq!(offered(&srv, "viewer").await, false);
    assert_eq!(simulator.requests(), [], "discovery asks nothing");
}

/// The hosted status is one metadata statement however long the workspace's
/// billing history, and the operator's view of a subscribed workspace three
/// however many retention rules it has as well. Neither asks Bifrost or the
/// authority.
///
/// # Panics
/// Panics when the read grows with history or leaves PostgreSQL.
#[tokio::test]
async fn subscription_reads_cost_fixed_statements_however_long_the_history() {
    let capture = StatementCapture::installed(&["read_subscription", "read_operator_resources"]);
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "history-admin", &["admin"]).await;
    let session = operator(&srv).await;
    let operator_uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    for (first, last) in [(1, 1), (2, 50)] {
        let mut history = superuser.begin().await.expect("transaction opens");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *history)
            .await
            .expect("an operator session");
        sqlx::query(
            "INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments)
             SELECT $1, 'epoch'::timestamptz + make_interval(months => g),
                    'epoch'::timestamptz + make_interval(months => g + 1), 'epoch',
                    jsonb_build_array(jsonb_build_object(
                        'operation_id', NULL, 'plan', $2, 'base_amount', '15',
                        'effective_at', 'epoch'::timestamptz + make_interval(months => g),
                        'added_bytes', 0, 'receipt', NULL))
               FROM generate_series($3::int, $4::int) g",
        )
        .bind(srv.data_tenant_id().as_uuid())
        .bind(sqlx::types::Json(&fixture_catalog().plans[0]))
        .bind(first)
        .bind(last)
        .execute(&mut *history)
        .await
        .expect("history seeds");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_rules (data_tenant_id, fqn, horizon_amount, horizon_unit)
             SELECT $1, 'bifrost.datasets.rule_' || g, 30, 'days' FROM generate_series($2::int, $3::int) g",
        )
        .bind(srv.data_tenant_id().as_uuid())
        .bind(first)
        .bind(last)
        .execute(&mut *history)
        .await
        .expect("operator rules seed");
        history.commit().await.expect("history commits");
        capture.take();
        let _ = capture.take_submissions();
        let seen = status(&srv, &admin).await;
        let term = seen.term.expect("the latest term");
        assert_eq!(
            term.starts_at,
            DateTime::<Utc>::UNIX_EPOCH
                .checked_add_months(chrono::Months::new(u32::try_from(last).expect("count")))
                .expect("a month"),
            "the latest term is the one shown"
        );
        // Everything the handler ran but its transaction's own framing.
        let product = |mut statements: Vec<(String, String)>| {
            statements.retain(|(_, sql)| {
                let sql = sql.trim();
                sql != "COMMIT" && !sql.starts_with("SELECT set_config('app.current_tenant'")
            });
            statements
        };
        let statements = product(capture.take());
        assert_eq!(statements.len(), 1, "{last} cycles: {statements:?}");
        let (code_, body) = platform(&srv, &session, Method::GET, &operator_uri, None).await;
        assert_eq!(code_, StatusCode::OK, "{body}");
        assert!(body["subscription"].is_object(), "{body}");
        assert_eq!(
            body["resources"]["retention"].as_array().map(Vec::len),
            usize::try_from(last).ok()
        );
        let statements = product(capture.take());
        assert_eq!(
            statements.len(),
            3,
            "{last} rules and cycles: {statements:?}"
        );
        assert_eq!(capture.take_submissions(), 0);
    }
    assert_eq!(simulator.requests(), []);
}

/// Two simulators in one process share nothing: each refuses the other's
/// credential. Dropping one frees its port and removes its catalog, and the
/// other keeps serving, so a run leaves nothing behind.
///
/// # Panics
/// Panics when a simulator does not start, answers a stranger, or outlives
/// its last handle.
#[tokio::test(flavor = "multi_thread")]
async fn each_billing_simulator_is_isolated_and_cleans_up() {
    let (first, second) = (
        BillingSimulator::start().expect("simulator starts"),
        BillingSimulator::start().expect("simulator starts"),
    );
    let ask = |origin: String, token: String| async move {
        reqwest::Client::new()
            .get(format!(
                "{origin}v1/subscription-operations/{}",
                Uuid::now_v7()
            ))
            .bearer_auth(token)
            .send()
            .await
            .map(|answer| answer.status().as_u16())
    };
    let token = |simulator: &BillingSimulator| {
        let token = simulator.server_config().token.expect("a token");
        secrecy::ExposeSecret::expose_secret(&token).to_owned()
    };
    let (origin, own) = (first.origin().to_string(), token(&first));
    let (kept_origin, kept) = (second.origin().to_string(), token(&second));
    assert_eq!(ask(origin.clone(), own.clone()).await.ok(), Some(404));
    assert_eq!(ask(origin.clone(), kept.clone()).await.ok(), Some(401));

    let catalog = first.server_config().catalog_file.expect("a catalog");
    assert!(catalog.exists());
    drop(first);
    assert!(!catalog.exists(), "the catalog is removed");
    let port = reqwest::Url::parse(&origin)
        .ok()
        .and_then(|origin| origin.port())
        .expect("a port");
    let freed = tokio::time::timeout(SETTLE_DEADLINE, async {
        while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    assert!(freed.await.is_ok(), "the port is released");
    assert_eq!(ask(kept_origin, kept).await.ok(), Some(404));
}
