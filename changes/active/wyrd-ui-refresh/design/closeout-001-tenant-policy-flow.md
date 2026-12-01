# Tenant policy admission, accounting and cache flow

Status: shared mechanism, snapshot schema, tenant lifecycle, cache read-through,
batching, fixed snapshot payload and worker limits approved through 2026-11-30.
Policy audit dispositions are resolved; native implementation verification remains pending. [The policy record](closeout-001-tenant-policy.md)
owns shared behavior; [resource accounting](closeout-001-resource-accounting.md)
owns the subsequently approved generic billing categories/storage-time approach.
The contracts below are the current approved design. Implementation and native
verification remain required; no hardcoded commercial plans belong in core.

## Ownership and request flow

Subsequent authoritative ruling (2026-11-30): storage.objects must inventory
every Wyrd-managed object, including Bifrost files. The worker inventory below
is evidence of current code only; it does not authorize excluding Parquet
from the unified lifecycle record. See the resource-accounting owner for the
required correction, billing classification and approved self-recording exception.

Latest measurement clarification (maintainer, 2026-11-30): billable ingress is
Bifrost data ingestion, not standalone object upload. Artifact/File uploads
and Card envelopes are storage-only and use applicable capacity checks. This
supersedes earlier proposal wording that treated uploads as billable ingress.
The inventory below describes current code: existing ObjectContent metering
does not override this ruling. Reconcile its versioned accounting projection
at the shared owner before implementing budgets; no route-level charge logic.

TenantPolicies resolves cached tenant policy and evaluates applicable budgets
from trusted operation facts and cached measurements. Existing capability
owners call it before accepting new work. Middleware supplies authenticated
tenant/caller context; it does not implement another budget engine.

Gateway retains its existing reservation, price selection and settlement
owners. TenantPolicies must reuse them rather than create a parallel monetary
ledger. Shared decision semantics do not mean bytes, dollars, concurrency and
retained storage are interchangeable counters.

No request writes a new generic policy-usage event to Scribe. Admit is not
evidence that bytes were accepted or provider work was completed. Existing
accepted-data meters and provider settlement produce those facts.

## Existing ingress records and delivery

1. The capability admits work; existing Gate/outbox/storage paths accept it.
2. Bifrost's persistence lane meters each frozen generation, before encoding,
   by tenant, meter version, UTC ingestion hour and source. It counts logical
   accepted values, not HTTP body length. The summary survives in staged
   metadata and is published through the existing fenced transaction.
3. That publication transaction inserts a usage contribution keyed by tenant,
   node, writer epoch and WAL LSN range. Rewrites/compaction do not contribute.
4. Existing UsageProjector runs every 60 seconds, claims bounded persisted
   deliveries, then stages ScribeWrite::UsageDelivery on the Scribe outbox.
   Each delivery has a stable ID and rows containing ingestion hour, source,
   meter version, accepted bytes, row count and object count.
5. Scribe writes bifrost.system.usage_hourly. After acknowledgment, the
   projector calls UsageCustody::complete to resolve the delivery and its
   contributions. Retry/takeover reuses the persisted ID/body. Historical reads
   count each delivery's rows once, including retries beyond receipt retention.

This outbox producer already exists; TenantPolicies does not replace it.
Projection acknowledgment is not a promise of published query visibility.

Object lifecycle facts retain existing intake/upload identities for replay,
but standalone object content and inventory bookkeeping do not enter the corrected
Bifrost-ingress meter. Object storage uses confirmed physical lifecycle facts.
The policy evaluator creates no second measurement. Gateway provider cost is
separate from Bifrost call-record ingress and standalone capture-file storage.

## Approved background budget calculation (revised 2026-11-30)

The maintainer clarified that accounting records usage; a separate background
task calculates remaining budget. Withdraw the earlier proposal to update new
quota aggregates inside UsageCustody::complete. Scribe and usage delivery
completion must not become budget evaluators.

Approved flow:

1. Keep the existing authoritative usage meter, custody and usage_hourly
   delivery. No per-request policy-usage events or second accepted-byte ledger.
2. A budget refresh worker selects a bounded batch of dirty/due tenants.
   For each tenant it reads applicable policy and aggregates current-period
   accepted usage from the existing accounting source, preserving its
   delivery-identity semantics and explicit tenant read authority. It also
   uses the approved storage.objects measurement for storage where applicable. Batch scheduling does not authorize an unrestricted cross-tenant
   Oracle query. Reuse existing query/storage owners below the public API.
3. The worker calculates remaining allowance and exceeded/incomplete status
   for configured budgets. It bulk-publishes absolute serving snapshots in
   bounded Postgres transactions rather than issuing per-request updates.
4. Replicas read those snapshots in background batches and atomically replace
   their in-memory tenant views. Requests consume cached decisions/status.

The fixed-slot serving snapshot below contains the effective policy revision,
meter version, optional day/month ingress measurements and current storage.
It is derived/rebuildable state, not a new accounting authority. Shared evaluation
combines the snapshot with the pinned policy to derive remaining allowance and
exceeded/incomplete status; those results are not another persisted history.
Usage never resets or becomes keyed by a new policy revision. Missing
measurements remain unknown, and old refreshes cannot overwrite newer revisions.

Storage uses the approved all-object storage.objects aggregate, with the
inventory-backing-file exception; do not retain the old current-Iceberg-plus-
standalone calculation. It is not summed across replicas or inferred by subtracting
deleted HTTP payload sizes. Deletion/expiry marks the tenant due for
measurement; storage-based rejection clears after the new measurement permits
it. Request handling never reads manifests or runs the measurement itself.

Approved refresh target (maintainer, 2026-11-30): recalculate ingress/storage
budget status for active tenants on a 60-second target interval, matching the
existing ingress projector cadence, with bounded concurrency and coalescing
per tenant. This is not a maximum visibility delay. Gateway retains its faster
existing reservation/settlement cycle. Both calculation and
cache distribution are batch work. Approved batch ceilings (maintainer,
2026-11-30): select at most 256 due tenants per batch, calculate at most 8
concurrently, bulk-upsert successful snapshots in bounded transactions, and
prioritize oldest-due tenants. One failed tenant must not hold other tenants'
progress. Do not pause for 60 seconds between batches while overdue work remains;
the 60-second interval is a per-tenant target. Replica assignment, cold-start
behavior, claim fencing and cache refresh are settled in the later sections
below; the Usage SQL owner defines shared reads and report budgets. Native
implementation verification is pending, not another open product decision.

## Policy and usage cache lifecycle

Approved batching model (maintainer, 2026-11-30): scheduled batch refresh with
notifications as coalesced hints. Keep LISTEN open, mark tenants dirty without
querying on each notification, calculate/persist in bounded background batches
and group commits, and have replicas pull snapshots in bounded batches.
Periodic reconciliation covers missed notifications. The 60-second target was
subsequently approved separately, followed by the 256-tenant/8-concurrent
calculation ceilings.

Approved replica cache-pull limits (maintainer, 2026-11-30): once per second
drain the coalesced dirty set, reading up to 256 currently cached tenants'
snapshots in one bounded internal SQL query. Replace their in-memory views;
do not rerun usage calculation or storage measurement. Leave excess work
queued for subsequent passes. Periodically reconcile cached tenants on a
60-second target to recover missed notifications, using bounded batches and
existing internal tenant/operator authority. Request cache hits remain
database-free. Uncached tenants use the approved shared single-flight read-through
below rather than filling every replica with all tenants.

### Approved complete process-cache contract (2026-11-30)

This section reconciles startup, tenant lifecycle and disabled-budget caching
as one contract, approved by the maintainer after reviewing the complete flow.
Approval includes lazy population, cached Disabled state, a 4,096-tenant LRU
ceiling, shared one-statement read-through lookup, no request-triggered
calculation, Pending admitting under approximate enforcement, and cold lookup
failure returning a retryable service error rather than assuming no budgets.
This explicitly authorizes tenant-policy resolution as a permitted shared
Postgres cache-miss/invalidation lookup; it authorizes no other request-path IO.
Snapshot/policy payload byte bounds remain to define.

Use one bounded process-local cache owned by TenantPolicies, keyed by
DataTenantId. An absent key means unknown/not loaded/evicted, never budget
disabled. A present entry is either Disabled or Enabled with its policy
revision and Pending/Ready measurement state. Disabled is a valid cached
configuration result, not a missing tenant and not zero measured usage.

Use lazy population for tenants using that replica, rather than loading
all configured tenants on every server. Reuse the existing LRU and Flights
patterns; use the existing Gateway capacity of 4,096 tenant entries as
the starting entry ceiling. Reuse existing validation; no separate snapshot-size guard is approved. Refresh
retained Disabled entries as well as Enabled entries; do not expel an entry
merely because the budget was disabled. Eviction is based on bounded cache
capacity/access, not budget configuration. Do not eagerly reinsert evicted keys
because an old background query or notification arrives.

Startup:

1. Start the shared background calculation worker; it claims globally due
   has_budget rows independently of request activity or per-replica cache keys.
2. Start each replica's LISTEN connection and batched cache-refresh loop.
   Establish listening before filling cache entries. Cache starts empty;
   there is no full tenant scan or per-tenant timer at startup.
3. Serve requests using cache hits or the approved single-flight read-through.

Tenant lifecycle:

- Creation inserts the row/default policy in the tenant creation transaction.
  has_budget is false unless either operator or tenant budgets apply at creation; if true,
  schedule immediately. No absent/uncalculated snapshot means zero usage.
- Enabling a budget updates active policy revision and has_budget together,
  clears obsolete calculated state/claims and makes the tenant due immediately.
  Notify after commit. The worker discovers it without any request trigger.
- Disabling the last budget across both sources updates policy/has_budget atomically, clears
  obsolete snapshot/claim state and excludes the row from calculation pulls.
  Notify after commit. Replicas replace a retained entry with Disabled. They
  remove the former active budget result, not the tenant cache key. An earlier
  calculation cannot publish against the replaced revision/claim.
- Editing a still-enabled budget likewise makes it due and invalidates an
  old-revision result; usage history is unchanged. The cache represents the
  new policy with Pending until a matching snapshot exists.
- Tenant deletion cascades the row and invalidates cached state. A missing
  database row is not a Disabled entry; existing tenancy/authorization rules
  decide whether that caller remains valid.

Request lookup:

1. Hit Disabled: no budget rejection and zero budget SQL. Other permissions,
   request limits and capability rules still apply.
2. Hit Enabled/Ready: check applicable cached budget decisions; only an explicit
   Reject budget with known exhaustion denies. Tracking-only budgets report.
3. Hit Enabled/Pending: admit under approved approximate enforcement, report
   not-yet-measured and do not substitute zero or launch a calculation. This
   supersedes the withdrawn suggestion to return 503 merely for an initial
   uncalculated measurement. Existing Gateway reservation/unknown-cost rules
   retain their own semantics; Pending is not a bypass of those rules.
4. Miss: one tenant-keyed Postgres statement loads the current policy and
   snapshot together, including has_budget=false. Concurrent misses share it
   through existing single-flight machinery. Cache the resulting Disabled or
   Enabled entry, then follow the hit behavior. No Oracle, manifests, Scribe
   wait, usage calculation or request-triggered refresh is involved.
5. Failed cold database lookup: use existing retryable service-unavailable
   handling; unknown configuration is not silently assumed Disabled. A cache
   miss itself is not a rejection.

Replica refresh:

- Each one-second pull reads up to 256 dirty cached tenant keys. Its SQL must
  select by those keys WITHOUT a has_budget=true filter; otherwise off-to-on
  and on-to-off changes would be missed. Replace entries from current rows.
- Reconcile retained Disabled and Enabled keys on the 60-second target, in
  bounded batches. This recovers missed hints, including enabling a budget
  on a formerly Disabled tenant. Keep last successful entries on refresh
  failure with explicit freshness; no invented expiry-based rejection rule.
- Use existing cache-fill generation/revision fencing so an older concurrent
  load cannot overwrite an observed newer policy. Never combine a policy with
  another revision's calculated decision. Replace each tenant view atomically.
- Period boundaries are part of the cached result. A prior period's exhausted
  decision must not reject requests in the next period; use Pending until its
  matching background result arrives. Requests do not initiate that work.

These rules prevent repeated database lookups for budget-disabled tenants
without forcing every replica to store every tenant. They follow conventional
on-demand/read-through caching, with an explicit cached negative configuration
result and the already-approved batched refresh/reconciliation.

- The LISTEN connection stays open. A notification marks a tenant dirty in a
  bounded coalescing set; it does not immediately issue a query, recalculate a
  budget or start another worker. Repeated hints collapse into one pending
  tenant refresh. The worker sleeps between scheduled passes; no busy polling.
- Accounting/projection and policy-change hints are emitted at background
  batch/transaction boundaries, not per ingested row. Publish updated budget
  snapshots in bulk and send bounded invalidation hints per commit. Notifications
  are hints, not the durable data transport or one callback per usage event.
- Each replica's background pass pulls dirty snapshots in a bounded batch.
  A periodic refresh recovers dropped notifications, reconnects and coalescing
  overflow. Preserve tenant isolation even when SQL keys are batched.
- An approved single-flight cold load reads policy plus its current serving
  snapshot in one Postgres statement.
  Concurrent callers share it. The complete cache contract above explicitly
  approves this tenant-policy cache-miss/invalidation wait, without calculation.
- Cache hits check policy/budget state in memory with no SQL, object access, billing calls or
  Scribe acknowledgment waits. Existing Gateway usage keeps its current
  per-server aggregate persistence and notification flow.
- Refresh failures preserve last-known measurements and expose freshness/error
  state. An absent measurement is unknown, never zero. See the complete
  approved cache contract above for Pending/cold-load behavior; do not invent
  a staleness rejection threshold. A missing policy cannot be assumed unrestricted.

This retains approved approximate enforcement. Ingress summaries wait for
freeze/publication/delivery, and storage measurements lag. Neither the existing
60-second projector interval nor a 60-second measurement cycle bounds total
lag or overshoot. No synchronous per-request usage write is proposed to hide it.

## Approved exact snapshot payload

Exact snapshot/Usage response block approved 2026-11-30. The JSON snapshot uses
the same schema_version/spec envelope with version "1" wrapping:

```rust
pub struct IngressUsage {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub bytes: u64,
    pub measured_at: DateTime<Utc>,
    pub provisional: bool,
}

pub struct TenantPolicySnapshotV1 {
    pub policy_revision: TenantPolicyRevisionId,
    pub meter_version: u16,
    pub ingress_day: Option<IngressUsage>,
    pub ingress_month: Option<IngressUsage>,
    pub storage: Option<UsageStorage>,
}
```

Missing measurements are unknown. Fixed day/month/current-storage slots carry
no history. Shared evaluation combines these measurements with the pinned
policy to produce remaining allowance/exceeded status; do not persist another
budget-result history or duplicate Gateway live reservations. This exact shape
supersedes earlier prose suggesting arbitrary budget/result lists in the JSON.
Gateway accounting remains in its existing owner. UsageStorage's approved
shape is maintained in the Usage page contract.

## Approved snapshot schema and cleanup

Approved by the maintainer, 2026-11-30: one current row per tenant, not a row
per request, refresh, budget or accounting period. Schema/lifecycle approval
is design approval, not a production migration or implementation instruction.

```sql
CREATE TABLE wyrd.tenant_policy_snapshots (
    data_tenant_id uuid PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    policy_revision uuid NOT NULL,
    has_budget boolean NOT NULL DEFAULT false,
    next_refresh_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    lease_token uuid,
    lease_expires_at timestamptz,
    refresh_started_at timestamptz,
    refreshed_at timestamptz,
    snapshot jsonb
);

CREATE INDEX tenant_policy_snapshots_due
    ON wyrd.tenant_policy_snapshots (next_refresh_at, data_tenant_id)
    WHERE has_budget;
```

Approved tenant-row scheduling refinement (maintainer, 2026-11-30): insert this
same row at tenant creation alongside its default active policy revision.
has_budget starts false unless an operator or tenant budget applies; absent
snapshot/timestamps mean not calculated, never
zero measured usage. Update has_budget atomically with policy changes; tracking
budgets count, not just opt-in rejection budgets. A short claim transaction
selects due work with FOR UPDATE SKIP LOCKED, records a token/expiry and commits
before usage calculation. Completion publishes only for the matching live
claim and current policy revision, updates refresh scheduling and clears the
claim in another short transaction. Expired work can be reclaimed. Reuse the
existing Card-reconciliation/UsageCustody pattern, not a new generic scheduler.
This supersedes the earlier insert-on-first-calculation/minimal-index proposal.
Approved scheduler sweep (maintainer, 2026-11-30): once per second select
oldest-due tenants where has_budget and next_refresh_at <= statement_timestamp(),
subject to claim availability/expiry. Timestamps need not match; all due work
can enter a bounded batch. No per-tenant timers, fleet-wide aligned clock
buckets or wait-for-full-batch rule. Continue processing overdue work within
the approved ceilings. Claim only when an execution slot is available; no
database lock is held during calculation. The one-second scheduling interval
is distinct from the 60-second per-tenant refresh target.

Approved attempt/lease limits (maintainer, 2026-11-30): a tenant refresh attempt
has a 30-second deadline and a 120-second claim lease, matching the existing
usage-delivery worker's work-budget/lease proportions. Claim only with an
available execution slot. Do not publish after claim expiry or replacement;
discard the stale result. A failed attempt preserves the last successful
snapshot and measurement timestamp, never substitutes zero, and retries via
the due-work scheduler. Release database locks before calculation. PostgreSQL
derives lease deadlines from bound durations; no per-tenant heartbeat machinery
is introduced by this decision.

The UUID revision representation is approved with this schema; it is not
an existing implemented policy-revision contract. snapshot serializes the exact
versioned fixed-slot contract above. No prior snapshots, retired budgets or
old period results are retained inside the JSON. Gateway monetary reservations
remain in their existing owner, not this snapshot as a second live ledger.

First calculation populates the existing tenant row. Later bounded batch updates replace its snapshot;
condition publication on the still-current policy revision and refresh
ordering so old work cannot overwrite a newer view. PostgreSQL owns refresh
coordination timestamps. Use existing forced tenant RLS and operator-session
policies; lifecycle/policy owners create and configure the row, and the
background owner writes calculated snapshots. The primary key supports
individual and batched tenant lookup; the partial due-work index supports
scheduling. No JSON index is proposed.

Period rollover and budget removal replace snapshot contents rather than
append history. A tenant deletion cascades to its snapshot. Keeping an inactive
tenant's one last-known row is bounded and needs no TTL; its freshness is
explicit. Therefore no bespoke historical-row sweeper or partitioning is
needed for this table. Accounting history retains its existing separate
Bifrost retention rules.

PostgreSQL still creates obsolete row versions on updates; autovacuum must
reclaim them. Repeated updates do not mean zero physical churn. Keep snapshot
payloads bounded, transactions short, and bulk writes limited; verify vacuum
keeps up with the selected refresh/write volume before claiming an operational
bound. Reuse existing shared request limits and owner validation. Arbitrary rule-count
caps and a separate fixed-slot snapshot-size guard were withdrawn.

## Existing Gateway accounting remains separate

GatewayUsage reserves in memory before provider dispatch and settles from
attempt usage. Background work persists absolute per-server totals to
Postgres, including pending reservations, then refreshes other servers' totals
without counting its own contribution twice. Active tenants currently refresh
on a one-second cadence, retained idle tenants on ten seconds; notification
marks changed tenants due. Existing read-through behavior applies to missing
or stale shared views. Spend is not reconstructed from Scribe query history.

GatewayRecorder independently records call/attempt evidence through the outbox.
Captures/records can contribute ingress/storage bytes through existing meters.
That does not charge provider spend twice: dollars and recorded bytes are
different measured resources. Targeted budget keys and default AllowAndReport
still require the approved changes to the current Gateway owner.

## Critical integration boundaries

- Card declaration must check before creating its metadata/table/upload work.
  Card PostgreSQL metadata is not itself a new ingress byte measurement.
  Current CardEnvelope blobs have no intake identity: their content bytes
  contribute retained storage but are not currently object-content ingress.
  Approved maintainer clarification (2026-11-30): preserve this distinction.
  Card envelopes are registration/control-plane storage blobs, not ingress
  content. Their registration uses the applicable shared storage-policy check;
  do not apply an ingress-budget rejection solely because registration is a
  write operation. Do not add envelope-content intake charges or change the
  meter version for this proposal. Separate Artifact/File uploads and table
  data ingestion retain their own accounting/admission semantics. Existing
  inventory bookkeeping remains excluded from billable ingress; ordinary audit
  data keeps its existing protected recording and resource classification.
- Gate checks before canonical/native append acceptance, covering caller OTLP
  and native formats. Internal Scribe outbox producers bypass Gate, so their
  owning operations also need admission integration.
- Uploads need checks before issuing new transfer authorization, including
  multipart/local transfer and internal put_file entry points. Completion must
  still record bytes already accepted; rejecting inventory afterward is wrong.
- Verification, Gateway and other async producers check when new work is
  admitted. Accepted result/capture/accounting writes must be allowed to drain.
- Reads, authorized deletion, policy administration, maintenance, recovery and
  required audit/accounting recording remain available. Rejection exemptions
  are trusted capability context, never caller-supplied bypass flags. Exemption
  from rejection does not automatically exempt a row from existing metering.

## Read-only worker inventory

Paths in this table are relative to crates/wyrd/wyrd-server/src unless fully
qualified. This inventories ingress/spending/storage and recovery paths; it
does not claim tenant membership policy is an ingress dimension.

| Family | Existing boundary/source | Required integration or exemption |
|---|---|---|
| Native/Flight ingestion | crates/vala/vala-bifrost-redux/src/gate/mod.rs:1181 dispatch_native_frame | Check before accepting new frames; existing persistence meter records logical values |
| HTTP/gRPC OTLP | http/otlp.rs, grpc/otlp.rs converge on Gate dispatch_canonical at gate/mod.rs:1096 | One shared Gate integration, not rules in every decoder |
| Card declaration/table creation | components/cards/service.rs:776 declare_card; bifrost/service.rs:58 | Check new declaration before register_table/write/upload grants; allow accepted replay/reconciliation |
| Card envelope blob | components/cards/service.rs:3445 write_card_blob | Retained storage already measured; intake is None, so content is not currently ingress |
| Artifact/File public uploads | crates/wyrd/wyrd-storage/src/service.rs:292 init_upload, :473 upload_part_url, :806 upload_local_blob | Shared check before new transfer authorization; existing signed URLs remain usable until expiry |
| Upload completion | components/storage/routes.rs:316 completed_file, :351 completed_card_file | Finish authoritative inventory/intake accounting after accepted bytes; no late rejection |
| Internal File output | verification/hosted/publications.rs:222; shared storage service.rs:686 put_file | Covers internal writes; admitted verification outputs and async inventory must finish |
| RUM events | components/rum/service.rs:455 ingest, :550 stage | Check before staging ScribeWrite::Rum; this bypasses Gate |
| RUM source maps | components/rum/service.rs:602 upload_source, :652 object write, :765 inventory | Check before new object write; stable intake records accepted bytes; deletion remains usable |
| Gateway invocation/fallback/internal calls | components/gateway/invocation.rs:673 admit_call; ledger.rs/usage.rs | Shared policy semantics through existing ledger before candidate dispatch, not only public routes |
| Gateway provider batch/file actions | components/gateway/batches.rs:874 call and upload/create/retrieve/cancel | Governed invocation already shared; distinguish new work from cancellation/recovery before applying rejection |
| Gateway capture | components/gateway/capture.rs:929 ObjectFacts, :986 writes | Check at original work admission; preserve required recording and inventory after execution |
| Verification direct/queued/scheduled/PR | components/verification/service.rs:612 execute, :907 enqueue; verification/scheduler.rs:841; components/github/pull_requests.rs:742 | Check before durable new-work handoff, not first in submissions.rs:247 after input ACK; preserve independent engine |
| Verification outputs/state | verification/runner.rs:1874, state.rs:455, evidence.rs:209, approvals.rs:124 | Drain accepted results/checkpoints/terminal/recovery records; existing meters account for rows |
| Audit/profiles/server telemetry/PR receipts | scribe_outbox.rs:221–405; query/service.rs:278; components/platform/telemetry/writer.rs:95; components/github/delivery.rs:571 | Must not fail permissions, reads or settlement because recording encounters a quota; metering classification unchanged |
| Usage projection | components/usage/projector.rs:154; usage_source in Bifrost usage.rs:168 | Exempt from rejection and recursive metering; existing usage table and SYSTEM_OWNER exclusions |
| WAL replay/publication/compaction/deletion/retention/sweeper | Existing Bifrost/storage maintenance owners | Let accepted data drain and cleanup run; no blanket raw object-store/Scribe quota guard |

The approved optional member_limit remains a tenant account/provisioning policy,
using the existing membership owner and its cardinality semantics. Integrate
components/principals/accounts.rs create_user/invitations and auth provisioning
at that owner. Tenant membership is neither group membership nor accepted
ingress, and is not measured by the byte-budget worker.

## Evidence

- architecture/bifrost-design.md: Ingress accounting.
- crates/vala/vala-bifrost-redux/src/usage.rs: usage_source/metered object intake.
- crates/vala/vala-sql/src/queries/usage.rs: UsageDeliveryRow, claim, complete.
- crates/wyrd/wyrd-server/src/components/usage/projector.rs: delivery lifecycle.
- crates/wyrd/wyrd-server/src/components/usage/service.rs: current report/storage.
- crates/wyrd/wyrd-server/src/components/gateway/usage.rs: current monetary cache.
- crates/wyrd/wyrd-server/src/components/gateway/owner.rs: listeners/lifecycle.

Verification must exercise real entry paths, bypass/recovery paths, failed
admission, successful accounting, delivery retries, period changes, bootstrap,
deletion refresh, replica convergence and zero added SQL on cache hits. Reuse
existing owners' journeys and fixtures; no new harness or benchmark.

## Operator and tenant composition — approved 2026-11-30

Operator-owned rules and tenant-editable rules are stored separately using the
same policy types. Tenant writes cannot mutate operator rules. Evaluate both
sources: an applicable explicitly configured Reject rule from either source can
deny admission; AllowAndReport in one source does not override Reject in the
other. Derive has_budget from either source having a budget, not solely tenant
preferences. Disabling the last tenant budget excludes the tenant from budget
refresh only when no operator budget applies. Changes from either source must
advance the existing effective revision and use the existing atomic activation,
claim fencing, background refresh and cache invalidation flow. Reuse measurements
for matching accounting periods. Do not introduce a second worker or fleet
coordinator. Keep the existing public TenantPolicyRevision.document contract;
operator sources are separately protected internal records. The effective revision
pins both sources for cache evaluation. Updating either source preserves the other
and atomically advances that revision with has_budget/claim/refresh state. Internal
table factoring is implementation-owned, not another public schema decision.
