//! What happens to a subscription after its first payment: an upgrade inside a
//! cycle, the renewal, the closed cycle's one invoice and its corrections, and
//! a change that waits for renewal.
//!
//! Payments are confirmed through the real route and the simulator; [`age`]
//! then moves the stored cycles into the past, so a test reaches an anniversary
//! without waiting for one.

use chrono::{SubsecRound as _, TimeDelta};
use wyrd_gateway::GatewayCost;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::CurrencyCode;
use wyrd_spec::subscription::{InvoiceLineKind, SubscriptionChange, SubscriptionOffer};
use wyrd_testing::billing::BillingDocument;

use super::*;

/// One GiB in bytes.
const GIB: u64 = 1 << 30;
/// The fixture workspace's scheduled change.
const SCHEDULED: &str = "/v1/tenants/test-tenant-1/tenant/subscription/scheduled";

/// Buys `plan` for the workspace, paid two weeks ago, with usage recorded since
/// before then.
///
/// # Panics
/// Panics when the purchase is refused.
async fn subscribe(
    srv: &WyrdTestServer,
    simulator: &BillingSimulator,
    admin: &str,
    plan: &str,
) -> SubscriptionStatus {
    operator_sql(
        srv,
        sqlx::query(
            "UPDATE vala.usage_accounting
                SET accounting_start = accounting_start - interval '90 days'",
        ),
    )
    .await;
    simulator.set_now((Utc::now() - TimeDelta::days(14)).trunc_subsecs(6));
    let bought = change(srv, admin, &status(srv, admin).await, plan).await;
    pay(srv, simulator, started(bought)).await;
    simulator.set_now(Utc::now().trunc_subsecs(6));
    status(srv, admin).await
}

/// Asks for `plan` at the quote `quoted` shows.
///
/// # Panics
/// Panics when the route does not respond.
async fn change(
    srv: &WyrdTestServer,
    admin: &str,
    quoted: &SubscriptionStatus,
    plan: &str,
) -> (StatusCode, Value) {
    start(srv, admin, &quote(quoted, plan)).await
}

/// Pays `operation` and lets its notice arrive.
///
/// # Panics
/// Panics when the notice is not accepted.
async fn pay(
    srv: &WyrdTestServer,
    simulator: &BillingSimulator,
    operation: SubscriptionOperationId,
) {
    simulator.confirm(operation);
    let base = srv.base_url().expect("bound");
    assert_eq!(
        simulator.notify(base, operation).await.expect("answers"),
        StatusCode::NO_CONTENT
    );
}

/// Runs one statement as an operator.
///
/// # Panics
/// Panics when Postgres refuses it.
async fn operator_sql(
    srv: &WyrdTestServer,
    statement: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) {
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    let mut tx = pool.begin().await.expect("transaction opens");
    sqlx::query("SET LOCAL app.operator = 'on'")
        .execute(&mut *tx)
        .await
        .expect("an operator session");
    statement.execute(&mut *tx).await.expect("statement runs");
    tx.commit().await.expect("commits");
}

/// Moves every cycle of the workspace `by` into the past.
///
/// # Panics
/// Panics when the cycles cannot be rewritten.
async fn age(srv: &WyrdTestServer, by: TimeDelta) {
    operator_sql(
        srv,
        sqlx::query(
            "UPDATE wyrd.subscription_cycles c
                SET starts_at = starts_at - d.by, ends_at = ends_at - d.by,
                    anchor_at = ends_at - d.by,
                    segments = (SELECT jsonb_agg(jsonb_set(s, '{effective_at}',
                                       to_jsonb((s->>'effective_at')::timestamptz - d.by)) ORDER BY n)
                                  FROM jsonb_array_elements(segments) WITH ORDINALITY AS t(s, n))
               FROM (SELECT $2::bigint * interval '1 microsecond' AS by) d
              WHERE data_tenant_id = $1",
        )
        .bind(srv.data_tenant_id().as_uuid())
        .bind(by.num_microseconds().expect("a short interval")),
    )
    .await;
}

/// Records `deliveries` of `bytes` each accepted at `at` with the billing meter,
/// as Scribe does.
///
/// # Panics
/// Panics when the meter refuses them.
async fn accept(srv: &WyrdTestServer, at: DateTime<Utc>, deliveries: u32, bytes: u64) {
    let meter = ScribeUsageEmitter::new(std::sync::Arc::clone(srv.state().bifrost.scribe_outbox()));
    let summary = UsageSummary {
        meter_version: USAGE_METER_VERSION,
        entries: vec![UsageEntry {
            accepted_at_micros: at.timestamp_micros(),
            source: UsageSource::Traces,
            bytes,
            rows: 1,
            objects: 0,
        }],
    };
    for _ in 0..deliveries {
        meter
            .emit(srv.data_tenant_id(), Uuid::now_v7(), &summary)
            .await
            .expect("the meter records ingress");
    }
    srv.project_usage().await.expect("usage is recorded");
}

/// Runs the billing pass over every cycle until `done` holds, and returns that
/// status.
///
/// # Panics
/// Panics when it never does.
async fn reconciled(
    srv: &WyrdTestServer,
    admin: &str,
    done: impl Fn(&SubscriptionStatus) -> bool,
) -> SubscriptionStatus {
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    loop {
        operator_sql(
            srv,
            sqlx::query(
                "UPDATE wyrd.subscription_cycles SET due_at = statement_timestamp()
                  WHERE data_tenant_id = $1",
            )
            .bind(srv.data_tenant_id().as_uuid()),
        )
        .await;
        let state = srv.state();
        wyrd_server_platform::reconcile_subscriptions(
            state.platform_state(),
            &state.subscription_meter(),
        )
        .await
        .expect("the pass runs");
        let seen = status(srv, admin).await;
        if done(&seen) {
            return seen;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pass never got there: {}",
            json!(seen)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The offer of `plan`.
///
/// # Panics
/// Panics when it is not offered.
fn offer<'a>(seen: &'a SubscriptionStatus, plan: &str) -> &'a SubscriptionOffer {
    seen.offers
        .iter()
        .find(|offer| offer.plan.name == plan)
        .expect("the plan is offered")
}

/// Most bytes the test's own requests add to what it seeds.
const OWN_TRAFFIC: u64 = 1 << 20;

/// Whether `bytes` is `expected` but for the test's own requests.
fn about(bytes: u64, expected: u64) -> bool {
    bytes.abs_diff(expected) < OWN_TRAFFIC
}

/// `amount` as an invoice bills it, which rounds away the test's own requests.
///
/// # Panics
/// Panics when the currency does not parse.
fn billed(amount: &Decimal) -> String {
    let currency = CurrencyCode::new("USD").expect("a currency");
    GatewayCost::from_decimal(amount)
        .to_invoice_decimal(&currency)
        .as_str()
        .to_owned()
}

/// Whether the cycle's measurement has caught up with `expected` seeded bytes.
fn accepted(seen: &SubscriptionStatus, expected: u64) -> bool {
    let usage = seen.term.as_ref().and_then(|term| term.usage.as_ref());
    usage.is_some_and(|usage| about(usage.accepted_bytes, expected))
}

/// Halfway through an Individual cycle with $5 of excess, moving to Team costs
/// $17 and adds 37.5 GiB: the $5 stays, 2 GiB more comes out of the new
/// allowance, and the cycle keeps its dates. The quote, the workspace's running
/// total and the operator's view agree. A second upgrade is priced from the
/// first. A quote from another time is refused, and the workspace's own tighter
/// limit survives both.
///
/// # Panics
/// Panics when an amount, allowance, date or limit differs.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_adds_to_the_running_cycle_and_keeps_earlier_charges() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "upgrade-admin", &["admin"]).await;
    let own = json!({ "expected_revision": policy(&srv, &admin).await["revision"],
                      "resources": { "member_limit": 3 } });
    let own_uri = format!("{POLICY}/resources");
    let (code_, body) = tenant(&srv, &admin, Method::PUT, &own_uri, Some(own)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");

    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let term = bought.term.expect("the paid term");
    let half = (term.ends_at - term.starts_at) / 2;
    let quoted_at = Utc::now().trunc_subsecs(6);
    age(&srv, term.starts_at + half - quoted_at).await;
    accept(&srv, quoted_at - TimeDelta::days(1), 1, 30 * GIB).await;
    let quoted = reconciled(&srv, &admin, |seen| accepted(seen, 30 * GIB)).await;
    let before = quoted.term.clone().expect("the term");
    let usage = before.usage.as_ref().expect("measured");
    assert_eq!(
        (
            billed(&usage.excess_amount).as_str(),
            billed(&usage.total_amount).as_str()
        ),
        ("5", "20")
    );
    let team = offer(&quoted, "team");
    assert_eq!(team.change, SubscriptionChange::Upgrade);
    assert_eq!(team.amount_due.as_str(), "17");
    assert_eq!(team.limits.member_limit, Some(3));

    for minutes in [-16, 5] {
        let mut old = quote(&quoted, "team");
        old["quoted_at"] = json!(Utc::now() + TimeDelta::minutes(minutes));
        let (code_, body) = start(&srv, &admin, &old).await;
        assert_eq!(code_, StatusCode::CONFLICT, "{minutes} minutes: {body}");
    }
    // Quoted exactly halfway, so the allowance is exact too.
    let mut request = quote(&quoted, "team");
    request["quoted_at"] = json!(quoted_at);
    let operation = started(start(&srv, &admin, &request).await);
    assert_eq!(
        settled_terms(&status(&srv, &admin).await)[1],
        settled_terms(&quoted)[1],
        "an unpaid upgrade grants nothing"
    );
    simulator.set_now(Utc::now().trunc_subsecs(6));
    pay(&srv, &simulator, operation).await;
    accept(&srv, Utc::now(), 1, 2 * GIB).await;
    let seen = reconciled(&srv, &admin, |seen| accepted(seen, 32 * GIB)).await;
    let term = seen.term.clone().expect("the term");
    assert_eq!(term.plan.name, "team");
    assert_eq!(
        (term.starts_at, term.ends_at),
        (before.starts_at, before.ends_at)
    );
    assert_eq!(term.included_bytes, 25 * GIB + 75 * GIB / 2);
    assert_eq!(
        term.base_tax, None,
        "no tax was calculated, which is not $0"
    );
    let usage = term.usage.as_ref().expect("measured");
    assert!(about(usage.remaining_bytes, 71 * GIB / 2), "{usage:?}");
    assert_eq!(
        (
            billed(&usage.excess_amount).as_str(),
            billed(&usage.total_amount).as_str()
        ),
        ("5", "37")
    );

    let session = operator(&srv).await;
    let resources = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let (code_, body) = platform(&srv, &session, Method::GET, &resources, None).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    assert_eq!(body["subscription"], json!(term), "one calculation");

    let growth = offer(&seen, "growth");
    assert_eq!(growth.amount_due.as_str(), "100", "half of $249 less $49");
    let again = started(change(&srv, &admin, &seen, "growth").await);
    simulator.set_now(Utc::now().trunc_subsecs(6));
    pay(&srv, &simulator, again).await;
    let seen = reconciled(&srv, &admin, |seen| accepted(seen, 32 * GIB)).await;
    let usage = seen.term.and_then(|term| term.usage).expect("measured");
    assert_eq!(billed(&usage.total_amount), "137");
    let charged: Vec<_> = simulator.charges().into_iter().map(|c| c.amount).collect();
    assert_eq!(charged, ["15", "17", "100"]);
    assert_eq!(
        policy(&srv, &admin).await["document"]["spec"]["resources"]["member_limit"],
        3
    );
}

/// An ended cycle renews at once with a full allowance. For a day, usage it
/// accepted but reports late still counts there and takes nothing from the new
/// allowance; then one invoice bills 100 excess deliveries of 6 MiB together
/// as $0.59 and never changes. Usage found later is noticed, an overcharge is
/// credited, each once, and the actual tax is shown.
///
/// # Panics
/// Panics when usage lands in the wrong cycle or anything is billed twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_cycle_is_billed_once_in_its_own_period() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "invoice-admin", &["admin"]).await;
    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let ends = bought.term.expect("the paid term").ends_at;
    let closed = Utc::now().trunc_subsecs(6) - TimeDelta::hours(23);
    age(&srv, ends - closed).await;
    accept(&srv, closed - TimeDelta::days(3), 1, 25 * GIB).await;
    accept(&srv, closed - TimeDelta::days(2), 99, 6 << 20).await;
    let renewed = reconciled(&srv, &admin, |seen| {
        seen.term
            .as_ref()
            .is_some_and(|term| term.starts_at == closed)
            && accepted(seen, 0)
    })
    .await;
    assert_eq!(renewed.invoice, None, "late usage can still arrive");

    // The last delivery reports only now.
    accept(&srv, closed - TimeDelta::hours(3), 1, 6 << 20).await;
    simulator.set_tax(Some("1.25"));
    let shift = TimeDelta::hours(2);
    age(&srv, shift).await;
    let billed = reconciled(&srv, &admin, |seen| {
        seen.invoice.as_ref().is_some_and(|i| i.receipt.is_some())
    })
    .await;
    let fresh = billed.term.as_ref().expect("the new term");
    let usage = fresh.usage.as_ref().expect("measured");
    assert_eq!(fresh.base_amount.as_str(), "15");
    assert!(
        about(usage.remaining_bytes, 25 * GIB),
        "the new allowance is whole: {usage:?}"
    );
    let invoice = billed.invoice.clone().expect("issued");
    let lines: Vec<_> = invoice
        .lines
        .iter()
        .map(|line| (line.kind, line.amount.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (InvoiceLineKind::Renewal, "15"),
            (InvoiceLineKind::Excess, "0.59")
        ]
    );
    assert_eq!(invoice.subtotal.as_str(), "15.59");
    let receipt = invoice.receipt.as_ref().expect("collected");
    assert_eq!(receipt.tax.as_ref().map(Decimal::as_str), Some("1.25"));

    accept(&srv, closed - shift - TimeDelta::hours(1), 1, GIB).await;
    let short = reconciled(&srv, &admin, |seen| seen.undercharge.is_some()).await;
    let noticed = short.undercharge.clone().expect("noticed");
    assert_eq!(noticed.amount.as_str(), "1");
    let again = reconciled(&srv, &admin, |_| true).await;
    assert_eq!(again.undercharge, Some(noticed), "noticed once");
    assert_eq!(again.invoice, Some(invoice), "the invoice is preserved");
    assert_eq!(simulator.documents().len(), 1);

    // The invoice had billed $2 of excess that the counts do not support.
    operator_sql(
        &srv,
        sqlx::query(
            "UPDATE wyrd.subscription_cycles
                SET invoice = jsonb_set(invoice, '{lines,1,amount}', '\"3.59\"')
              WHERE data_tenant_id = $1 AND invoice IS NOT NULL",
        )
        .bind(srv.data_tenant_id().as_uuid()),
    )
    .await;
    let credited =
        |seen: &SubscriptionStatus| seen.credits.iter().any(|credit| credit.receipt.is_some());
    reconciled(&srv, &admin, credited).await;
    let seen = reconciled(&srv, &admin, credited).await;
    assert_eq!(seen.undercharge, None);
    let credits: Vec<_> = simulator
        .documents()
        .into_iter()
        .filter_map(|document| match document {
            BillingDocument::Credit(credit) => Some(credit.amount.as_str().to_owned()),
            BillingDocument::Invoice(_) => None,
        })
        .collect();
    assert_eq!(credits, ["2"], "credited once, for the difference");
    assert_eq!(simulator.documents().len(), 2);
}

/// A cheaper plan waits for renewal, asks the authority nothing, blocks another
/// change and can be undone. Cancelling warns about shorter retention, keeps
/// the paid terms to the end of the cycle, then holds the workspace to Free:
/// with more members than Free allows, new ingest is refused by name while
/// reads work, until an operator's own limit lifts it.
///
/// # Panics
/// Panics when the change applies early, is lost, or the restriction differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_lower_plan_waits_for_renewal_and_can_be_undone() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "cancel-admin", &["admin"]).await;
    let _member = user(&srv, "cancel-member", &["viewer"]).await;
    let paid = subscribe(&srv, &simulator, &admin, "team").await;
    let asked = simulator.requests();
    let term = paid.term.clone().expect("the paid term");
    let lower = offer(&paid, "individual");
    assert_eq!(lower.change, SubscriptionChange::Downgrade);
    assert_eq!(
        (lower.amount_due.as_str(), lower.effective_at),
        ("0", Some(term.ends_at))
    );
    assert_eq!(lower.limits.member_limit, Some(1));
    assert_eq!(lower.shorter_retention, None, "both keep 30 days");

    let request = quote(&paid, "individual");
    for _ in 0..2 {
        let (code_, body) = start(&srv, &admin, &request).await;
        assert_eq!(
            (code_, &body["checkout"]),
            (StatusCode::CREATED, &Value::Null)
        );
    }
    let waiting = status(&srv, &admin).await;
    let scheduled = waiting
        .term
        .as_ref()
        .and_then(|term| term.scheduled.as_ref());
    assert_eq!(scheduled.map(|s| s.plan.name.as_str()), Some("individual"));
    assert!(waiting.offers.is_empty());
    let (code_, body) = change(&srv, &admin, &waiting, "growth").await;
    assert_eq!(code_, StatusCode::CONFLICT, "{body}");
    for expected in [StatusCode::NO_CONTENT, StatusCode::CONFLICT] {
        let request = Request::delete(SCHEDULED)
            .body(Body::empty())
            .expect("request builds");
        let answer = srv
            .oneshot_authenticated(&admin, request)
            .await
            .expect("route responds");
        assert_eq!(answer.status(), expected);
    }
    let undone = status(&srv, &admin).await;
    assert_eq!(
        settled_terms(&undone)[1],
        settled_terms(&paid)[1],
        "the term is as it was"
    );

    let free = offer(&undone, "free");
    assert_eq!(free.change, SubscriptionChange::Cancel);
    assert_eq!(
        free.shorter_retention,
        free.plan.resources.default_retention
    );
    let mut unread = quote(&undone, "free");
    unread["acknowledge_shorter_retention"] = json!(false);
    assert_eq!(
        start(&srv, &admin, &unread).await.0,
        StatusCode::BAD_REQUEST
    );
    let (code_, body) = change(&srv, &admin, &undone, "free").await;
    assert_eq!(code_, StatusCode::CREATED, "{body}");
    let catalog = fixture_catalog();
    let team = catalog.plan("team").expect("Team is sold");
    assert_eq!(plan_defaults(&srv).await, team.resources, "paid to the end");
    assert_eq!(simulator.requests(), asked, "nothing to pay, nothing asked");

    age(
        &srv,
        term.ends_at - Utc::now().trunc_subsecs(6) + TimeDelta::hours(25),
    )
    .await;
    let ended = reconciled(&srv, &admin, |seen| seen.invoice.is_some()).await;
    assert_eq!(
        ended.term.as_ref().map(|term| term.plan.name.as_str()),
        Some("free")
    );
    assert_eq!(plan_defaults(&srv).await, catalog.free.resources);
    assert_eq!(
        simulator.documents(),
        [],
        "nothing is owed, nothing is sent"
    );
    assert_eq!(offer(&ended, "team").change, SubscriptionChange::Start);

    let ingest = || async {
        let (status, body) = export(&srv, &admin).await;
        (status, code(&body).to_owned())
    };
    let refused = (
        StatusCode::CONFLICT,
        "WYRD_AUTH_409_MEMBER_LIMIT_REACHED".to_owned(),
    );
    assert_eq!(within_propagation(&refused, ingest).await, refused);
    let current = policy(&srv, &admin).await;
    let session = operator(&srv).await;
    let uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let raise = json!({ "expected_revision": current["revision"],
                        "resources": { "member_limit": 5 } });
    let (code_, body) = platform(&srv, &session, Method::PUT, &uri, Some(raise)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    let admitted = (StatusCode::OK, String::new());
    assert_eq!(within_propagation(&admitted, ingest).await, admitted);
}
