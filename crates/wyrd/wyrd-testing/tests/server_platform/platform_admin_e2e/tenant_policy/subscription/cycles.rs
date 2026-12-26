//! What happens to a subscription after its first payment: an upgrade inside a
//! cycle, the renewal, the closed cycle's one invoice and its corrections, and
//! a change that waits for renewal.
//!
//! Payments are confirmed through the real route and the simulator; [`age`]
//! then moves the stored cycles into the past, so a test reaches an anniversary
//! without waiting for one.

use chrono::{SubsecRound as _, TimeDelta};
use wyrd_gateway::GatewayCost;
use wyrd_server_http::middleware::seat_limit::STILL_AVAILABLE;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::CurrencyCode;
use wyrd_spec::subscription::{
    BillingReceipt, InvoiceLineKind, SubscriptionChange, SubscriptionOffer,
};
use wyrd_testing::billing::{BillingDocument, BillingLedger};

use super::*;

/// One GiB in bytes.
pub(super) const GIB: u64 = 1 << 30;
/// The fixture workspace's scheduled change.
const SCHEDULED: &str = "/v1/tenants/test-tenant-1/tenant/subscription/scheduled";

/// Buys `plan` for the workspace, paid two weeks ago, with usage recorded since
/// before then.
///
/// # Panics
/// Panics when the purchase is refused.
pub(crate) async fn subscribe(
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
pub(super) async fn change(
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
pub(crate) async fn pay(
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

/// Moves every cycle of the workspace, with any shortfall notice and unpaid
/// renewal on it, and the instants of every quote `by` into the past.
///
/// # Panics
/// Panics when the cycles cannot be rewritten.
pub(super) async fn age(srv: &WyrdTestServer, by: TimeDelta) {
    operator_sql(
        srv,
        sqlx::query(
            "UPDATE wyrd.subscription_cycles c
                SET starts_at = starts_at - d.by, ends_at = ends_at - d.by,
                    anchor_at = ends_at - d.by,
                    undercharge = undercharge || jsonb_build_object('noticed_at',
                        (undercharge->>'noticed_at')::timestamptz - d.by),
                    delinquency = delinquency || jsonb_build_object('due_at',
                        (delinquency->>'due_at')::timestamptz - d.by),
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
    // Nothing may rewrite a reserved quote, so only this transaction, which
    // moves its clock, runs without the trigger that refuses it.
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    let mut tx = pool.begin().await.expect("transaction opens");
    sqlx::query("SET LOCAL session_replication_role = 'replica'")
        .execute(&mut *tx)
        .await
        .expect("triggers pause");
    sqlx::query(
        "UPDATE wyrd.subscription_operations
            SET quote = quote || jsonb_build_object(
                    'quoted_at', (quote->>'quoted_at')::timestamptz - d.by,
                    'expires_at', (quote->>'expires_at')::timestamptz - d.by)
           FROM (SELECT $2::bigint * interval '1 microsecond' AS by) d
          WHERE data_tenant_id = $1 AND quote IS NOT NULL",
    )
    .bind(srv.data_tenant_id().as_uuid())
    .bind(by.num_microseconds().expect("a short interval"))
    .execute(&mut *tx)
    .await
    .expect("quotes move");
    tx.commit().await.expect("commits");
}

/// Records `deliveries` of `bytes` each accepted at `at` with the billing meter,
/// as Scribe does.
///
/// # Panics
/// Panics when the meter refuses them.
pub(super) async fn accept(srv: &WyrdTestServer, at: DateTime<Utc>, deliveries: u32, bytes: u64) {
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
pub(crate) async fn reconciled(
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
pub(super) fn offer<'a>(seen: &'a SubscriptionStatus, plan: &str) -> &'a SubscriptionOffer {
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
pub(super) fn accepted(seen: &SubscriptionStatus, expected: u64) -> bool {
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
    let starts = quoted_at + TimeDelta::minutes(15);
    age(&srv, term.starts_at + half - starts).await;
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
    // Starting exactly halfway, so the allowance is exact too.
    let mut request = quote(&quoted, "team");
    request["quoted_at"] = json!(quoted_at);
    let operation = started(start(&srv, &admin, &request).await);
    assert_eq!(
        settled_terms(&status(&srv, &admin).await)[1],
        settled_terms(&quoted)[1],
        "an unpaid upgrade grants nothing"
    );
    simulator.set_now(Utc::now().trunc_subsecs(6));
    simulator.set_tax(Some("8"));
    pay(&srv, &simulator, operation).await;
    accept(&srv, starts, 1, 2 * GIB).await;
    let seen = reconciled(&srv, &admin, |seen| accepted(seen, 32 * GIB)).await;
    let term = seen.term.clone().expect("the term");
    assert_eq!(term.plan.name, "team");
    assert_eq!(
        (term.starts_at, term.ends_at),
        (before.starts_at, before.ends_at)
    );
    assert_eq!(term.included_bytes, 25 * GIB + 75 * GIB / 2);
    let checkout = term.checkout.as_ref().expect("paid at checkout");
    assert_eq!(
        (
            checkout.amount.as_str(),
            checkout.tax.as_ref().map(Decimal::as_str),
            checkout.total.as_ref().map(Decimal::as_str)
        ),
        ("32", None, None),
        "the first payment's tax is unknown, so the sum is too"
    );
    assert_eq!(term.paid_amount.as_str(), "32");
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

/// An ended cycle renews at once with a full allowance, and nothing calls the
/// new period paid before its invoice is. For a day, usage the closed cycle
/// accepted but reports late still counts there and takes nothing from the new
/// allowance; then one invoice bills 100 excess deliveries of 6 MiB together as
/// $0.59 and never changes. A shortfall found later is noticed days before the
/// next invoice adds it, and the one after that does not carry it again. Tax
/// and total are the authority's: taxable, exempt, then not calculated.
///
/// # Panics
/// Panics when usage lands in the wrong cycle, anything is billed twice or
/// unnoticed, or an amount is shown that the authority did not confirm.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_cycle_is_billed_once_in_its_own_period() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "invoice-admin", &["admin"]).await;
    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let ends = bought.term.expect("the paid term").ends_at;
    let closed = Utc::now().trunc_subsecs(6) - TimeDelta::hours(23);
    // Early enough to stay in this cycle when later ones end too.
    let used = closed - TimeDelta::days(10);
    age(&srv, ends - closed).await;
    accept(&srv, used, 1, 25 * GIB).await;
    accept(&srv, used + TimeDelta::hours(1), 99, 6 << 20).await;
    let renewed = reconciled(&srv, &admin, |seen| {
        seen.term
            .as_ref()
            .is_some_and(|term| term.starts_at == closed)
            && accepted(seen, 0)
    })
    .await;
    assert_eq!(renewed.invoice, None, "late usage can still arrive");
    let paid = |seen: &SubscriptionStatus| {
        let term = seen.term.as_ref().expect("the term");
        (
            term.base_amount.as_str().to_owned(),
            term.paid_amount.as_str().to_owned(),
        )
    };
    let owed = ("15".to_owned(), "0".to_owned());
    assert_eq!(paid(&renewed), owed, "accrued, not paid");

    // The last delivery reports only now.
    accept(&srv, used + TimeDelta::hours(2), 1, 6 << 20).await;
    simulator.set_tax(Some("8"));
    simulator.set_outage(true);
    age(&srv, TimeDelta::hours(2)).await;
    let issued = reconciled(&srv, &admin, |seen| seen.invoice.is_some()).await;
    let invoice = issued.invoice.clone().expect("issued");
    assert_eq!(invoice.receipt, None, "the authority has not answered");
    assert_eq!(paid(&issued), owed, "invoiced, not paid");
    simulator.collect_later();
    simulator.set_outage(false);
    let sent = reconciled(&srv, &admin, |seen| receipt(seen).is_some()).await;
    assert_eq!(receipt(&sent).and_then(|r| r.paid_at), None);
    assert_eq!(paid(&sent), owed, "accepted, not paid");
    simulator.collect();
    let billed = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some_and(|r| r.paid_at.is_some())
    })
    .await;
    assert_eq!(paid(&billed), ("15".to_owned(), "15".to_owned()));
    let fresh = billed.term.as_ref().expect("the new term");
    let usage = fresh.usage.as_ref().expect("measured");
    assert!(
        about(usage.remaining_bytes, 25 * GIB),
        "the new allowance is whole: {usage:?}"
    );
    assert_eq!(
        lines(&billed),
        [
            (InvoiceLineKind::Renewal, "15".to_owned()),
            (InvoiceLineKind::Excess, "0.59".to_owned())
        ]
    );
    assert_eq!(invoice.subtotal.as_str(), "15.59");
    assert_eq!(taxed(receipt(&billed)), (Some("1.25"), Some("16.84")));

    accept(&srv, used + TimeDelta::hours(3), 1, GIB).await;
    let short = reconciled(&srv, &admin, |seen| seen.undercharge.is_some()).await;
    let noticed = short.undercharge.clone().expect("noticed");
    assert_eq!(noticed.amount.as_str(), "1");
    let again = reconciled(&srv, &admin, |_| true).await;
    assert_eq!(again.undercharge, Some(noticed), "noticed once");
    assert_eq!(lines(&again), lines(&billed), "the invoice is preserved");
    assert_eq!(simulator.documents().len(), 1);

    let first = invoice.invoice_id;
    simulator.set_tax(Some("0"));
    end_period(&srv).await;
    let next = |seen: &SubscriptionStatus, last: Uuid| {
        receipt(seen).is_some() && seen.invoice.as_ref().is_some_and(|i| i.invoice_id != last)
    };
    let second = reconciled(&srv, &admin, |seen| next(seen, first)).await;
    assert_eq!(
        lines(&second),
        [
            (InvoiceLineKind::Renewal, "15".to_owned()),
            (InvoiceLineKind::PriorPeriod, "1".to_owned())
        ]
    );
    assert_eq!(taxed(receipt(&second)), (Some("0"), Some("16")));
    let notice: DateTime<Utc> = sqlx::query_scalar(
        "SELECT (undercharge->>'noticed_at')::timestamptz FROM wyrd.subscription_cycles
          WHERE data_tenant_id = $1 AND undercharge IS NOT NULL",
    )
    .bind(srv.data_tenant_id().as_uuid())
    .fetch_one(&srv.pg_fixture().superuser_pool().expect("superuser pool"))
    .await
    .expect("the notice is kept");
    let second = second.invoice.expect("issued");
    assert!(second.issued_at - notice >= TimeDelta::hours(24));

    simulator.set_tax(None);
    end_period(&srv).await;
    let third = reconciled(&srv, &admin, |seen| next(seen, second.invoice_id)).await;
    assert_eq!(
        lines(&third),
        [(InvoiceLineKind::Renewal, "15".to_owned())],
        "a shortfall is added once"
    );
    assert_eq!(taxed(receipt(&third)), (None, None), "never a guessed zero");
    assert_eq!(simulator.documents().len(), 3);
}

/// What the authority said of the latest invoice.
pub(super) fn receipt(seen: &SubscriptionStatus) -> Option<&BillingReceipt> {
    seen.invoice.as_ref()?.receipt.as_ref()
}

/// The tax and total of `receipt`, as far as the authority calculated them.
fn taxed(receipt: Option<&BillingReceipt>) -> (Option<&str>, Option<&str>) {
    (
        receipt.and_then(|r| r.tax.as_ref()).map(Decimal::as_str),
        receipt.and_then(|r| r.total.as_ref()).map(Decimal::as_str),
    )
}

/// The latest invoice's lines.
fn lines(seen: &SubscriptionStatus) -> Vec<(InvoiceLineKind, String)> {
    seen.invoice
        .iter()
        .flat_map(|invoice| &invoice.lines)
        .map(|line| (line.kind, line.amount.as_str().to_owned()))
        .collect()
}

/// Leaves the fixture workspace on a renewed Individual plan, administered with
/// `admin`: last period's $15.59 invoice is paid with 8% tax and a $1 shortfall
/// is noticed. The authority keeps calculating that tax, on the host's clock.
///
/// # Panics
/// Panics when a payment or a billing pass fails.
pub(crate) async fn billed_workspace(
    srv: &WyrdTestServer,
    simulator: &BillingSimulator,
    admin: &str,
) {
    simulator.set_tax(Some("8"));
    let bought = subscribe(srv, simulator, admin, "individual").await;
    simulator.set_now(None);
    let ends = bought.term.expect("the paid term").ends_at;
    let closed = Utc::now().trunc_subsecs(6) - TimeDelta::hours(25);
    let used = closed - TimeDelta::days(10);
    accept(srv, used, 1, 25 * GIB).await;
    accept(srv, used + TimeDelta::hours(1), 100, 6 << 20).await;
    age(srv, ends - closed).await;
    reconciled(srv, admin, |seen| {
        receipt(seen).is_some_and(|receipt| receipt.paid_at.is_some())
    })
    .await;
    accept(srv, used + TimeDelta::hours(2), 1, GIB).await;
    reconciled(srv, admin, |seen| seen.undercharge.is_some()).await;
}

/// Ends the running cycle after three days, more than a day ago, so its
/// invoice is due while usage of the cycles before it still falls in them.
///
/// # Panics
/// Panics when the cycles cannot be rewritten.
async fn end_period(srv: &WyrdTestServer) {
    let length = TimeDelta::days(3);
    operator_sql(
        srv,
        sqlx::query(
            "UPDATE wyrd.subscription_cycles
                SET ends_at = starts_at + $2::bigint * interval '1 microsecond'
              WHERE data_tenant_id = $1 AND ends_at > statement_timestamp()",
        )
        .bind(srv.data_tenant_id().as_uuid())
        .bind(length.num_microseconds().expect("a short interval")),
    )
    .await;
    // Past the length, so no moved period starts where another still does.
    age(srv, length + TimeDelta::hours(1)).await;
}

/// Backdating an upgrade's quote and paying it late erases no excess. Halfway
/// through a cycle with $5 of excess, a request claims a quote ten minutes
/// old, and 2 GiB more is accepted before the payment. All $7 stays: the $17 and
/// the 37.5 GiB both count from the quote's deadline, which the payment precedes,
/// and only what is accepted from then on uses the new allowance.
///
/// # Panics
/// Panics when the upgrade covers earlier usage, or its price, grant and start
/// use different instants.
#[tokio::test(flavor = "multi_thread")]
async fn a_backdated_quote_paid_late_keeps_the_excess_before_it_starts() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "delay-admin", &["admin"]).await;
    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let term = bought.term.expect("the paid term");
    let half = (term.ends_at - term.starts_at) / 2;
    // The claimed quote runs out in five minutes, exactly halfway.
    let starts = Utc::now().trunc_subsecs(6) + TimeDelta::minutes(5);
    age(&srv, term.starts_at + half - starts).await;
    accept(&srv, starts - TimeDelta::days(1), 1, 30 * GIB).await;
    let mut request = quote(&status(&srv, &admin).await, "team");
    request["quoted_at"] = json!(starts - TimeDelta::minutes(15));
    let operation = started(start(&srv, &admin, &request).await);

    accept(&srv, Utc::now(), 1, 2 * GIB).await;
    simulator.set_now(Utc::now().trunc_subsecs(6));
    pay(&srv, &simulator, operation).await;
    accept(&srv, starts, 1, GIB).await;

    let charges = simulator.charges();
    assert_eq!(charges.last().expect("paid").amount, "17");
    let seen = reconciled(&srv, &admin, |seen| accepted(seen, 33 * GIB)).await;
    let term = seen.term.expect("the term");
    assert_eq!(term.included_bytes, 25 * GIB + 75 * GIB / 2);
    let usage = term.usage.expect("measured");
    assert_eq!(billed(&usage.excess_amount), "7");
    assert!(about(usage.remaining_bytes, 73 * GIB / 2), "{usage:?}");
}

/// An upgrade the authority took a payment for after its deadline is refused,
/// because it would cover usage from before that payment: the workspace keeps
/// its terms, and the change waits for the authority to correct its record.
///
/// # Panics
/// Panics when the late payment is applied.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_paid_after_its_deadline_is_never_applied() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "late-payer", &["admin"]).await;
    let quoted = subscribe(&srv, &simulator, &admin, "individual").await;
    let operation = started(change(&srv, &admin, &quoted, "team").await);
    let before = status(&srv, &admin).await;
    let pending = before.pending.as_ref().expect("reserved");
    let deadline = pending.quote.expires_at.expect("an upgrade expires");

    simulator.set_now(deadline + TimeDelta::seconds(1));
    simulator.confirm(operation);
    let base = srv.base_url().expect("bound");
    let answered = simulator.notify(base, operation).await.expect("answers");
    assert_eq!(answered, StatusCode::SERVICE_UNAVAILABLE);
    let after = status(&srv, &admin).await;
    assert_eq!((after.term, after.pending), (before.term, before.pending));
}

/// An upgrade's price holds only as long as its quote. Left unpaid past that, it
/// can never be paid: the page takes nothing, the authority refuses the
/// operation, and the workspace, still on its plan, must accept a new quote,
/// which costs and grants less because less of the cycle remains.
///
/// # Panics
/// Panics when the old price is still charged or granted, or no new quote can
/// be accepted.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_upgrade_quote_needs_a_new_one() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "expiry-admin", &["admin"]).await;
    let quoted = subscribe(&srv, &simulator, &admin, "individual").await;
    let (code_, body) = change(&srv, &admin, &quoted, "team").await;
    let page = body["checkout"]["url"].as_str().expect("a page").to_owned();
    let expired = started((code_, body));
    let charged = simulator.charges();

    let pending = status(&srv, &admin).await.pending.expect("reserved");
    let expires_at = pending.quote.expires_at.expect("an upgrade expires");
    assert_eq!(
        expires_at - pending.quote.quoted_at,
        TimeDelta::minutes(15),
        "no longer than the quote itself"
    );
    simulator.set_now(expires_at);
    let paid = reqwest::Client::new()
        .post(format!("{page}/settle"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("outcome=confirm")
        .send()
        .await
        .expect("the page answers");
    assert_eq!(paid.status().as_u16(), 410);
    let base = srv.base_url().expect("bound");
    let notified = simulator.notify(base, expired).await.expect("answers");
    assert_eq!(notified, StatusCode::NO_CONTENT);
    assert_eq!(simulator.charges(), charged, "nothing was charged");
    let seen = status(&srv, &admin).await;
    assert_eq!(seen.pending, None, "nothing blocks a new quote");
    assert_eq!(
        seen.term.as_ref().expect("the term").plan.name,
        "individual"
    );

    age(&srv, TimeDelta::days(3)).await;
    simulator.set_now(Utc::now().trunc_subsecs(6));
    let requoted = status(&srv, &admin).await;
    let renewed = offer(&requoted, "team");
    let (before, after) = (offer(&quoted, "team"), renewed);
    assert!(after.added_bytes < before.added_bytes);
    let operation = started(change(&srv, &admin, &requoted, "team").await);
    assert_ne!(operation, expired);
    pay(&srv, &simulator, operation).await;
    let charges = simulator.charges();
    assert_eq!(charges.len(), charged.len() + 1);
    assert_eq!(charges[charged.len()].amount, after.amount_due.as_str());
    let term = status(&srv, &admin).await.term.expect("the term");
    assert_eq!(term.included_bytes, 25 * GIB + after.added_bytes);
}

/// An upgrade paid inside a cycle but confirmed only after that cycle was
/// invoiced leaves its $36 of excess inside the allowance and makes the next
/// month cost $49, not $15. The $36 is credited once and in full, whatever the
/// renewal is short of: refunded when the invoice was paid, and taken off what
/// is owed when it was not, so a later collection takes the net amount. The $34
/// is noticed for the next invoice instead.
///
/// # Panics
/// Panics when a credit is missing, repeated or of another amount, or money
/// moves twice.
#[tokio::test(flavor = "multi_thread")]
async fn an_overcharge_is_credited_once_whether_or_not_the_invoice_was_paid() {
    let (paid, unpaid) = tokio::join!(late_upgrade(false), late_upgrade(true));
    let ledger = |collected: &str, refunded: &str, outstanding: &str| BillingLedger {
        collected: collected.to_owned(),
        refunded: refunded.to_owned(),
        outstanding: outstanding.to_owned(),
    };
    let (_paid_srv, _, simulator, seen) = paid;
    assert!(
        seen.credits[0]
            .receipt
            .as_ref()
            .is_some_and(|r| r.paid_at.is_some())
    );
    assert_eq!(simulator.ledger(), ledger("56.1", "39.6", "0"));

    let (srv, admin, simulator, seen) = unpaid;
    assert!(
        seen.credits[0]
            .receipt
            .as_ref()
            .is_some_and(|r| r.paid_at.is_none())
    );
    assert_eq!(receipt(&seen).and_then(|r| r.paid_at), None);
    assert_eq!(simulator.ledger(), ledger("0", "0", "16.5"));
    simulator.collect();
    let seen = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some_and(|r| r.paid_at.is_some())
    })
    .await;
    assert_eq!(seen.credits.len(), 1);
    assert_eq!(simulator.ledger(), ledger("16.5", "0", "0"));
}

/// Runs one workspace up to the credit
/// [`an_overcharge_is_credited_once_whether_or_not_the_invoice_was_paid`]
/// checks, with its invoice left unpaid when `collects_later`. Returns the
/// server, its administrator, the authority and the final status.
///
/// # Panics
/// Panics when the first invoice or the credit differs, or either is repeated.
async fn late_upgrade(
    collects_later: bool,
) -> (WyrdTestServer, String, BillingSimulator, SubscriptionStatus) {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "late-admin", &["admin"]).await;
    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let term = bought.term.expect("the paid term");
    let now = Utc::now().trunc_subsecs(6);
    age(
        &srv,
        term.starts_at + (term.ends_at - term.starts_at) / 2 - now,
    )
    .await;
    let quoted = status(&srv, &admin).await;
    let left = quoted.term.as_ref().expect("the term").ends_at - now;
    let upgrade = started(change(&srv, &admin, &quoted, "team").await);

    // The payment and all usage fall in the cycle, which then ends unheard.
    let shift = left + TimeDelta::hours(25);
    let paid_at = Utc::now().trunc_subsecs(6) - shift;
    simulator.set_outage(true);
    simulator.set_tax(Some("10"));
    simulator.set_now(paid_at);
    simulator.confirm(upgrade);
    simulator.set_now(Utc::now().trunc_subsecs(6));
    accept(&srv, paid_at - TimeDelta::days(1), 1, 25 * GIB).await;
    accept(&srv, paid_at + TimeDelta::days(1), 1, 36 * GIB).await;
    age(&srv, shift).await;
    let billed = reconciled(&srv, &admin, |seen| seen.invoice.is_some()).await;
    assert_eq!(
        lines(&billed),
        [
            (InvoiceLineKind::Renewal, "15".to_owned()),
            (InvoiceLineKind::Excess, "36".to_owned())
        ]
    );
    assert_eq!(receipt(&billed), None);

    if collects_later {
        simulator.collect_later();
    }
    simulator.set_outage(false);
    let credited =
        |seen: &SubscriptionStatus| seen.credits.iter().any(|credit| credit.receipt.is_some());
    reconciled(&srv, &admin, credited).await;
    let seen = reconciled(&srv, &admin, credited).await;
    assert_eq!(seen.term.as_ref().expect("the term").plan.name, "team");
    let short = seen.undercharge.as_ref().map(|short| short.amount.as_str());
    assert_eq!(short, Some("34"), "the renewal's own shortfall");
    let amounts: Vec<_> = seen.credits.iter().map(|c| c.amount.as_str()).collect();
    assert_eq!(amounts, ["36"], "credited once, in full");
    let returned = seen.credits[0].receipt.as_ref();
    assert_eq!(taxed(returned), (Some("3.6"), Some("39.6")));
    assert_eq!(simulator.documents().len(), 2);
    (srv, admin, simulator, seen)
}

/// An upgrade paid inside a cycle is confirmed only after that cycle's $51
/// invoice was paid and its $1 shortfall went onto the next, unpaid one. None
/// of the excess is owed then, so $36 is refunded of the first invoice and the
/// $1 comes off the second, which is where each was charged.
///
/// # Panics
/// Panics when a credit reaches the other invoice, differs or is repeated.
#[tokio::test(flavor = "multi_thread")]
async fn a_reversed_shortfall_is_credited_to_the_invoice_that_added_it() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "reversal-admin", &["admin"]).await;
    let bought = subscribe(&srv, &simulator, &admin, "individual").await;
    let term = bought.term.expect("the paid term");
    let now = Utc::now().trunc_subsecs(6);
    let middle = term.starts_at + (term.ends_at - term.starts_at) / 2;
    age(&srv, middle - now).await;
    let quoted = status(&srv, &admin).await;
    let left = quoted.term.as_ref().expect("the term").ends_at - now;
    let upgrade = started(change(&srv, &admin, &quoted, "team").await);

    let shift = left + TimeDelta::hours(25);
    let paid_at = now - shift;
    accept(&srv, paid_at - TimeDelta::days(1), 1, 25 * GIB).await;
    accept(&srv, paid_at + TimeDelta::days(1), 1, 36 * GIB).await;
    age(&srv, shift).await;
    let first = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some_and(|receipt| receipt.paid_at.is_some())
    })
    .await;
    assert_eq!(
        lines(&first),
        [
            (InvoiceLineKind::Renewal, "15".to_owned()),
            (InvoiceLineKind::Excess, "36".to_owned())
        ]
    );
    accept(&srv, paid_at + TimeDelta::days(2), 1, GIB).await;
    reconciled(&srv, &admin, |seen| seen.undercharge.is_some()).await;

    let first = first.invoice.expect("issued").invoice_id;
    simulator.collect_later();
    end_period(&srv).await;
    let second = reconciled(&srv, &admin, |seen| {
        receipt(seen).is_some() && seen.invoice.as_ref().is_some_and(|i| i.invoice_id != first)
    })
    .await;
    assert_eq!(
        lines(&second),
        [
            (InvoiceLineKind::Renewal, "15".to_owned()),
            (InvoiceLineKind::PriorPeriod, "1".to_owned())
        ]
    );
    let second = second.invoice.expect("issued").invoice_id;

    let pending = status(&srv, &admin).await.pending.expect("reserved");
    simulator.set_now(pending.quote.quoted_at);
    simulator.confirm(upgrade);
    simulator.set_now(Utc::now().trunc_subsecs(6));
    let credited =
        |seen: &SubscriptionStatus| seen.credits.iter().any(|credit| credit.receipt.is_some());
    reconciled(&srv, &admin, credited).await;
    let seen = reconciled(&srv, &admin, credited).await;
    let shown: Vec<_> = seen
        .credits
        .iter()
        .map(|credit| (credit.amount.as_str(), credit.prior_period))
        .collect();
    assert_eq!(shown, [("1", true)], "shown with the invoice it reduces");
    let mut credits: Vec<_> = simulator
        .documents()
        .into_iter()
        .filter_map(|document| match document {
            BillingDocument::Credit(credit) => {
                Some((credit.invoice_id, credit.amount.as_str().to_owned()))
            }
            BillingDocument::Invoice(_) => None,
        })
        .collect();
    credits.sort();
    assert_eq!(
        credits,
        [(first, "36".to_owned()), (second, "1".to_owned())],
        "each invoice returns only what it charged"
    );
    assert_eq!(
        simulator.ledger(),
        BillingLedger {
            collected: "51".to_owned(),
            refunded: "36".to_owned(),
            outstanding: "15".to_owned(),
        }
    );
}

/// A cheaper plan waits for renewal, asks the authority nothing, blocks another
/// change and can be undone by any administrator who saw it, never once another
/// replaced it. Cancelling warns about shorter retention, keeps
/// the paid terms to the end of the cycle, then holds the workspace to Free:
/// with more members than Free allows, ingest and ordinary HTTP and MCP writes
/// are refused by name while reads, cleanup and plan and access administration
/// work, until an operator's own limit lifts it or members lose access.
///
/// # Panics
/// Panics when the change applies early, is lost, or the restriction differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_lower_plan_waits_for_renewal_and_can_be_undone() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let srv = selling(&simulator).await;
    let admin = user(&srv, "cancel-admin", &["admin"]).await;
    let second = user(&srv, "cancel-second", &["admin"]).await;
    let member = user(&srv, "cancel-member", &["viewer"]).await;
    let paid = subscribe(&srv, &simulator, &admin, "team").await;
    let connection = json!({ "provider": "http", "name": "kept", "origin": "https://kept.example.com",
        "auth": { "scheme": "header", "name": "X-Api-Key", "value": "kept-key" } });
    let uri = "/v1/tenants/test-tenant-1/operator-connections";
    let (code_, kept_connection) = tenant(&srv, &admin, Method::POST, uri, Some(connection)).await;
    assert_eq!(code_, StatusCode::CREATED, "{kept_connection}");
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
    let undo = async |jwt: &str, change: &Value| {
        let uri = format!("{SCHEDULED}/{}", change.as_str().expect("an id"));
        answered(&srv, jwt, Method::DELETE, &uri, None).await
    };
    // Both saw the first change. One undoes it and replaces it under the same
    // request id, so what the first still shows is no longer theirs to undo.
    let shown = |seen: SubscriptionStatus| {
        let change = seen.term.and_then(|term| term.scheduled);
        json!(change.expect("a scheduled change").schedule_id)
    };
    let seen = shown(waiting);
    assert_eq!(
        undo(&admin, &json!("latest")).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(undo(&second, &seen).await, StatusCode::NO_CONTENT);
    let mut replacement = quote(&status(&srv, &second).await, "individual");
    replacement["request_id"] = request["request_id"].clone();
    let (code_, body) = start(&srv, &second, &replacement).await;
    assert_eq!(code_, StatusCode::CREATED, "{body}");
    assert_eq!(undo(&admin, &seen).await, StatusCode::CONFLICT);
    let kept = shown(status(&srv, &admin).await);
    assert_ne!(kept, seen, "the replacement stays, under its own identity");
    assert_eq!(undo(&admin, &kept).await, StatusCode::NO_CONTENT);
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

    let connections = "/v1/tenants/test-tenant-1/operator-connections";
    let hook = |name: &str| {
        json!({ "provider": "http", "name": name, "origin": "https://hooks.example.com",
                "auth": { "scheme": "header", "name": "X-Api-Key", "value": "over-seat-key" } })
    };
    let refusal = |(status, body): (StatusCode, Value)| (status, code(&body).to_owned());
    let write = async |name: &str| {
        refusal(tenant(&srv, &admin, Method::POST, connections, Some(hook(name))).await)
    };
    assert_eq!(write("refused").await, refused);
    let destination = json!({ "name": "alerts", "channel": { "kind": "slack",
        "connection": "ops", "channel_id": "C1", "text": "failed" } });
    let destinations = "/v1/tenants/test-tenant-1/destinations";
    let answer = tenant(&srv, &admin, Method::POST, destinations, Some(destination)).await;
    assert_eq!(refusal(answer), refused);
    let answer = mcp(
        &srv,
        &admin,
        "wyrd.write",
        "operator_connections.create",
        json!({ "request": hook("refused") }),
    )
    .await;
    assert_eq!(answer["error"]["data"]["code"], refused.1, "{answer}");

    let answer = mcp(
        &srv,
        &admin,
        "wyrd.read",
        "operator_connections.list",
        json!({}),
    )
    .await;
    assert_eq!(answer["error"], Value::Null, "{answer}");
    let (code_, body) = tenant(&srv, &admin, Method::GET, connections, None).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    let query = Request::post("/v1/tenants/test-tenant-1/query")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.results" }).to_string(),
        ))
        .expect("request builds");
    let answer = srv
        .oneshot_authenticated(&admin, query)
        .await
        .expect("query responds");
    assert_eq!(answer.status(), StatusCode::OK, "a read with a body");
    let kept_uri = format!(
        "{connections}/{}",
        kept_connection["connection_id"].as_str().expect("an id")
    );
    let (code_, body) = tenant(&srv, &admin, Method::DELETE, &kept_uri, None).await;
    assert_eq!(code_, StatusCode::OK, "cleanup: {body}");
    let own =
        json!({ "expected_revision": policy(&srv, &admin).await["revision"], "resources": {} });
    let own_uri = format!("{POLICY}/resources");
    let (code_, body) = tenant(&srv, &admin, Method::PUT, &own_uri, Some(own)).await;
    assert_eq!(code_, StatusCode::OK, "{body}");
    let quoted = status(&srv, &admin).await;
    assert_eq!(quoted.members, 3);
    started(change(&srv, &admin, &quoted, "team").await);

    let session = operator(&srv).await;
    let uri = format!("/platform/tenants/{}/policy", srv.data_tenant_id());
    let override_ = async |resources: Value| {
        let change = json!({ "expected_revision": policy(&srv, &admin).await["revision"],
                             "resources": resources });
        let (code_, body) = platform(&srv, &session, Method::PUT, &uri, Some(change)).await;
        assert_eq!(code_, StatusCode::OK, "{body}");
    };
    override_(json!({ "member_limit": 5 })).await;
    let admitted = (StatusCode::OK, String::new());
    assert_eq!(within_propagation(&admitted, ingest).await, admitted);
    assert_eq!(write("raised").await.0, StatusCode::CREATED);
    override_(json!({})).await;
    assert_eq!(within_propagation(&refused, ingest).await, refused);

    for gone in [&second, &member] {
        let me = "/v1/tenants/test-tenant-1/principals/me";
        let (_, profile) = tenant(&srv, gone, Method::GET, me, None).await;
        let id = profile["principal_id"].as_str().expect("a principal id");
        let uri = format!("/v1/tenants/test-tenant-1/principals/{id}/revoke");
        let reason = json!({ "principal_kind": "user", "reason": "seat freed" });
        let revoked = answered(&srv, &admin, Method::POST, &uri, Some(reason)).await;
        assert_eq!(revoked, StatusCode::OK);
    }
    assert_eq!(status(&srv, &admin).await.members, 1);
    let deadline = tokio::time::Instant::now() + SEAT_RELEASE;
    while write("freed").await.0 != StatusCode::CREATED {
        assert!(
            tokio::time::Instant::now() < deadline,
            "writes never resumed"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // Every route kept available is a served one, so a rename cannot close it.
    let request = Request::get("/openapi.json")
        .body(Body::empty())
        .expect("request builds");
    let answer = srv.oneshot(request).await.expect("the contract is served");
    let contract = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .expect("the contract reads");
    let served: Value = serde_json::from_slice(&contract).expect("the contract decodes");
    for (method, route) in STILL_AVAILABLE {
        let path = format!("/v1/tenants/{{tenantKey}}/{route}");
        let method = method.as_str().to_lowercase();
        assert!(
            served["paths"][&path][&method].is_object(),
            "{method} {path}"
        );
    }
}

/// The status of one tenant-plane request whose answer may have no body.
///
/// # Panics
/// Panics when the route does not respond.
pub(super) async fn answered(
    srv: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let answer = srv.oneshot_authenticated(jwt, request).await;
    answer.expect("route responds").status()
}

/// Longest a revoked member's seat may stay counted: one policy cache reconcile
/// and its slack.
const SEAT_RELEASE: Duration = Duration::from_secs(90);

/// Runs `operation` through the MCP dispatcher `tool` and returns its answer.
///
/// # Panics
/// Panics when the transport does not answer with JSON-RPC.
pub(super) async fn mcp(
    srv: &WyrdTestServer,
    jwt: &str,
    tool: &str,
    operation: &str,
    arguments: Value,
) -> Value {
    let version = "2026-07-28";
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": { "operation": operation, "arguments": arguments },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientInfo": { "name": "seat-journey", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    let request = Request::post("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", version)
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(Body::from(call.to_string()))
        .expect("request builds");
    let answer = srv
        .oneshot_authenticated(jwt, request)
        .await
        .expect("MCP responds");
    let bytes = axum::body::to_bytes(answer.into_body(), 1 << 22)
        .await
        .expect("the answer reads");
    let text = String::from_utf8_lossy(&bytes);
    let message = text.lines().find_map(|line| line.strip_prefix("data:"));
    serde_json::from_str(message.unwrap_or(&text).trim()).expect("a JSON-RPC answer")
}
