//! What a failed renewal does to a workspace and to nobody else's data: fourteen
//! days of normal service, a restriction that payment lifts, closure to
//! administrators, and an operator's review, each dated from the original due
//! time and announced by mail.
//!
//! [`cycles::age`] moves the stored cycles and their unpaid clock into the past,
//! so a test reaches a deadline on the database clock without waiting for it.
//! Nothing here writes a stage: the billing pass and the authority's signed
//! notices do.

use arrow::array::AsArray as _;
use arrow::datatypes::Int64Type;
use arrow::ipc::reader::StreamReader;
use chrono::{SubsecRound as _, TimeDelta};
use wyrd_spec::subscription::{
    AuthorityOutcome, DelinquencyStage, InvoiceLineKind, SubscriptionChange,
    SubscriptionDelinquency,
};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_sql::queries::auth::contacts::insert_verified_contact;
use wyrd_tonic::error::WYRD_ERROR_HEADER;
use wyrd_tonic::wyrd::v1::QueryTerminalOutcome;
use wyrd_tonic::wyrd::v1::bifrost_query_service_client::BifrostQueryServiceClient;
use wyrd_tonic::wyrd::v1::query_stream_frame::Frame;

use super::cycles::{
    GIB, accept, accepted, age, answered, change, mcp, offer, receipt, reconciled, subscribe,
};
use super::*;
use crate::platform_admin_e2e::contacts::relay_to_mailpit;
use crate::platform_admin_e2e::mail_to;

/// The refusal of an unpaid workspace.
const UNPAID: &str = "WYRD_AUTH_402_SUBSCRIPTION_UNPAID";

/// Bootstraps a User holding `roles` with a verified mail address no other test
/// uses; returns its token and that address.
///
/// # Panics
/// Panics when the User or its contact cannot be created.
async fn reachable(srv: &WyrdTestServer, name: &str, roles: &[&str]) -> (String, String) {
    let jwt = user(srv, name, roles).await;
    let me = "/v1/tenants/test-tenant-1/principals/me";
    let (_, profile) = tenant(srv, &jwt, Method::GET, me, None).await;
    let id = serde_json::from_value(profile["principal_id"].clone()).expect("a principal id");
    let address = format!("{name}-{}@example.test", Uuid::now_v7().simple());
    let mut conn = srv
        .state()
        .postgres
        .tenant_conn(srv.data_tenant_id())
        .await
        .expect("a tenant connection");
    insert_verified_contact(&mut conn, id, &address)
        .await
        .expect("the contact is stored");
    conn.commit().await.expect("commits");
    (jwt, address)
}

/// Subjects of the mail `address` received, oldest first.
async fn subjects(api: &str, address: &str) -> Vec<String> {
    let mail = mail_to(api, address).await;
    mail.into_iter().rev().map(|mail| mail.2).collect()
}

/// The name the workspace's mail calls it by.
///
/// # Panics
/// Panics when the workspace is not in the directory.
async fn display_name(srv: &WyrdTestServer) -> String {
    let store = srv.state().postgres.wyrd();
    let entry = store.tenant_directory_entry(srv.data_tenant_id()).await;
    entry.expect("the directory reads").expect("listed").1
}

/// Leaves the workspace on a renewed Team plan whose renewal invoice, due an
/// hour ago, the authority accepted and has not collected.
///
/// # Panics
/// Panics when the purchase or the renewal fails.
async fn renewed(
    srv: &WyrdTestServer,
    simulator: &BillingSimulator,
    admin: &str,
) -> SubscriptionStatus {
    let bought = subscribe(srv, simulator, admin, "team").await;
    let ends = bought.term.expect("the paid term").ends_at;
    let now = Utc::now().trunc_subsecs(6);
    simulator.collect_later();
    age(srv, ends - now + TimeDelta::hours(25)).await;
    reconciled(srv, admin, |seen| receipt(seen).is_some()).await
}

/// The unpaid renewal `seen` shows.
///
/// # Panics
/// Panics when it shows none.
fn unpaid(seen: &SubscriptionStatus) -> SubscriptionDelinquency {
    seen.delinquency.clone().expect("an unpaid renewal")
}

/// Moves the workspace to a minute past `days` after its renewal was due.
///
/// # Panics
/// Panics when it has no unpaid renewal or is already past that.
async fn reach_day(srv: &WyrdTestServer, admin: &str, days: i64) {
    let due = unpaid(&status(srv, admin).await).due_at;
    let by = due + TimeDelta::days(days) + TimeDelta::minutes(1) - Utc::now().trunc_subsecs(6);
    assert!(by > TimeDelta::zero(), "day {days} is past");
    age(srv, by).await;
}

/// Runs the billing pass until the unpaid renewal is at `stage`.
///
/// # Panics
/// Panics when it never gets there.
async fn at_stage(
    srv: &WyrdTestServer,
    admin: &str,
    stage: DelinquencyStage,
) -> SubscriptionStatus {
    let there = |seen: &SubscriptionStatus| {
        let unpaid = seen.delinquency.as_ref();
        unpaid.is_some_and(|unpaid| unpaid.stage == stage)
    };
    reconciled(srv, admin, there).await
}

/// Leaves the fixture workspace, administered with `admin`, with a failed
/// renewal at `stage`: the unpaid one it has, or its next when it has none.
///
/// # Panics
/// Panics when the workspace has no paid term or does not reach `stage`.
pub(crate) async fn unpaid_workspace(
    srv: &WyrdTestServer,
    simulator: &BillingSimulator,
    admin: &str,
    stage: DelinquencyStage,
) {
    let current = status(srv, admin).await;
    let held = current.delinquency.filter(|held| held.settled_at.is_none());
    let mut reached = held.map(|held| held.stage);
    if reached.is_none() {
        simulator.collect_later();
        simulator.fail_collection();
        let ends = current.term.expect("a paid term").ends_at;
        let now = Utc::now().trunc_subsecs(6);
        age(srv, ends - now + TimeDelta::hours(25)).await;
        at_stage(srv, admin, DelinquencyStage::Grace).await;
        reached = Some(DelinquencyStage::Grace);
    }
    for next in DelinquencyStage::ALL {
        if Some(next) > reached && next <= stage {
            reach_day(srv, admin, next.after().num_days()).await;
            at_stage(srv, admin, next).await;
        }
    }
}

/// Makes one Gateway call as `admin`; returns its status and stable code.
///
/// # Panics
/// Panics when the Gateway does not respond.
async fn gateway_call(srv: &WyrdTestServer, admin: &str) -> (StatusCode, Value) {
    let base = srv.base_url().expect("bound");
    let called = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(admin)
        .json(
            &json!({ "model": "openai/gpt-4o", "max_completion_tokens": 16, "messages": [
            { "role": "system", "content": "be brief" }, { "role": "user", "content": "hi" }
        ] }),
        )
        .send()
        .await
        .expect("the Gateway responds");
    let status = StatusCode::from_u16(called.status().as_u16()).expect("a status");
    let text = called.text().await.expect("the answer reads");
    let refused = [UNPAID, "WYRD_USAGE_429_BUDGET_EXCEEDED"];
    let named = refused.into_iter().find(|code| text.contains(code));
    (status, json!({ "code": named }))
}

/// One new request at each boundary a restricted workspace loses, as the status
/// and stable code it was answered with: ingest, a direct and a queued
/// execution, an upload, and a Gateway call.
///
/// # Panics
/// Panics when a route does not respond.
async fn new_work(
    srv: &WyrdTestServer,
    admin: &str,
    (service, judged): &(String, Value),
) -> Vec<(&'static str, StatusCode, String)> {
    let root = "/v1/tenants/test-tenant-1";
    let upload = json!({
        "card_uid": service,
        "relative_path": format!("{}.json", Uuid::now_v7().simple()),
        "expected_sha256": base64::engine::general_purpose::STANDARD.encode([0_u8; 32]),
        "expected_size_bytes": 2,
    });
    let mut answers = vec![("ingest", export(srv, admin).await)];
    for (name, route, body) in [
        ("execute", "verification/execute", judged.clone()),
        ("enqueue", "verification/enqueue", judged.clone()),
        ("upload", "cards/upload/init", upload),
    ] {
        let uri = format!("{root}/{route}");
        let answer = tenant(srv, admin, Method::POST, &uri, Some(body)).await;
        answers.push((name, answer));
    }
    answers.push(("gateway", gateway_call(srv, admin).await));
    answers
        .into_iter()
        .map(|(name, (status, body))| (name, status, code(&body).to_owned()))
        .collect()
}

/// Asserts that `jwt` is refused a direct execution for nonpayment alike whether
/// the Verifier it names exists, as `judged` does, or not.
///
/// # Panics
/// Panics when either answer is anything else.
async fn execution_reveals_no_target(srv: &WyrdTestServer, jwt: &str, judged: &Value) {
    let mut missing = judged.clone();
    missing["verifier_card_uid"] = json!(Uuid::now_v7());
    for body in [judged.clone(), missing] {
        let uri = "/v1/tenants/test-tenant-1/verification/execute";
        let (status, body) = tenant(srv, jwt, Method::POST, uri, Some(body)).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::PAYMENT_REQUIRED, UNPAID),
            "{body}"
        );
    }
}

/// Every boundary of [`new_work`] with its ordinary success.
fn admitted() -> Vec<(&'static str, StatusCode, String)> {
    let ok = |name| (name, StatusCode::OK, String::new());
    vec![
        ok("ingest"),
        ok("execute"),
        ("enqueue", StatusCode::ACCEPTED, String::new()),
        ok("upload"),
        ok("gateway"),
    ]
}

/// Every boundary of [`new_work`] refused for nonpayment.
fn refused() -> Vec<(&'static str, StatusCode, String)> {
    admitted()
        .into_iter()
        .map(|(name, ..)| (name, StatusCode::PAYMENT_REQUIRED, UNPAID.to_owned()))
        .collect()
}

/// The rows one query counts, or the refusal's status.
///
/// # Panics
/// Panics when the route does not respond.
async fn counted(srv: &WyrdTestServer, jwt: &str, table: &str) -> Result<String, StatusCode> {
    let request = Request::post("/v1/tenants/test-tenant-1/query")
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(Body::from(
            json!({ "sql": format!("SELECT count(*) AS n FROM {table}") }).to_string(),
        ))
        .expect("request builds");
    let answer = srv
        .oneshot_authenticated(jwt, request)
        .await
        .expect("query responds");
    if answer.status() != StatusCode::OK {
        return Err(answer.status());
    }
    let bytes = axum::body::to_bytes(answer.into_body(), 1 << 20)
        .await
        .expect("the answer reads");
    Ok(hex::encode(bytes))
}

/// The rows one query counts over gRPC, read to the end of its stream, or the
/// stable code it is refused with.
///
/// # Panics
/// Panics when the listener is unreachable, a refusal carries no problem, or an
/// admitted query does not stream one count and then succeed.
async fn counted_over_grpc(srv: &WyrdTestServer, jwt: &str, table: &str) -> Result<i64, String> {
    let url = srv.grpc_url().expect("a bound gRPC listener");
    let channel = wyrd_tonic::tonic::transport::Endpoint::from_shared(url)
        .expect("a gRPC address")
        .connect()
        .await
        .expect("gRPC connects");
    let body = json!({ "sql": format!("SELECT count(*) AS n FROM {table}") });
    let query: BifrostQueryRequest = serde_json::from_value(body).expect("a query");
    let mut request = wyrd_tonic::tonic::Request::new(query.into());
    let bearer = format!("Bearer {jwt}").parse().expect("a header value");
    request.metadata_mut().insert("x-wyrd-access-token", bearer);
    let answer = BifrostQueryServiceClient::new(channel).query(request).await;
    let mut stream = match answer {
        Ok(answer) => answer.into_inner(),
        Err(refusal) => {
            let problem = refusal.metadata().get_bin(WYRD_ERROR_HEADER);
            let problem = problem.expect("a problem").to_bytes().expect("it decodes");
            let problem: Value = serde_json::from_slice(&problem).expect("problem JSON");
            return Err(code(&problem).to_owned());
        }
    };
    let (mut ipc, mut end) = (Vec::new(), None);
    while let Some(frame) = stream.message().await.expect("the stream reads") {
        assert!(end.is_none(), "nothing follows the terminal frame");
        match frame.frame.expect("a frame") {
            Frame::Schema(schema) => ipc.extend(schema.arrow_ipc_schema),
            Frame::Batch(batch) => ipc.extend(batch.arrow_ipc_batch),
            Frame::Terminal(terminal) => {
                ipc.extend(&terminal.arrow_ipc_eos);
                end = Some(terminal);
            }
        }
    }
    let end = end.expect("a terminal frame");
    assert_eq!(end.outcome(), QueryTerminalOutcome::Success, "{end:?}");
    let batches: Vec<_> = StreamReader::try_new(ipc.as_slice(), None)
        .expect("an Arrow stream")
        .collect::<Result<_, _>>()
        .expect("the batches decode");
    let counts: Vec<i64> = batches
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_primitive::<Int64Type>()
                .values()
                .to_vec()
        })
        .collect();
    let [count] = counts[..] else {
        panic!("one count: {counts:?}");
    };
    Ok(count)
}

/// The date `days` after the renewal that began `seen`'s term was due, a day
/// after it, as mail writes it. It owes nothing to the unpaid clock itself.
///
/// # Panics
/// Panics when `seen` shows no term.
fn on_day(seen: &SubscriptionStatus, days: i64) -> String {
    let renewed = seen.term.as_ref().expect("the renewed term").starts_at;
    let at = renewed + TimeDelta::hours(24) + TimeDelta::days(days);
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// Asserts that the newest message `address` received contains each of `parts`.
///
/// # Panics
/// Panics when one is missing.
async fn newest_says(api: &str, address: &str, parts: &[String]) {
    let text = mail_to(api, address).await.remove(0).3;
    for part in parts {
        assert!(text.contains(part.as_str()), "{part}: {text}");
    }
}

/// Presses `outcome` on the authority's own checkout `page` and returns the
/// status it answers with.
///
/// # Panics
/// Panics when the page is unreachable.
async fn at_checkout(page: &str, outcome: &str) -> u16 {
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds");
    let pressed = browser.post(format!("{page}/settle"));
    let answer = pressed.form(&[("outcome", outcome)]).send().await;
    answer.expect("the checkout answers").status().as_u16()
}

/// Opens the billing portal as `admin` and pays everything outstanding there.
///
/// # Panics
/// Panics when the portal does not open on the authority or refuses.
async fn pay_at_portal(srv: &WyrdTestServer, simulator: &BillingSimulator, admin: &str) {
    let portal = format!("{SUBSCRIPTION}/portal");
    let (code_, body) = tenant(srv, admin, Method::POST, &portal, None).await;
    assert_eq!(code_, StatusCode::CREATED, "{body}");
    let page = body["url"].as_str().expect("a portal page");
    assert!(page.starts_with(simulator.origin().as_str()), "{page}");
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds");
    let paid = browser.post(format!("{page}/pay")).send().await;
    assert_eq!(paid.expect("the portal answers").status().as_u16(), 303);
}

/// An invoice the authority is only slow to collect, or an authority that is
/// out, restricts nobody. A confirmed failure alone mails both administrators at
/// once with the deadline, though the authority goes out right after, and again
/// on days 7, during another outage, and 13, while every kind of work goes on. After day 14 an outage still holds the restriction off; the first answer
/// that the invoice is unpaid then stops new ingest, uploads, executions and
/// Gateway calls while reading, cleanup and access administration work and
/// nothing renews. Repeated notices never move a date or repeat mail. Paying on
/// the portal restores work at once with the same cycle, dates and usage, and a
/// storage limit of the workspace's own still refuses its upload.
///
/// # Panics
/// Panics when service stops early or late, a notice is missing, repeated or
/// reaches a member, or recovery changes a counter or lifts another limit.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpaid_renewal_restricts_after_two_weeks_and_payment_restores_it() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let capture = GatewayCapture::start_with(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_billing_for_test(&simulator),
    )
    .await
    .expect("server starts");
    let srv = &capture.server;
    let base = srv.base_url().expect("bound").to_owned();
    let api = relay_to_mailpit(srv, &operator(srv).await).await;
    let (admin, address) = reachable(srv, "unpaid-admin", &["admin"]).await;
    let (_, second) = reachable(srv, "unpaid-second", &["admin"]).await;
    let (_, member) = reachable(srv, "unpaid-member", &["viewer"]).await;
    let work = judgeable(srv).await;
    capture.capture_call().await.expect("the Gateway answers");
    let notify = async || {
        let answers = simulator.notify_invoices(&base, srv.data_tenant_id()).await;
        answers.expect("the server answers")
    };

    let waiting = renewed(srv, &simulator, &admin).await;
    assert_eq!(waiting.delinquency, None, "unpaid is not failed");
    let renewed_at = waiting.term.as_ref().expect("the renewed term").starts_at;
    simulator.fail_collection();
    simulator.set_outage(true);
    assert_eq!(notify().await, [StatusCode::SERVICE_UNAVAILABLE]);
    let blind = reconciled(srv, &admin, |_| true).await;
    assert_eq!(blind.delinquency, None, "an outage confirms nothing");
    assert_eq!(subjects(&api, &address).await, [""; 0]);

    simulator.set_outage(false);
    // One notice confirms the failure; from here on nobody can ask again.
    assert_eq!(notify().await, [StatusCode::NO_CONTENT]);
    simulator.set_outage(true);
    let name = display_name(srv).await;
    let mut expected = vec![format!("Payment failed for {name} on Wyrd")];
    for to in [&address, &second] {
        assert_eq!(subjects(&api, to).await, expected, "from one notice");
    }
    let failed = status(srv, &admin).await;
    let due = unpaid(&failed);
    assert_eq!(due.stage, DelinquencyStage::Grace);
    assert_eq!(due.due_at, renewed_at + TimeDelta::hours(24));
    assert_eq!(due.restricts_at, due.due_at + TimeDelta::days(14));
    let parts = [
        format!("due {}", on_day(&failed, 0)),
        format!("until {}", on_day(&failed, 14)),
        "metered charges continue".to_owned(),
        "/t/test-tenant-1/settings/usage".to_owned(),
    ];
    newest_says(&api, &address, &parts).await;
    // The same confirmation again mails nobody and moves nothing.
    simulator.set_outage(false);
    assert_eq!(notify().await, [StatusCode::NO_CONTENT]);
    simulator.set_outage(true);
    for to in [&address, &second] {
        assert_eq!(subjects(&api, to).await, expected, "from a repeat");
    }
    assert_eq!(unpaid(&status(srv, &admin).await), due);

    accept(srv, Utc::now(), 1, 3 * GIB).await;
    for (day, subject) in [
        (7, format!("Reminder: payment overdue for {name} on Wyrd")),
        (13, format!("Last day before {name} is restricted on Wyrd")),
    ] {
        reach_day(srv, &admin, day).await;
        // The outage of the failure lasts through the first reminder.
        let answer = if day == 7 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::NO_CONTENT
        };
        for _ in 0..2 {
            assert_eq!(notify().await, [answer]);
            reconciled(srv, &admin, |_| true).await;
        }
        simulator.set_outage(false);
        expected.push(subject);
        assert_eq!(subjects(&api, &address).await, expected);
        let seen = status(srv, &admin).await;
        let until = format!("until {}", on_day(&seen, 14));
        newest_says(&api, &address, &[until]).await;
    }
    assert_eq!(new_work(srv, &admin, &work).await, admitted(), "day 13");

    simulator.set_outage(true);
    reach_day(srv, &admin, 14).await;
    let blind = reconciled(srv, &admin, |_| true).await;
    assert_eq!(unpaid(&blind).stage, DelinquencyStage::Grace);
    simulator.set_outage(false);
    let held = at_stage(srv, &admin, DelinquencyStage::Restricted).await;
    expected.push(format!("{name} is restricted on Wyrd"));
    assert_eq!(subjects(&api, &address).await, expected);
    let parts = [
        format!("stopped {}", on_day(&held, 14)),
        format!("closes {}", on_day(&held, 30)),
        format!("until {}", on_day(&held, 90)),
    ];
    newest_says(&api, &address, &parts).await;
    let probe = || new_work(srv, &admin, &work);
    assert_eq!(within_propagation(&refused(), probe).await, refused());
    assert!(held.offers.is_empty(), "it pays its invoice instead");
    assert!(
        counted(srv, &admin, "bifrost.verification.executions")
            .await
            .is_ok()
    );
    let role = "/v1/tenants/test-tenant-1/access/roles/export_reader";
    let operations = json!({ "operations": [{ "resource": "usage", "action": "read" }] });
    let kept = answered(srv, &admin, Method::PUT, role, Some(operations)).await;
    assert!(kept.is_success(), "access administration: {kept}");
    let kept = answered(srv, &admin, Method::DELETE, role, None).await;
    assert!(kept.is_success(), "cleanup: {kept}");
    let before = reconciled(srv, &admin, |seen| accepted(seen, 3 * GIB)).await;

    // The workspace's own storage limit, which payment has nothing to do with.
    let own = json!({ "object_storage": { "bytes": 1, "on_exhaustion": "reject" } });
    let state = srv.state();
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            srv.data_tenant_id(),
            &serde_json::from_value(own).expect("a limit"),
            2,
        )
        .await;
    simulator.send_notices_to(Some(&base));
    pay_at_portal(srv, &simulator, &admin).await;
    let recovered = status(srv, &admin).await;
    assert!(unpaid(&recovered).settled_at.is_some(), "settled at once");
    let mut limited = admitted();
    for (name, status, code) in &mut limited {
        // The Gateway keeps captured payloads in the same storage.
        if ["upload", "gateway"].contains(name) {
            *status = StatusCode::TOO_MANY_REQUESTS;
            "WYRD_USAGE_429_BUDGET_EXCEEDED".clone_into(code);
        }
    }
    assert_eq!(within_propagation(&limited, probe).await, limited);
    let after = reconciled(srv, &admin, |seen| accepted(seen, 3 * GIB)).await;
    let term = |seen: &SubscriptionStatus| {
        let term = seen.term.clone().expect("the term");
        (term.plan.name, term.starts_at, term.ends_at)
    };
    assert_eq!(term(&after), term(&before), "the same cycle goes on");
    assert_eq!(subjects(&api, &address).await, expected, "no more mail");
    assert_eq!(subjects(&api, &second).await, expected);
    assert_eq!(
        subjects(&api, &member).await,
        [""; 0],
        "a member is not told"
    );
}

/// A failure confirmed only on day 8 keeps the original deadlines. Still unpaid
/// on day 30 the subscription closes: a member is refused even reading, over
/// HTTP, gRPC and MCP, while an administrator reads, exports and cleans up. An outage
/// on day 30 closes nothing, and the anniversary that passed meanwhile renewed
/// nothing. Paying the old invoice after closure reopens nothing, and the last
/// period's excess, invoiced after that, is shown and paid the same way. The
/// last call goes out on day 83. On day 90 the operator is shown the workspace
/// for review and administrators keep only that status; a checkout begun before
/// takes no payment from then on. Plan limits, retention and data are untouched
/// throughout. Only a new subscription reopens the workspace: here one paid for
/// a minute before the deadline that Wyrd learns of after it. While closed and
/// under review a direct execution is refused before its Verifier is looked up.
///
/// # Panics
/// Panics when a date moves, access is wider or narrower than its stage, or
/// anything is erased.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_workspace_is_left_to_administrators_and_then_to_the_operator() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let session = operator(&srv).await;
    let api = relay_to_mailpit(&srv, &session).await;
    let (admin, address) = reachable(&srv, "closing-admin", &["admin"]).await;
    let member = user(&srv, "closing-member", &["viewer"]).await;
    let (code_, body) = export(&srv, &admin).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    srv.flush_bifrost().await.expect("the span lands");
    let spans = "bifrost.traces.spans";
    let rows = counted(&srv, &member, spans).await.expect("a member reads");
    let streamed = counted_over_grpc(&srv, &member, spans).await;
    assert!(streamed.as_ref().is_ok_and(|spans| *spans > 0));
    let role = "/v1/tenants/test-tenant-1/access/roles/closing_reader";
    let operations = json!({ "operations": [{ "resource": "usage", "action": "read" }] });
    let kept = answered(&srv, &admin, Method::PUT, role, Some(operations)).await;
    assert!(kept.is_success(), "the role to clean up: {kept}");
    let (_, judged) = judgeable(&srv).await;

    renewed(&srv, &simulator, &admin).await;
    let waiting = reconciled(&srv, &admin, |_| true).await;
    age(&srv, TimeDelta::days(8)).await;
    let starts = status(&srv, &admin).await.term.expect("a term").starts_at;
    assert_eq!(waiting.delinquency, None);
    simulator.fail_collection();
    let late = at_stage(&srv, &admin, DelinquencyStage::Grace).await;
    let original = unpaid(&late);
    assert_eq!(original.due_at, starts + TimeDelta::hours(24));
    let limits = plan_defaults(&srv).await;
    let name = display_name(&srv).await;
    let mut expected = vec![
        format!("Payment failed for {name} on Wyrd"),
        format!("Reminder: payment overdue for {name} on Wyrd"),
    ];
    assert_eq!(subjects(&api, &address).await, expected);

    reach_day(&srv, &admin, 14).await;
    at_stage(&srv, &admin, DelinquencyStage::Restricted).await;
    // Beyond Team's 100 GiB, and still inside the period when it closes.
    let used = Utc::now() - TimeDelta::days(5);
    accept(&srv, used, 1, 110 * GIB).await;
    simulator.set_outage(true);
    reach_day(&srv, &admin, 30).await;
    let blind = reconciled(&srv, &admin, |_| true).await;
    assert_eq!(unpaid(&blind).stage, DelinquencyStage::Restricted);
    let over = blind.term.as_ref().expect("the restricted term");
    assert!(over.ends_at <= blind.quoted_at, "the anniversary passed");
    assert_eq!(
        over.starts_at + TimeDelta::hours(24),
        unpaid(&blind).due_at,
        "and opened no period"
    );
    assert!(counted(&srv, &member, spans).await.is_ok());
    simulator.set_outage(false);
    let closed = at_stage(&srv, &admin, DelinquencyStage::Closed).await;
    let dates = unpaid(&closed);
    let term = closed.term.clone().expect("the closed term");
    assert!(term.ends_at <= dates.closes_at + TimeDelta::minutes(5));
    expected.push(format!("{name} is restricted on Wyrd"));
    expected.push(format!("The {name} subscription is closed on Wyrd"));
    assert_eq!(subjects(&api, &address).await, expected);
    let parts = [
        format!("closed after {}", on_day(&closed, 30)),
        format!("until {}", on_day(&closed, 90)),
    ];
    newest_says(&api, &address, &parts).await;

    let turned_away = Err(StatusCode::PAYMENT_REQUIRED);
    let member_reads = || counted(&srv, &member, spans);
    let seen = within_propagation(&turned_away, member_reads).await;
    assert_eq!(seen, turned_away);
    let refusal = counted_over_grpc(&srv, &member, spans).await;
    assert_eq!(refusal, Err(UNPAID.to_owned()));
    let discovery = "/v1/gateway/capabilities";
    let (code_, body) = tenant(&srv, &member, Method::GET, discovery, None).await;
    assert_eq!((code_, code(&body)), (StatusCode::PAYMENT_REQUIRED, UNPAID));
    let (code_, body) = tenant(&srv, &admin, Method::GET, discovery, None).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    for jwt in [&member, &admin] {
        execution_reveals_no_target(&srv, jwt, &judged).await;
    }
    let admitted = counted_over_grpc(&srv, &admin, spans).await;
    assert_eq!(admitted, streamed, "an administrator reads the same rows");
    let list = "operator_connections.list";
    let answer = mcp(&srv, &member, "wyrd.read", list, json!({})).await;
    assert_eq!(answer["error"]["data"]["code"], UNPAID, "{answer}");
    let answer = mcp(&srv, &admin, "wyrd.read", list, json!({})).await;
    assert_eq!(answer["error"], Value::Null, "{answer}");
    assert_eq!(counted(&srv, &admin, spans).await.as_ref(), Ok(&rows));
    let (code_, body) = export(&srv, &admin).await;
    assert_eq!((code_, code(&body)), (StatusCode::PAYMENT_REQUIRED, UNPAID));
    let cleanup = answered(&srv, &admin, Method::DELETE, role, None).await;
    assert!(cleanup.is_success(), "cleanup: {cleanup}");

    simulator.collect();
    let paid = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some_and(|receipt| receipt.paid_at.is_some())
    })
    .await;
    assert_eq!(unpaid(&paid).stage, DelinquencyStage::Closed);
    assert_eq!(unpaid(&paid).settled_at, None);
    assert_eq!(export(&srv, &admin).await.0, StatusCode::PAYMENT_REQUIRED);
    assert!(
        paid.offers
            .iter()
            .all(|o| o.change == SubscriptionChange::Start)
    );
    assert_eq!(offer(&paid, "team").amount_due.as_str(), "49");
    assert!(paid.offers.iter().all(|offer| offer.plan.name != "free"));

    simulator.collect_later();
    let settled = paid.invoice.expect("the paid renewal").invoice_id;
    age(&srv, TimeDelta::hours(25)).await;
    let last = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some_and(|receipt| receipt.paid_at.is_none())
    })
    .await;
    let excess = last.invoice.expect("the last invoice");
    assert_ne!(excess.invoice_id, settled);
    let kinds: Vec<_> = excess.lines.iter().map(|line| line.kind).collect();
    assert_eq!(kinds, [InvoiceLineKind::Excess]);
    simulator.send_notices_to(Some(srv.base_url().expect("bound")));
    pay_at_portal(&srv, &simulator, &admin).await;
    let clear = status(&srv, &admin).await;
    let shown = clear.invoice.as_ref().expect("the last invoice");
    assert_eq!(shown.invoice_id, excess.invoice_id);
    assert!(receipt(&clear).is_some_and(|receipt| receipt.paid_at.is_some()));
    assert_eq!(unpaid(&clear).stage, DelinquencyStage::Closed);

    reach_day(&srv, &admin, 83).await;
    let last = reconciled(&srv, &admin, |_| true).await;
    expected.push(format!(
        "Seven days left to export data from {name} on Wyrd"
    ));
    assert_eq!(subjects(&api, &address).await, expected);
    let ends = format!("ends {}", on_day(&last, 90));
    newest_says(&api, &address, &[ends]).await;
    reach_day(&srv, &admin, 89).await;
    let last = status(&srv, &admin).await;
    // Begun so late that the checkout's own life would outlast the deadline:
    // only the deadline can refuse it.
    let deadline = unpaid(&last).review_at;
    simulator.set_now(deadline - CHECKOUT_LIFETIME / 2);
    let (code_, body) = change(&srv, &admin, &last, "team").await;
    let checkout = body["checkout"]["url"].as_str().expect("a checkout page");
    let checkout = checkout.to_owned();
    let again = started((code_, body));
    let charged = simulator.charges();
    // Out from here on, so Wyrd cannot learn of the expiry the page shows.
    simulator.set_outage(true);
    simulator.set_now(deadline);
    assert_eq!(at_checkout(&checkout, "confirm").await, 410);
    assert_eq!(simulator.charges(), charged);
    // Had it been paid a minute earlier instead, with the notice lost and the
    // provider out until the review began.
    simulator.set_now(deadline - TimeDelta::minutes(1));
    assert_eq!(at_checkout(&checkout, "delay").await, 303);
    assert_eq!(simulator.charges().len(), charged.len() + 1);

    reach_day(&srv, &admin, 90).await;
    // The provider's record moves into the past with the workspace.
    let paid_at = unpaid(&status(&srv, &admin).await).review_at - TimeDelta::minutes(1);
    simulator.tamper(again, |record| {
        let AuthorityOutcome::Confirmed { confirmed_at } = &mut record.outcome else {
            panic!("the checkout was paid: {record:?}");
        };
        assert_eq!(*confirmed_at, deadline - TimeDelta::minutes(1));
        *confirmed_at = paid_at;
    });
    let review = at_stage(&srv, &admin, DelinquencyStage::Review).await;
    assert!(review.offers.is_empty());
    let shut = || counted(&srv, &admin, spans);
    assert_eq!(within_propagation(&turned_away, shut).await, turned_away);
    execution_reveals_no_target(&srv, &admin, &judged).await;
    let portal = format!("{SUBSCRIPTION}/portal");
    let (code_, body) = tenant(&srv, &admin, Method::POST, &portal, None).await;
    assert_eq!((code_, code(&body)), (StatusCode::PAYMENT_REQUIRED, UNPAID));
    let resources = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let (code_, body) = platform(&srv, &session, Method::GET, &resources, None).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    assert_eq!(body["delinquency"], json!(unpaid(&review)));
    assert_eq!(plan_defaults(&srv).await, limits, "no demotion");
    assert_eq!(subjects(&api, &address).await, expected);

    simulator.set_now(Utc::now().trunc_subsecs(6));
    simulator.set_outage(false);
    reconciled(&srv, &admin, |seen| seen.delinquency.is_none()).await;
    let reads = || counted(&srv, &member, spans);
    let same = Ok(rows);
    assert_eq!(
        within_propagation(&same, reads).await,
        same,
        "all data kept"
    );
    let reopened = status(&srv, &admin).await;
    assert_eq!(reopened.delinquency, None);
    let fresh = reopened.term.expect("a new term");
    assert_eq!(fresh.operation_id, Some(again));
    assert_eq!(fresh.starts_at, paid_at, "from the payment");
    assert_eq!(export(&srv, &admin).await.0, StatusCode::OK);
}

/// On a deployment that sells plans, the check for an unpaid subscription costs
/// a known workspace no PostgreSQL statement at any boundary it was added to. A
/// replica that forgot the workspace reads its policy once, which the capture
/// sees; the next call at the same boundary reads none. Once warm, a query, a
/// direct execution, a Gateway call, a gRPC query read to its end and an ingest
/// run no statement from admission through execution, and an MCP read runs only
/// its own. Ingest's batches are committed by a loop shared between callers,
/// outside any request.
///
/// # Panics
/// Panics when a boundary refuses, its cold read is not observed, or a warm
/// call keeps running a statement it is not permitted.
#[tokio::test(flavor = "multi_thread")]
async fn a_known_workspace_is_admitted_from_memory_at_every_boundary() {
    let statements = StatementCapture::installed(&[
        "request",
        "gateway.invoke",
        "grpc",
        "bifrost.gate",
        "bifrost.oracle",
    ]);
    let simulator = BillingSimulator::start().expect("simulator starts");
    let capture = GatewayCapture::start_with(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_billing_for_test(&simulator),
    )
    .await
    .expect("server starts");
    let srv = &capture.server;
    let admin = user(srv, "warm-admin", &["admin"]).await;
    let (_, judged) = judgeable(srv).await;
    capture.capture_call().await.expect("the Gateway answers");
    let results = "bifrost.verification.executions";
    assert_eq!(export(srv, &admin).await.0, StatusCode::OK);
    srv.flush_bifrost().await.expect("the span lands");
    let seeded = "bifrost.traces.spans WHERE name = 'live work'";
    let policies = &srv.state().tenant_policies;
    policies.listening_for_test().await;
    let call = async |boundary: &str| match boundary {
        "query" => assert!(counted(srv, &admin, results).await.is_ok()),
        "execute" => {
            let uri = "/v1/tenants/test-tenant-1/verification/execute";
            let (code_, body) = tenant(srv, &admin, Method::POST, uri, Some(judged.clone())).await;
            assert_eq!(code_, StatusCode::OK, "{body}");
        }
        "gateway" => assert_eq!(gateway_call(srv, &admin).await.0, StatusCode::OK),
        "grpc" => assert_eq!(counted_over_grpc(srv, &admin, seeded).await, Ok(1)),
        "ingest" => assert_eq!(export(srv, &admin).await.0, StatusCode::OK),
        _ => {
            let list = "operator_connections.list";
            let answer = mcp(srv, &admin, "wyrd.read", list, json!({})).await;
            assert_eq!(answer["error"], Value::Null, "{answer}");
        }
    };
    let policy = |ran: &[(String, String)]| {
        ran.iter()
            .filter(|(_, sql)| sql.contains("wyrd.tenant_policies"))
            .count()
    };
    // Everything a warm call may run, in order: only this MCP operation reads
    // rows of its own.
    let own: &[&str] = &["FROM wyrd.operator_connections", "COMMIT"];
    for (boundary, permitted) in [
        ("query", &[][..]),
        ("execute", &[]),
        ("gateway", &[]),
        ("grpc", &[]),
        ("ingest", &[]),
        ("mcp", own),
    ] {
        policies.forget_for_test();
        statements.take();
        call(boundary).await;
        let cold = statements.take();
        assert_eq!(policy(&cold), 1, "{boundary} is checked: {cold:?}");
        let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
        loop {
            call(boundary).await;
            let warm = statements.take();
            assert_eq!(policy(&warm), 0, "{boundary}: {warm:?}");
            if warm.len() == permitted.len()
                && warm
                    .iter()
                    .zip(permitted)
                    .all(|((_, sql), own)| sql.contains(own))
            {
                break;
            }
            // Another cache, such as the caller's authority, is still filling.
            assert!(
                tokio::time::Instant::now() < deadline,
                "{boundary}: {warm:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
