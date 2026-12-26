//! Subscription changes reserved for, and settled from, a billing authority.
//!
//! [`reserve`] pins the quoted terms and holds the workspace's one pending
//! slot before anything remote happens; [`confirm`] and [`decline`] settle the
//! operation once. A confirmation starts or extends a monthly cycle in
//! `wyrd.subscription_cycles`, and [`renew`] opens each following one, on the
//! original anniversary, with whatever change was scheduled. Every write takes
//! the workspace's `wyrd.tenant_policies` row lock first, so each decision sees
//! what a concurrent one just committed, and every change of cycle or plan
//! mints a policy revision, which outdates quotes read before it.
// raw-query grep allowlist: the table post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::types::Json;
use sqlx::{Error, FromRow};
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::ids::SubscriptionOperationId;
use wyrd_spec::subscription::{
    BillingReceipt, CycleCorrection, CycleDelinquency, CycleSegment, CycleShortfall, CycleUsage,
    DelinquencyEnd, DelinquencyStage, IssuedInvoice, ScheduledChange, SubscriptionChange,
    SubscriptionPlan, SubscriptionQuote,
};
use wyrd_spec::tenant_policy::TenantResourcePolicyV1;

use super::tenant_policies::{ResourceWrite, advance, write_resources};
use crate::{OperatorPool, TenantConn};

/// Where one subscription operation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Deserialize)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    /// Reserved; the authority has not settled it.
    Pending,
    /// Paid and applied.
    Confirmed,
    /// Refused by the authority; nothing was applied.
    Declined,
}

/// One subscription operation.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, Deserialize)]
pub struct SubscriptionOperationRow {
    /// Workspace the operation changes.
    pub data_tenant_id: Uuid,
    /// Operation identity shared with the authority.
    pub operation_id: Uuid,
    /// Client request that reserved it.
    pub request_id: Uuid,
    /// Administrator who reserved it, the only one who can continue its checkout.
    pub created_by_principal_id: Uuid,
    /// Policy revision the terms were quoted at.
    pub expected_revision: Uuid,
    /// Catalog revision the terms were quoted at.
    pub catalog_revision: String,
    /// The pinned terms.
    pub plan: Json<SubscriptionPlan>,
    /// The pinned price and grant; absent only on a change reserved before
    /// upgrades existed, which starts its plan.
    pub quote: Option<Json<SubscriptionQuote>>,
    /// Where it stands.
    pub state: OperationState,
    /// When it was reserved, by the database clock.
    pub created_at: DateTime<Utc>,
    /// Start of the confirmed term.
    pub starts_at: Option<DateTime<Utc>>,
    /// Exclusive end of the confirmed term.
    pub ends_at: Option<DateTime<Utc>>,
}

impl SubscriptionOperationRow {
    /// The pinned price and grant.
    #[must_use]
    pub fn quoted(&self) -> SubscriptionQuote {
        self.quote.as_ref().map_or_else(
            || start_quote(&self.plan.0, self.created_at),
            |quote| quote.0.clone(),
        )
    }
}

/// The quote of a first paid cycle: the whole price for the whole allowance.
#[must_use]
pub fn start_quote(plan: &SubscriptionPlan, quoted_at: DateTime<Utc>) -> SubscriptionQuote {
    SubscriptionQuote {
        change: SubscriptionChange::Start,
        quoted_at,
        amount_due: plan.pricing.base_fee.clone(),
        added_bytes: plan.included_bytes(),
        expires_at: None,
    }
}

/// One monthly cycle.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, Deserialize)]
pub struct SubscriptionCycleRow {
    /// Workspace the cycle belongs to.
    pub data_tenant_id: Uuid,
    /// When it began.
    pub starts_at: DateTime<Utc>,
    /// Exclusive end.
    pub ends_at: DateTime<Utc>,
    /// UTC day and time every renewal keeps.
    pub anchor_at: DateTime<Utc>,
    /// Terms from each grant boundary on, never empty.
    pub segments: Json<Vec<CycleSegment>>,
    /// Measured use; absent until measured for these segments.
    pub usage: Option<Json<CycleUsage>>,
    /// The change that applies at `ends_at`.
    pub scheduled: Option<Json<ScheduledChange>>,
    /// The invoice that closed the cycle.
    pub invoice: Option<Json<IssuedInvoice>>,
    /// Credits of that invoice.
    pub credits: Json<Vec<CycleCorrection>>,
    /// A shortfall the next invoice adds.
    pub undercharge: Option<Json<CycleShortfall>>,
    /// What the failed payment of that invoice did; absent unless it failed.
    pub delinquency: Option<Json<CycleDelinquency>>,
}

impl SubscriptionCycleRow {
    /// The terms in effect at the end of the cycle so far.
    ///
    /// # Errors
    /// Returns `RowNotFound` for a cycle without segments, which the table
    /// refuses to store.
    pub fn latest(&self) -> Result<&CycleSegment, Error> {
        self.segments.last().ok_or(Error::RowNotFound)
    }
}

/// What a reservation names.
#[derive(Debug, Clone, Copy)]
pub struct Quote<'a> {
    /// Client request identity; the same principal repeating it continues the
    /// same operation.
    pub request_id: Uuid,
    /// Administrator reserving the change.
    pub principal: Uuid,
    /// Policy revision the quote was read at.
    pub expected_revision: Uuid,
    /// Catalog revision the quote was read at.
    pub catalog_revision: &'a str,
    /// The quoted plan name.
    pub plan_name: &'a str,
    /// When the quote was read.
    pub quoted_at: DateTime<Utc>,
}

/// What the caller decides a quote does to the locked subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision<'a> {
    /// Reserve this paid change at this price.
    Pay(&'a SubscriptionPlan, SubscriptionQuote),
    /// The quote needs no payment; the caller schedules it instead.
    Schedule(&'a SubscriptionPlan),
    /// The quote no longer holds.
    Stale,
}

/// Outcome of [`reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation<'a> {
    /// The request holds this pending operation, reserved now or before.
    Pending(Box<SubscriptionOperationRow>),
    /// The quote moves to a cheaper plan, which [`schedule`] records.
    Schedule(&'a SubscriptionPlan),
    /// This request already scheduled the change that waits for the end of the
    /// cycle.
    Scheduled,
    /// Another administrator reserved this request's pending operation, and only
    /// they can continue it.
    Foreign,
    /// This request's operation already settled.
    Settled,
    /// Another change is pending or scheduled.
    Busy,
    /// The policy, the catalog or the cycle changed since the quote.
    Stale,
    /// `request_id` already names a different quote.
    Reused,
}

/// Locks the workspace's policy row and reads its effective revision.
const LOCK_POLICY_SQL: &str =
    "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1 FOR UPDATE";

/// The operation one request reserved.
const OWN_SQL: &str = "
SELECT * FROM wyrd.subscription_operations WHERE data_tenant_id = $1 AND request_id = $2";

/// Everything a subscription view needs, in one row: the policy with its limit
/// sources, the pending operation, the two latest cycles, newest first, the
/// oldest one whose invoice is still owed, the unpaid renewal holding the
/// workspace back, and the workspace's members and standalone storage. The
/// cycles come off their primary key in order.
const STATUS_SQL: &str = "
SELECT p.revision AS policy_revision, statement_timestamp() AS read_at,
       p.resources, p.operator_resources,
       (SELECT to_jsonb(o) FROM wyrd.subscription_operations o
         WHERE o.data_tenant_id = p.data_tenant_id AND o.state = 'pending') AS pending,
       (SELECT COALESCE(jsonb_agg(c), '[]') FROM (
           SELECT * FROM wyrd.subscription_cycles
            WHERE data_tenant_id = p.data_tenant_id
            ORDER BY starts_at DESC LIMIT 2) c) AS cycles,
       (SELECT to_jsonb(w) FROM wyrd.subscription_cycles w
         WHERE w.data_tenant_id = p.data_tenant_id
           AND (w.invoice->>'subtotal')::numeric > 0
           AND w.invoice->'receipt'->>'paid_at' IS NULL
         ORDER BY w.starts_at LIMIT 1) AS owed,
       (SELECT d.delinquency FROM wyrd.subscription_cycles d
         WHERE d.data_tenant_id = p.data_tenant_id
           AND d.delinquency IS NOT NULL AND d.delinquency->>'ended' IS NULL) AS delinquency,
       (SELECT count(*) FROM wyrd.auth_users u
         WHERE u.data_tenant_id = p.data_tenant_id AND u.status = 'active') AS members,
       s.standalone_bytes
  FROM wyrd.tenant_policies p
  LEFT JOIN wyrd.tenant_storage_summary s ON s.data_tenant_id = p.data_tenant_id
 WHERE p.data_tenant_id = $1";

/// One keyset page of workspaces with a pending operation.
const PENDING_SQL: &str = "
SELECT data_tenant_id, operation_id FROM wyrd.subscription_operations
 WHERE state = 'pending' AND data_tenant_id > $1
 ORDER BY data_tenant_id
 LIMIT $2";

/// One keyset page of workspaces with a cycle the background pass must look at.
const DUE_SQL: &str = "
SELECT DISTINCT data_tenant_id FROM wyrd.subscription_cycles
 WHERE due_at <= statement_timestamp() AND data_tenant_id > $1
 ORDER BY data_tenant_id
 LIMIT $2";

/// Takes a workspace's due cycles for one pass, oldest first. A pass that dies
/// leaves them due again after the lease.
const CLAIM_SQL: &str = "
WITH claimed AS (
    UPDATE wyrd.subscription_cycles SET due_at = statement_timestamp() + $2
     WHERE data_tenant_id = $1 AND due_at <= statement_timestamp()
    RETURNING *)
SELECT * FROM claimed ORDER BY starts_at";

/// The latest cycles of one workspace, newest first.
const CYCLES_SQL: &str = "
SELECT * FROM wyrd.subscription_cycles
 WHERE data_tenant_id = $1 AND starts_at >= $2 ORDER BY starts_at DESC";

/// The cycle one instant falls in: the last to start at or before it.
const CYCLE_AT_SQL: &str = "
SELECT * FROM wyrd.subscription_cycles
 WHERE data_tenant_id = $1 AND starts_at <= $2 ORDER BY starts_at DESC LIMIT 1";

/// The cycle whose failed renewal payment holds the workspace back; at most one.
const DELINQUENT_SQL: &str = "
SELECT * FROM wyrd.subscription_cycles
 WHERE data_tenant_id = $1 AND delinquency IS NOT NULL AND delinquency->>'ended' IS NULL";

/// The cycle one invoice closed.
const INVOICED_SQL: &str = "
SELECT * FROM wyrd.subscription_cycles
 WHERE data_tenant_id = $1 AND invoice->>'invoice_id' = $2::text";

/// Ends the latest cycle now, unless it ended before, with nothing after it.
const CLOSE_SQL: &str = "
UPDATE wyrd.subscription_cycles
   SET ends_at = LEAST(ends_at, statement_timestamp()), scheduled = NULL,
       due_at = statement_timestamp()
 WHERE data_tenant_id = $1 AND starts_at = (
       SELECT max(starts_at) FROM wyrd.subscription_cycles WHERE data_tenant_id = $1)";

/// Opens the cycle starting at `$2` on the anniversaries of `$3`. The end is
/// the next anniversary, counted from the anchor's month so that a short month
/// never moves later ones; PostgreSQL's month arithmetic clamps the day.
const OPEN_SQL: &str = "
INSERT INTO wyrd.subscription_cycles
       (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at)
SELECT $1, $2, (a.at + make_interval(months =>
                 ((extract(year FROM s.at) - extract(year FROM a.at)) * 12
                  + extract(month FROM s.at) - extract(month FROM a.at))::integer + 1))
               AT TIME ZONE 'UTC',
       $3, $4, statement_timestamp()
  FROM (SELECT $2::timestamptz AT TIME ZONE 'UTC' AS at) s,
       (SELECT $3::timestamptz AT TIME ZONE 'UTC' AS at) a
RETURNING *";

/// Settles a pending operation as paid for the terms from `$5` until `$6`.
const CONFIRM_SQL: &str = "
UPDATE wyrd.subscription_operations
   SET state = 'confirmed', provider_reference = $3, confirmation_version = $4,
       settled_at = statement_timestamp(), starts_at = $5, ends_at = $6
 WHERE data_tenant_id = $1 AND operation_id = $2 AND state = 'pending'";

/// Settles a pending operation as refused.
const DECLINE_SQL: &str = "
UPDATE wyrd.subscription_operations
   SET state = 'declined', provider_reference = $3, confirmation_version = $4,
       settled_at = statement_timestamp()
 WHERE data_tenant_id = $1 AND operation_id = $2 AND state = 'pending'";

/// Locks `tenant`'s policy row until the transaction ends and returns its
/// effective revision; `None` when the tenant does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
async fn lock_policy(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(LOCK_POLICY_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reserves `tenant`'s one pending subscription change for `quote`, or finds
/// the one the same principal's same request already reserved. `decide` prices the quote
/// against the subscription as it stands under the lock.
///
/// The caller commits before it calls the authority, so the operation survives
/// a crash and is never inside a transaction that waits on the network.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement or a stored plan no
/// longer decodes.
pub async fn reserve<'a>(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    quote: Quote<'_>,
    decide: impl FnOnce(&SubscriptionStatusRow) -> Decision<'a>,
) -> Result<Reservation<'a>, Error> {
    if lock_policy(conn, tenant).await?.is_none() {
        return Ok(Reservation::Stale);
    }
    let own = sqlx::query_as::<_, SubscriptionOperationRow>(OWN_SQL)
        .bind(tenant.as_uuid())
        .bind(quote.request_id)
        .fetch_optional(&mut **conn.transaction())
        .await?;
    if let Some(own) = own {
        return Ok(
            if own.plan.name != quote.plan_name
                || own.catalog_revision != quote.catalog_revision
                || own.expected_revision != quote.expected_revision
                || own.quoted().quoted_at != quote.quoted_at
            {
                Reservation::Reused
            } else if own.state != OperationState::Pending {
                Reservation::Settled
            } else if own.created_by_principal_id != quote.principal {
                Reservation::Foreign
            } else {
                Reservation::Pending(Box::new(own))
            },
        );
    }
    let Some(current) = status(conn, tenant).await? else {
        return Ok(Reservation::Stale);
    };
    let scheduled = current.cycle().and_then(|cycle| cycle.scheduled.as_ref());
    if let Some(scheduled) = scheduled.filter(|own| own.request_id == quote.request_id) {
        return Ok(if scheduled.plan.name == quote.plan_name {
            Reservation::Scheduled
        } else {
            Reservation::Reused
        });
    }
    if current.pending.is_some() || scheduled.is_some() {
        return Ok(Reservation::Busy);
    }
    if current.policy_revision != quote.expected_revision {
        return Ok(Reservation::Stale);
    }
    let (plan, terms) = match decide(&current) {
        Decision::Pay(plan, terms) => (plan, terms),
        Decision::Schedule(plan) => return Ok(Reservation::Schedule(plan)),
        Decision::Stale => return Ok(Reservation::Stale),
    };
    let row = sqlx::query_as::<_, SubscriptionOperationRow>(
        "INSERT INTO wyrd.subscription_operations
                (data_tenant_id, operation_id, request_id, created_by_principal_id,
                 expected_revision, catalog_revision, plan, quote)
         VALUES ($1, wyrd.uuid_v7(), $2, $3, $4, $5, $6, $7)
         RETURNING *",
    )
    .bind(tenant.as_uuid())
    .bind(quote.request_id)
    .bind(quote.principal)
    .bind(quote.expected_revision)
    .bind(quote.catalog_revision)
    .bind(Json(plan))
    .bind(Json(terms))
    .fetch_one(&mut **conn.transaction())
    .await?;
    Ok(Reservation::Pending(Box::new(row)))
}

/// Everything a subscription view is computed from, read at one instant.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct SubscriptionStatusRow {
    /// Effective policy revision.
    pub policy_revision: Uuid,
    /// The database clock when it was read.
    pub read_at: DateTime<Utc>,
    /// The workspace's own limits.
    pub resources: Json<TenantResourcePolicyV1>,
    /// The operator's overrides.
    pub operator_resources: Json<TenantResourcePolicyV1>,
    /// The change waiting for the authority.
    pub pending: Option<Json<SubscriptionOperationRow>>,
    /// The two latest cycles, newest first.
    pub cycles: Json<Vec<SubscriptionCycleRow>>,
    /// The oldest cycle whose invoice asks for money not yet paid, however long
    /// ago it ended.
    pub owed: Option<Json<SubscriptionCycleRow>>,
    /// The unpaid renewal holding the workspace back; absent once it ended.
    pub delinquency: Option<Json<CycleDelinquency>>,
    /// Members with access; one whose access was revoked holds no seat.
    pub members: i64,
    /// Latest measured standalone storage.
    pub standalone_bytes: Option<i64>,
}

impl SubscriptionStatusRow {
    /// The latest cycle; absent for a workspace that never had a paid plan.
    #[must_use]
    pub fn cycle(&self) -> Option<&SubscriptionCycleRow> {
        self.cycles.first()
    }
}

/// Reads `tenant`'s subscription in one statement; `None` when the tenant does
/// not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or stored terms no
/// longer decode.
pub async fn status(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<SubscriptionStatusRow>, Error> {
    sqlx::query_as(STATUS_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads one operation of `tenant`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or the stored plan no
/// longer decodes.
pub async fn operation(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
) -> Result<Option<SubscriptionOperationRow>, Error> {
    sqlx::query_as::<_, SubscriptionOperationRow>(
        "SELECT * FROM wyrd.subscription_operations
          WHERE data_tenant_id = $1 AND operation_id = $2",
    )
    .bind(tenant.as_uuid())
    .bind(operation_id)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Lists at most `limit` pending operations of workspaces after `after`, in
/// workspace order, for the background reconciler.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn pending(
    operator: &OperatorPool,
    after: Uuid,
    limit: i64,
) -> Result<Vec<(Uuid, Uuid)>, Error> {
    sqlx::query_as(PENDING_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(operator.pool())
        .await
}

/// The authority's answer that settles an operation.
#[derive(Debug, Clone, Copy)]
pub struct Settlement<'a> {
    /// The authority's name for the operation.
    pub provider_reference: &'a str,
    /// Version of the authority's record that was read.
    pub version: u32,
}

/// The authority's confirmation of one payment.
#[derive(Debug, Clone)]
pub struct Payment {
    /// When it was paid.
    pub confirmed_at: DateTime<Utc>,
    /// Tax the authority charged on it, when it says.
    pub tax: Option<Decimal>,
    /// Total the authority charged with tax, when it says.
    pub total: Option<Decimal>,
}

/// Grants the terms `operation_id` pinned in the caller's operator transaction.
///
/// A first plan starts a full cycle at the payment, ending any free one there.
/// An upgrade adds its pinned grant to the cycle it was quoted in, from the
/// payment on, so usage accepted before keeps its allowance and rate; the
/// caller refuses a payment after the quote expired. Learned of only after a
/// renewal, it also raises the renewed cycles to the paid plan, up to the first
/// one a scheduled change opened: that change was decided on its own and stands.
///
/// The limits of the plan now in force, a new policy revision and the settled
/// operation commit together. The policy may have moved since the quote, for an
/// operator override or a renewal; what moved it is kept. A first plan paid for
/// after an unpaid workspace went to operator review is recorded as paid, but
/// the review stands and keeps the workspace shut. Returns `false`, changing
/// nothing, when the operation already settled or does not exist.
///
/// # Errors
/// Returns `RowNotFound` when the terms an upgrade was priced against are no
/// longer the ones it would add to, or the operation is no longer pending;
/// nothing is granted once the caller rolls back, and the payment stays
/// pending. Returns a SQLx error when Postgres rejects a statement, including
/// outside an operator session.
pub async fn confirm(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
    settlement: Settlement<'_>,
    payment: &Payment,
) -> Result<bool, Error> {
    let Some(revision) = lock_policy(conn, tenant).await? else {
        return Ok(false);
    };
    let Some(row) = operation(conn, tenant, operation_id)
        .await?
        .filter(|row| row.state == OperationState::Pending)
    else {
        return Ok(false);
    };
    if revision != row.expected_revision {
        tracing::info!(
            %operation_id, quoted = %row.expected_revision, current = %revision,
            "the policy moved since this payment was quoted; its other changes are kept"
        );
    }
    let quote = row.quoted();
    let mut segment = CycleSegment {
        operation_id: Some(
            SubscriptionOperationId::new(row.operation_id)
                .map_err(|error| Error::Decode(Box::new(error)))?,
        ),
        effective_at: payment.confirmed_at,
        plan: row.plan.0.clone(),
        base_amount: quote.amount_due,
        added_bytes: quote.added_bytes,
        receipt: Some(BillingReceipt {
            provider_reference: settlement.provider_reference.to_owned(),
            tax: payment.tax.clone(),
            total: payment.total.clone(),
            paid_at: Some(payment.confirmed_at),
            failed_at: None,
        }),
    };
    let (starts_at, ends_at) = if quote.change == SubscriptionChange::Start {
        // Free cycles the payment overlaps give way; a paid one never does.
        sqlx::query(
            "DELETE FROM wyrd.subscription_cycles
                  WHERE data_tenant_id = $1 AND starts_at >= $2
                    AND segments #>> '{0,plan,pricing,base_fee}' = '0'",
        )
        .bind(tenant.as_uuid())
        .bind(segment.effective_at)
        .execute(&mut **conn.transaction())
        .await?;
        end_delinquency(conn, tenant, payment.confirmed_at).await?;
        let previous = cycle_at(conn, tenant, DateTime::<Utc>::MAX_UTC).await?;
        if let Some(previous) = &previous {
            if previous.latest()?.plan.is_paid() {
                segment.effective_at = segment.effective_at.max(previous.ends_at);
            } else {
                sqlx::query(
                    "UPDATE wyrd.subscription_cycles
                            SET ends_at = LEAST(ends_at, $3), due_at = NULL
                          WHERE data_tenant_id = $1 AND starts_at = $2",
                )
                .bind(tenant.as_uuid())
                .bind(previous.starts_at)
                .bind(segment.effective_at)
                .execute(&mut **conn.transaction())
                .await?;
            }
        }
        let at = segment.effective_at;
        let cycle = open(conn, tenant, at, at, &segment).await?;
        (cycle.starts_at, cycle.ends_at)
    } else {
        // The authority's clock may run behind the one that priced the quote.
        let at = payment.confirmed_at.max(quote.quoted_at);
        segment.effective_at = at;
        let Some(cycle) = cycle_at(conn, tenant, at).await? else {
            return Err(Error::RowNotFound);
        };
        if cycle.latest()?.effective_at > quote.quoted_at {
            tracing::error!(%operation_id, "a paid upgrade was priced against terms since replaced");
            return Err(Error::RowNotFound);
        }
        let later = cycles(conn, tenant, cycle.ends_at).await?;
        let mut decided = cycle.scheduled.is_some();
        let mut segments = cycle.segments.0;
        segments.push(segment);
        save_segments(conn, tenant, cycle.starts_at, &segments).await?;
        for renewed in later.into_iter().rev() {
            if decided {
                break;
            }
            decided = renewed.scheduled.is_some();
            let mut segments = renewed.segments.0;
            for segment in &mut segments {
                segment.base_amount = row.plan.pricing.base_fee.clone();
                segment.added_bytes = row.plan.included_bytes();
                segment.plan = row.plan.0.clone();
            }
            save_segments(conn, tenant, renewed.starts_at, &segments).await?;
        }
        (at, cycle.ends_at)
    };
    let settled = sqlx::query(CONFIRM_SQL)
        .bind(tenant.as_uuid())
        .bind(operation_id)
        .bind(settlement.provider_reference)
        .bind(i64::from(settlement.version))
        .bind(starts_at)
        .bind(ends_at)
        .execute(&mut **conn.transaction())
        .await?;
    // Terms are granted only with the operation that paid for them.
    if settled.rows_affected() != 1 {
        return Err(Error::RowNotFound);
    }
    let current = cycle_at(conn, tenant, DateTime::<Utc>::MAX_UTC)
        .await?
        .ok_or(Error::RowNotFound)?;
    apply_plan(conn, tenant, &current.latest()?.plan).await?;
    renew(conn, tenant).await?;
    Ok(true)
}

/// Makes `plan`'s limits the workspace's plan defaults under a new policy
/// revision; operator overrides and the workspace's own limits are kept.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write or the workspace has no
/// policy row.
async fn apply_plan(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    plan: &SubscriptionPlan,
) -> Result<(), Error> {
    let revision = lock_policy(conn, tenant).await?.ok_or(Error::RowNotFound)?;
    write_resources(conn, tenant, revision, ResourceWrite::Plan(&plan.resources))
        .await?
        .map(|_| ())
        .ok_or(Error::RowNotFound)
}

/// Opens `tenant`'s cycle at `starts_at` with one segment.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including a second
/// cycle at the same instant.
async fn open(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    starts_at: DateTime<Utc>,
    anchor_at: DateTime<Utc>,
    segment: &CycleSegment,
) -> Result<SubscriptionCycleRow, Error> {
    sqlx::query_as(OPEN_SQL)
        .bind(tenant.as_uuid())
        .bind(starts_at)
        .bind(anchor_at)
        .bind(Json([segment]))
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Replaces one cycle's segments, dropping the use measured for the old ones
/// and making the cycle due.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
async fn save_segments(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    starts_at: DateTime<Utc>,
    segments: &[CycleSegment],
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE wyrd.subscription_cycles
            SET segments = $3, usage = NULL, due_at = statement_timestamp()
          WHERE data_tenant_id = $1 AND starts_at = $2",
    )
    .bind(tenant.as_uuid())
    .bind(starts_at)
    .bind(Json(segments))
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
}

/// The cycle of `tenant` that `at` falls in.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored cycle no
/// longer decodes.
async fn cycle_at(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    at: DateTime<Utc>,
) -> Result<Option<SubscriptionCycleRow>, Error> {
    sqlx::query_as(CYCLE_AT_SQL)
        .bind(tenant.as_uuid())
        .bind(at)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// The database clock.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
async fn clock(conn: &mut TenantConn<'_>) -> Result<DateTime<Utc>, Error> {
    sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut **conn.transaction())
        .await
}

/// `tenant`'s cycles starting at or after `from`, newest first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored cycle no
/// longer decodes.
pub async fn cycles(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    from: DateTime<Utc>,
) -> Result<Vec<SubscriptionCycleRow>, Error> {
    sqlx::query_as(CYCLES_SQL)
        .bind(tenant.as_uuid())
        .bind(from)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Opens every cycle of `tenant` that has begun, in the caller's operator
/// transaction: each on the original anniversary with a full allowance, on the
/// scheduled plan if there is one. A move to the free plan starts its own
/// anniversary at that boundary. A workspace restricted for nonpayment is not
/// renewed; once it pays, the cycles it missed open on their own dates.
/// Repeating it changes nothing.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement, including outside an
/// operator session.
pub async fn renew(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<(), Error> {
    if lock_policy(conn, tenant).await?.is_none() {
        return Ok(());
    }
    let Some(mut current) = cycle_at(conn, tenant, DateTime::<Utc>::MAX_UTC).await? else {
        return Ok(());
    };
    if delinquent(conn, tenant)
        .await?
        .and_then(|cycle| cycle.delinquency)
        .is_some_and(|unpaid| unpaid.stage >= DelinquencyStage::Restricted)
    {
        return Ok(());
    }
    let now = clock(conn).await?;
    while current.ends_at <= now {
        let last = current.latest()?;
        let plan = current
            .scheduled
            .as_ref()
            .map_or(&last.plan, |scheduled| &scheduled.plan);
        let segment = CycleSegment {
            operation_id: last.operation_id.filter(|_| plan.is_paid()),
            effective_at: current.ends_at,
            plan: plan.clone(),
            base_amount: plan.pricing.base_fee.clone(),
            added_bytes: plan.included_bytes(),
            receipt: None,
        };
        let anchor = if last.plan.is_paid() && !plan.is_paid() {
            current.ends_at
        } else {
            current.anchor_at
        };
        current = open(conn, tenant, current.ends_at, anchor, &segment).await?;
        apply_plan(conn, tenant, &segment.plan).await?;
    }
    Ok(())
}

/// The cycle of `tenant` whose failed renewal payment holds it back, if any.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or the stored cycle no
/// longer decodes.
pub async fn delinquent(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<SubscriptionCycleRow>, Error> {
    sqlx::query_as(DELINQUENT_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// The cycle of `tenant` that `invoice_id` closed.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or the stored cycle no
/// longer decodes.
pub async fn invoiced(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    invoice_id: Uuid,
) -> Result<Option<SubscriptionCycleRow>, Error> {
    sqlx::query_as(INVOICED_SQL)
        .bind(tenant.as_uuid())
        .bind(invoice_id.to_string())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Ends `tenant`'s unpaid renewal because a new subscription was paid for at
/// `paid_at`, in the caller's operator transaction. That is how a workspace
/// comes back after closure; what the old subscription owes stays owed.
///
/// Only a payment made before self-service recovery ended does this, however
/// late Wyrd learns of it. A later one leaves the workspace to the operator.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
async fn end_delinquency(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    paid_at: DateTime<Utc>,
) -> Result<(), Error> {
    let in_time = |cycle: &SubscriptionCycleRow| {
        let unpaid = cycle.delinquency.as_ref();
        unpaid.is_some_and(|unpaid| paid_at < unpaid.starts(DelinquencyStage::Review))
    };
    let Some(cycle) = delinquent(conn, tenant).await?.filter(in_time) else {
        return Ok(());
    };
    let at = clock(conn).await?;
    sqlx::query(
        "UPDATE wyrd.subscription_cycles
            SET delinquency = jsonb_set(delinquency, '{ended}', $3)
          WHERE data_tenant_id = $1 AND starts_at = $2",
    )
    .bind(tenant.as_uuid())
    .bind(cycle.starts_at)
    .bind(Json(DelinquencyEnd::Resubscribed { at }))
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
}

/// Closes `tenant`'s unpaid subscription in the caller's operator transaction:
/// its latest cycle ends now, with no renewal and no scheduled change. Plan
/// limits, retention and data stay as they are.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including outside an
/// operator session.
pub async fn close(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<(), Error> {
    sqlx::query(CLOSE_SQL)
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Schedules `plan` for the end of `tenant`'s current cycle, in the caller's
/// operator transaction. Returns `false`, changing nothing, when the policy
/// moved past `quote`, or another change is pending or scheduled.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement, including outside an
/// operator session.
pub async fn schedule(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    quote: Quote<'_>,
    plan: &SubscriptionPlan,
) -> Result<bool, Error> {
    if lock_policy(conn, tenant).await? != Some(quote.expected_revision) {
        return Ok(false);
    }
    let Some(current) = status(conn, tenant).await? else {
        return Ok(false);
    };
    let Some(cycle) = current.cycle().filter(|cycle| {
        current.pending.is_none() && cycle.scheduled.is_none() && current.read_at < cycle.ends_at
    }) else {
        return Ok(false);
    };
    sqlx::query(
        "UPDATE wyrd.subscription_cycles SET scheduled = $3
          WHERE data_tenant_id = $1 AND starts_at = $2",
    )
    .bind(tenant.as_uuid())
    .bind(cycle.starts_at)
    .bind(Json(ScheduledChange {
        schedule_id: Uuid::now_v7(),
        request_id: quote.request_id,
        created_by: quote.principal,
        plan: plan.clone(),
        created_at: current.read_at,
    }))
    .execute(&mut **conn.transaction())
    .await?;
    advance(conn, tenant).await?;
    Ok(true)
}

/// Drops the change scheduled as `schedule_id` for the end of `tenant`'s
/// current cycle, in the caller's operator transaction; the cycle, its use and
/// its grants stay as they are. Returns `false`, changing nothing, when that is
/// no longer the scheduled one, so nobody undoes a change they never saw, even
/// one whose client sent the same request id again.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement, including outside an
/// operator session.
pub async fn undo(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    schedule_id: Uuid,
) -> Result<bool, Error> {
    lock_policy(conn, tenant).await?;
    let undone = sqlx::query(
        "UPDATE wyrd.subscription_cycles SET scheduled = NULL
          WHERE data_tenant_id = $1 AND scheduled->>'schedule_id' = $2::text
            AND ends_at > statement_timestamp()",
    )
    .bind(tenant.as_uuid())
    .bind(schedule_id.to_string())
    .execute(&mut **conn.transaction())
    .await?
    .rows_affected()
        > 0;
    if undone {
        advance(conn, tenant).await?;
    }
    Ok(undone)
}

/// Stops `tenant`'s paid renewals in the caller's operator transaction: `free`
/// replaces whatever was scheduled for the end of the paid cycle, which keeps
/// its dates, use and charges. A workspace on no paid plan is unchanged, and
/// repeating it is safe. Nothing here is undone with a workspace deletion.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement, including outside an
/// operator session.
pub async fn stop_renewal(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    by: Uuid,
    free: &SubscriptionPlan,
) -> Result<(), Error> {
    renew(conn, tenant).await?;
    let Some(cycle) = cycle_at(conn, tenant, DateTime::<Utc>::MAX_UTC).await? else {
        return Ok(());
    };
    let scheduled = cycle.scheduled.as_ref().map(|change| &change.plan);
    if !scheduled.unwrap_or(&cycle.latest()?.plan).is_paid() {
        return Ok(());
    }
    let created_at = clock(conn).await?;
    sqlx::query(
        "UPDATE wyrd.subscription_cycles SET scheduled = $3
          WHERE data_tenant_id = $1 AND starts_at = $2",
    )
    .bind(tenant.as_uuid())
    .bind(cycle.starts_at)
    .bind(Json(ScheduledChange {
        schedule_id: Uuid::now_v7(),
        request_id: Uuid::now_v7(),
        created_by: by,
        plan: free.clone(),
        created_at,
    }))
    .execute(&mut **conn.transaction())
    .await?;
    advance(conn, tenant).await?;
    Ok(())
}

/// Lists at most `limit` workspaces after `after` with a cycle to look at, in
/// workspace order.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn due(operator: &OperatorPool, after: Uuid, limit: i64) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(DUE_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(operator.pool())
        .await
}

/// Opens the cycles `tenant` has begun, then takes its due ones for one pass,
/// oldest first, in the caller's operator transaction. Another pass finds them
/// again only after `lease`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn claim(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    lease: Duration,
) -> Result<Vec<SubscriptionCycleRow>, Error> {
    renew(conn, tenant).await?;
    sqlx::query_as(CLAIM_SQL)
        .bind(tenant.as_uuid())
        .bind(lease)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Locks `tenant`'s policy row, as every subscription write does, and reads the
/// cycles starting at or after `from`, oldest first, with the database clock.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement or a stored cycle no
/// longer decodes.
pub async fn lock_cycles(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    from: DateTime<Utc>,
) -> Result<(DateTime<Utc>, Vec<SubscriptionCycleRow>), Error> {
    lock_policy(conn, tenant).await?;
    let mut found = cycles(conn, tenant, from).await?;
    found.reverse();
    Ok((clock(conn).await?, found))
}

/// Stores what a background pass measured and billed for `cycle`, whose lock
/// [`lock_cycles`] holds, and looks at it again after `next` and at its end;
/// `None` closes it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including outside an
/// operator session.
pub async fn save(
    conn: &mut TenantConn<'_>,
    cycle: &SubscriptionCycleRow,
    next: Option<Duration>,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE wyrd.subscription_cycles
            SET usage = $3, invoice = $4, credits = $5, undercharge = $6, delinquency = $7,
                due_at = CASE WHEN $8::interval IS NOT NULL THEN
                    LEAST(statement_timestamp() + $8,
                          CASE WHEN ends_at > statement_timestamp() THEN ends_at END) END
          WHERE data_tenant_id = $1 AND starts_at = $2",
    )
    .bind(cycle.data_tenant_id)
    .bind(cycle.starts_at)
    .bind(&cycle.usage)
    .bind(&cycle.invoice)
    .bind(&cycle.credits)
    .bind(&cycle.undercharge)
    .bind(&cycle.delinquency)
    .bind(next)
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
}

/// Settles `operation_id` as refused in the caller's operator transaction,
/// freeing the workspace's pending slot; terms are untouched. It takes the
/// policy lock first like [`confirm`], so of two contradicting answers the first
/// to commit wins whole.
///
/// Returns `false` when the operation already settled or does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including outside an
/// operator session.
pub async fn decline(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
    settlement: Settlement<'_>,
) -> Result<bool, Error> {
    lock_policy(conn, tenant).await?;
    sqlx::query(DECLINE_SQL)
        .bind(tenant.as_uuid())
        .bind(operation_id)
        .bind(settlement.provider_reference)
        .bind(i64::from(settlement.version))
        .execute(&mut **conn.transaction())
        .await
        .map(|done| done.rows_affected() == 1)
}

#[cfg(test)]
mod pg_tests {
    //! Plans of the subscription reads over many workspaces.

    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        CYCLE_AT_SQL, DELINQUENT_SQL, DUE_SQL, INVOICED_SQL, OWN_SQL, PENDING_SQL, STATUS_SQL,
    };

    /// Status, reservation and the background pages each seek their rows
    /// through a tenant-leading index, with 5,000 workspaces holding settled
    /// history and one holding 200 cycles. The latest cycles come off their key
    /// in order, so history never adds a sort.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or a plan scans
    /// the table or sorts.
    #[tokio::test]
    async fn subscription_reads_seek_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.operator_pool().pool();
        let mut tx = pool.begin().await.expect("transaction");
        sqlx::raw_sql(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'plan-' || n, 'plan', 'active' FROM generate_series(1, 5000) n;
             ALTER TABLE wyrd.subscription_operations DISABLE TRIGGER USER;
             WITH t AS (SELECT data_tenant_id, row_number() OVER (ORDER BY data_tenant_id) AS n
                          FROM platform.tenants WHERE slug LIKE 'plan-%')
             INSERT INTO wyrd.subscription_operations
                    (data_tenant_id, operation_id, request_id, created_by_principal_id,
                     expected_revision, catalog_revision, plan, state, provider_reference,
                     confirmation_version, settled_at, starts_at, ends_at)
             SELECT t.data_tenant_id, wyrd.uuid_v7(), wyrd.uuid_v7(), wyrd.uuid_v7(),
                    wyrd.uuid_v7(), 'r', '{}', 'confirmed', 'p', 1, statement_timestamp(),
                    statement_timestamp() - make_interval(days => g),
                    statement_timestamp() + interval '1 day'
               FROM t, generate_series(1, CASE WHEN t.n = 1 THEN 200 ELSE 4 END) g;
             INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at)
             SELECT data_tenant_id, starts_at, starts_at + interval '1 hour', starts_at, '[{}]',
                    CASE WHEN starts_at > statement_timestamp() - interval '2 days'
                         THEN statement_timestamp() + interval '1 hour' END
               FROM wyrd.subscription_operations;
             INSERT INTO wyrd.subscription_operations
                    (data_tenant_id, operation_id, request_id, created_by_principal_id,
                     expected_revision, catalog_revision, plan)
             SELECT data_tenant_id, wyrd.uuid_v7(), wyrd.uuid_v7(), wyrd.uuid_v7(),
                    wyrd.uuid_v7(), 'r', '{}'
               FROM platform.tenants WHERE slug LIKE 'plan-%0';
             UPDATE wyrd.subscription_cycles SET delinquency = jsonb_build_object('stage', 'grace', 'ended', NULL)
              WHERE due_at IS NOT NULL;
             ANALYZE wyrd.subscription_operations; ANALYZE wyrd.tenant_policies;
             ANALYZE wyrd.subscription_cycles;",
        )
        .execute(&mut *tx)
        .await
        .expect("workspaces seed");
        let busiest: Uuid = sqlx::query_scalar(
            "SELECT data_tenant_id FROM wyrd.subscription_operations
              GROUP BY data_tenant_id ORDER BY count(*) DESC LIMIT 1",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("busiest workspace");
        for (name, sql) in [
            ("status", STATUS_SQL),
            ("own", OWN_SQL),
            ("cycle", CYCLE_AT_SQL),
            ("delinquent", DELINQUENT_SQL),
            ("invoiced", INVOICED_SQL),
            ("pending", PENDING_SQL),
            ("due", DUE_SQL),
        ] {
            let sql = AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {sql}"));
            let query = sqlx::query_scalar::<_, Value>(sql);
            let plan = match name {
                "status" | "delinquent" => query.bind(busiest),
                "own" => query.bind(busiest).bind(Uuid::now_v7()),
                "invoiced" => query.bind(busiest).bind(Uuid::now_v7().to_string()),
                "cycle" => query.bind(busiest).bind(chrono::Utc::now()),
                _ => query.bind(Uuid::nil()).bind(64_i64),
            }
            .fetch_one(&mut *tx)
            .await
            .expect(name)
            .to_string();
            assert!(!plan.contains("Seq Scan"), "{name} scans: {plan}");
            // A settlement finds one cycle among a workspace's few; sorting
            // them costs it nothing.
            assert!(
                name == "cycle" || !plan.contains("\"Sort\""),
                "{name} sorts: {plan}"
            );
        }
    }
}
