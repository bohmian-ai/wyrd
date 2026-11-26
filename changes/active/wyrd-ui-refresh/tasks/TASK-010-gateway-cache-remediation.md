---
id: TASK-010
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 5
obligations: [REQ-017, REQ-018, REQ-019, REQ-030]
start_after: []
review_after: []
parent_task: TASK-005
remediates: [N3, N4, N5, F4, F2, N1a, N1b, N1c, N2, F5, F7]
---

# Gateway cache fills and coordination metadata

## Outcome and scope

A valid first Gateway request waits for shared metadata preparation and then
continues without a client retry. Subsequent hits use memory. Committed changes
invalidate or refresh that memory across replicas. Exhausted quotas, revoked
access, real dependency failures and expired deadlines retain their refusals.
Postgres retains coordination aggregates and routing metadata; it records no calls.

Implement N3, N4, N5, F4, F2, N1a–c, N2, F5 and the F7 projection/read caching
from [the accepted diagnosis](../review/gateway-diagnosis/r2-report.md), subject
to the three 2026-11-26 Gateway caching/storage/TASK-010 maintainer rulings at
the end of [the implementation plan](../implementation-plan.md) (`:532–534`). Those rulings
override the report's proposed Bifrost quota projection and batch mutation
worker. Keep `gateway_usage_windows` and `gateway_usage_concurrency` in Postgres;
replace call-linked monetary rows with per-server period totals. Keep existing
batch metadata mutations and claims. Do not add a durable command boundary.
F6 price-version immutability belongs to TASK-005; no price-version write changes,
new analytical projections, UI redesign, benchmark, public API or SDK expansion.

Existing integrated Gateway code supplies every input; there is no scheduling
dependency on a new task. Coordinate shared files with TASK-005, particularly
`service.rs`, `queries/gateway.rs` and migrations. You are not alone in the
codebase: preserve other tasks' edits. Commit/push/review initiation remain
maintainer-owned. Follow `changes/spec-driven-development.md` and
`changes/implementation-execution.md`; scenarios define coverage, not a required
RED/GREEN cycle per row. Add actual evidence to the closure table below.

## Existing owners and implementation decisions

All citations below are repository-relative, with these prefixes:

| Prefix | Directory |
|---|---|
| G | `crates/wyrd/wyrd-server/src/components/gateway/` |
| H | `crates/wyrd/wyrd-server/src/components/auth/` |
| A | `crates/wyrd/wyrd-auth/src/` |
| Q | `crates/wyrd/wyrd-sql/src/queries/` |
| M | `crates/wyrd/wyrd-sql/migrations/` |
| E | `crates/wyrd/wyrd-gateway/src/` |

### Shared cache machinery and lifecycle

Extend `G/snapshots.rs::GatewaySnapshots`, not a parallel Gateway cache service.
Its `Load`/`Participant` already provide shared `OnceCell` completion and
last-participant cancellation cleanup (`:52–124`); `share` joins, fills and
retires loads (`:296–311`); `invalidate`, `reset` and `watch` supply generation
fences and listener recovery (`:479–537`). Generalize those existing private
load/participant definitions over key and result only as needed by the concrete
slots below. Maintainer correction (2026-11-26): move that machinery once into
`crates/shared/wyrd-runtime`, which `wyrd-auth` and `wyrd-server` already depend
on, and route `GatewaySnapshots`, the authority cache, the API-key exchange, the
catalog and every slot below through it; no copy anywhere. Its race,
cancellation and failure-sharing tests live once on that owner; each cache adds
only behavior tests (cold miss loads once, hit issues no SQL, a notification
makes the next read current, plus its item-specific rule). Do not introduce a cache trait, framework, dependency,
new lifecycle owner or server import into `wyrd-auth`.

Keep configuration and prepared credential data in `GatewayTenantSnapshot`
(`E/snapshot.rs:27–71`). Put independently changing usage readiness, attribution
answers and bounded batch row/page slots in `GatewaySnapshots`' existing tenant
entries, rather than copying large batch lists into every immutable configuration
snapshot. Slot keys/results are concrete: tenant usage readiness; Card UID →
`Option<CardKind>`; file UUID → `Option<GatewayBatchFileRow>`; batch UUID →
`Option<GatewayBatchRow>`; list key → `Vec<GatewayBatchRow>`. List keys contain
cursor, requested SQL limit and sorted/deduplicated deployment/model/open-except
filters, including the distinction between absent and empty open-except.
Retain the existing 4,096 tenant bound; bound each tenant's Card/row/page slots
at 4,096 entries with the installed LRU dependency. Eviction is a read-through
miss, never an unavailable response. Do not evict unflushed usage or running
work to enforce a metadata bound (`G/usage.rs:231–238,322–337`).

Each slot checks memory, joins its keyed load, rechecks memory inside the
initializer, reads only on an actual miss, then fills under its generation.
No synchronous mutex crosses an await. Share failures with current waiters,
retire failed loads and let a later request recover. One cancelled waiter must
not cancel peers; the last cancelled waiter leaves no abandoned load entry.
Never fill an invalidated slot from an older load. After supersession, join a
current load within the original deadline. Cache a genuine absence as an
`Option`, not a fabricated storage error; inserts must invalidate negative hits.

Extend `G/owner.rs::Gateway::refresh_worker` (`:172–202`) and
`GatewaySnapshots::watch` with the notifications specified below. Reuse
`WyrdPostgres::listener(...).watch` and existing reload wake/drain behavior.
Track liveness/generation for each relevant domain; disconnect/reconnect clears
its reusable slots and queues retained keys for reconciliation. Healthy misses
can still read through while a listener reconnects; lack of subscription alone
must not fail a valid request. Requests retain cancellation/deadline bounds.
Notifications contain identifiers only and are hints, not trusted grants or
usage values. Malformed payloads invalidate the affected domain conservatively.

### N3 — Shared usage read-through before local admission

`G/usage.rs::GatewayUsage::admit` currently wakes recovery and returns 503 for
missing/stale shared state (`:348–370`). `G/ledger.rs::GatewayLedger::admit`
already identifies covered charges and skips uncovered work (`:491–534`).
Add asynchronous readiness immediately before the existing atomic memory
admission, only when a limit/budget covers the selected plan. Change
`GatewayLedger::admit`, `G/invocation.rs::admit` (`:1188–1191`) and its call at
`:825` to await that readiness through `GatewaySnapshots`. Preserve the same
plan filtering and all-or-nothing local charge; recompute the minute/period if
waiting crosses a boundary. Do not allocate a second logical reservation on a
readiness retry.

The usage slot is single-flight per tenant and joins both foreground misses
and notification/background refresh. Reuse `GatewayUsage::sync`'s existing
tenant serial guard (`G/usage.rs:650–665`) and `batch`/`apply` (`:550–637`), with
a freshness recheck after acquiring the shared load. A fresh hit enters the
local admission lock without SQL. A missing/stale view waits for one successful
load/commit, fills, and retries the memory decision. Read the coordination
tables specified under F4, not Bifrost. Real storage failure remains the existing
mapped `WyrdError`; pending-capacity pressure remains distinct from a miss.
Exhausted limits/budgets still deny before dispatch and charge nothing.

Use the invocation's one absolute deadline for all preparation and admission.
Currently unbound requests start it after snapshot preparation
(`G/invocation.rs:743–757`); establish it before preparation, preserving an
earlier caller-supplied bound, and include new waits in that same deadline.
For public ingress, establish the bound in
`G/ingress.rs::GatewayIngress::authenticate` (`:132–166`) from the existing
`G/routes.rs::PUBLIC_CALL_TIMEOUT` used by protocol requests
(`G/ingress.rs:48,501,618,780`). Bound the authentication/root-selection future
there, carry that Instant in the existing `IngressClock` request extension,
and pass it through protocol handlers to `GatewayInvocation::bounded` (`:367`).
Extend `G/telemetry.rs::IngressClock` (`:145–170`) with the deadline rather than inventing
a second request-context type. Internal invocations establish their bound
before snapshot preparation from their supplied timeout/earlier bound.
Expiration uses existing `GatewayDeadlineExceeded`, releases uncommitted holds
and dispatches nothing. Do not restart timeouts when joining a successor load.

### N4 — Join remote secret preparation

`GatewaySnapshots::load_through` deliberately omits remote KMS and refuses
unprepared snapshots (`G/snapshots.rs:266–277`); `reload` already supplies the
facade in background (`:362–385`). `G/service.rs::load_snapshot` commits before
opening secrets (`:1189–1204`), while `credential_snapshot` currently reduces
open failure to absent secret plus retryability (`:1254–1276`). Extend these
owners, and the selected credential resolution in `G/invocation.rs::route` /
`E/engine.rs` dispatch (`:898–946`), rather than adding a request-owned KMS path.

Keep a two-stage tenant fill: shared SQL/config load publishes usable metadata
and already usable credentials; shared background preparation opens remaining
managed secrets after that transaction closes. Reuse the tenant participant
load and reload worker for preparation, with completion tracked by credential
name and snapshot generation. Completion is `pending`, prepared secret, or the
existing mapped dependency/configuration error; extend existing credential
snapshot/source state to retain that result instead of losing the real error.
A small completion state is necessary because the current boolean cannot
distinguish work still running from a completed KMS failure.

A route needing a pending credential joins that tenant preparation and waits
for that credential's completion, then uses the prepared current snapshot.
Publish each credential's completion independently; a route using an already
usable credential does not wait for unrelated remote secrets. Apply the same
rule to later fallback candidates when they need a credential. A tenant reload
and concurrent requests share the work, including on eviction. Fence completion
against credential/config invalidation; never install an old decrypted secret.
Preserve existing credential assignment checks and secret scrubbing. A real
KMS failure reaches the caller through the existing credential/KMS error mapping;
do not translate it into “preparation pending”, successful empty secret, or an
infinite retry. Retain background reconciliation for retryable failures.

### N1b / N5 — Current authority at a shared revision

Extend `A/authority.rs::AuthorityCache`, its `acquire`, `reload`, `authorize`
and `confirm` (`:524–527,576–645,719–763`). Add tenant-keyed in-flight
`Arc<OnceCell<Result<Arc<TenantAuthority>, WyrdError>>>` participation using
the same short-lock/join/drop pattern as snapshots. This stays inside the
existing auth owner; no new auth cache struct or dependency on the server.
Cold acquisition, token-predates reload and confirmation-triggered reload all
join it. Recheck both cache usability and the token-predates condition after
joining, so serialization does not turn into repeated sequential SELECTs.

Keep the observed revision/generation fence in `Entry::usable` and `install`
(`A/authority.rs:469–505,656–678`). When install is superseded, retire the old
load and retry/join at the current fence, then authorize the token against that
result. Never return `AuthorizationUnavailable("reload_superseded")` for this
normal race. Actual authority load failure retains its mapped unavailable;
actual revocation retains the existing unauthenticated/permission denial.
Keep these futures cancellable: the Gateway ingress timeout above bounds
authorization as well as exchange/root selection, and dropping its waiter
releases participation without cancelling peers. Existing non-Gateway callers
retain their caller-owned timeout/cancellation; add no global auth timeout
policy. No retry count substitutes for the caller's deadline.

Reuse `H/state.rs::ServerAuth::refresh_worker` (`:125–152`) and
`wyrd_authorization`, payload `<tenant UUID>:<revision>`. Its committed emitter
is `Q/auth/role_bindings.rs::advance_authorization_revision` (`:68–81,302`),
not a missing trigger. Keep the two-second confirmation recovery and five-minute
freshness ceiling (`A/authority.rs:39–45`); do not renew freshness on requests.

### F2 — Root graph and unrestricted Card attribution

The bearer selector opens SQL on every unresolved root
(`H/principal_extractor.rs::select_root:86–105`), and
`A/card_scope.rs::resolve_workload_scope` reads the root/descendants
(`:56–115`). Extend the existing auth `AuthorityCache` with bounded
tenant/root → `Option<Arc<CardRefScope>>` metadata slots and independent Card generation,
loading through the existing resolver with no principal restriction. The auth
owner currently has no reusable root-graph slots (`A/authority.rs:469–527`);
adding fields/methods there is sufficient, so no second cache owner is needed.
Bound root entries at 4,096 per retained tenant with LRU eviction and tenant/root
participant flights; absence becomes the existing per-request root refusal,
while traversal/storage errors are shared only with current waiters, not cached.
Keep the walk, cycle/depth/member bounds and exact-version UIDs at their current
owner. Change `A/issuance.rs::select_request_root` (`:427` onward) and the
extractor to consume the cached graph, then apply each request's workload-family
restriction, signed ceiling, delegation intersection and audit separately.
Retain transactional resolver use for issuance paths that already own a grant
transaction; do not cache a principal's authorized result as tenant metadata.

For unrestricted attribution, route
`G/invocation.rs::is_observation_target` (`:1163–1178`) through the Card-kind
slot in `GatewaySnapshots`. Store only existence/kind, not a permission verdict.
Preserve the current `kind.is_observation_target()` semantics; do not add an
active-status requirement to this path. Scoped callers still use signed scope;
rootless family-restricted callers still fail before provider dispatch
(`G/invocation.rs::attribute:1133–1155`). Unknown/foreign roots remain
indistinguishable; registry failure keeps its current error.

Listen to existing `wyrd_verification_target` in auth and Gateway snapshot
lifecycle, reusing payload `<tenant UUID>|<card UID>` for Card changes.
Existing `cards_notify_verification_target_update` covers status/version/spec
changes and `cards_notify_verification_target_delete` covers deletes
(`M/20261021000000_verification_target.sql:89–111`). On any Card notification,
clear that tenant's root graphs (a descendant may belong to many roots), Card
kind slots and rooted exchanged tokens; generation-fence in-flight fills.
Handle the channel's tenant-only principal messages by conservative tenant
invalidation. Add only missing INSERT coverage: a new
`cards_notify_verification_target_insert` AFTER INSERT trigger emits
`NEW.data_tenant_id::text || '|' || NEW.card_uid::text` on that same channel,
using a pinned empty search path. Do not call the OLD-only existing function
on INSERT. No new Card notification channel or graph traversal implementation.

### N1a / N2 — Shared exchange and committed eviction

Extend `G/api_keys.rs::GatewayApiKeys::reuse_or_exchange`, `get`, `insert`
and `CachedToken` (`:42–71,141–208`). Keep `entry`'s existing SHA-256 of key
plus optional selected root (`:162–172`) as the single-flight key. Reuse the
generalized snapshot participant machinery, retaining one exchange result
for all concurrent identical misses. Each waiter verifies the shared minted
token and performs its own current-authority authorization and call audit
(`:123–126`); never share a principal or permission decision. Different keys,
roots and rootless selection remain distinct. Share exchange failure with
waiters, then remove the failed flight. An expired minted token must be
reissued, never forced into the hit cache.

Associate successful entries with the verified token's tenant and selected root.
Wire the existing authorization listener callback in `H/state.rs:135–140` to
invalidate that tenant's exchanged entries as well as authority. Wire Card
notifications above to evict all rooted entries for the named tenant. On
malformed notification or listener reset, clear affected reusable entries.
Capture an invalidation generation before starting an exchange, including a
global generation for flights whose tenant is not yet known; a raced result
cannot be installed or served as the refreshed entry. Rejoin/re-exchange under
the current generation and reauthorize within the original deadline.

Reuse `wyrd_authorization` and its revision emitter; credential revocation
already advances it (`Q/auth/api_keys.rs:27–37`), as do the credential issuance
owners (`Q/auth/service_accounts.rs:407,459`). Scope/binding mutations use
`advance_authorization_revision` at their existing transaction boundary
(`Q/auth/role_bindings.rs:1–5,68–81`). Preserve those emitters; add no credential
trigger, mutation API or invalidation on last-used activity. Tests change scope
through existing binding/account APIs and change credentials by issuing/revoking
them, rather than inventing an in-place key-ceiling edit surface.
Keep `min(token expiry, exchange start + 60 s)` as a ceiling
(`G/api_keys.rs:34–48,153–158`), never a sliding TTL or the propagation mechanism.

### N1c / F5 — Catalog and usage change propagation

`G/catalog.rs::GatewayPriceCatalogs` already owns active/weak pinned revisions
(`:38–60`); `pinned` drops its lock before loading (`:121–153`). Keep that owner
and data shape. Add revision-keyed flights using the snapshot participant
mechanism, shared across tenants; recheck active/weak memory after joining.
Retain immutable held Arcs and weak eviction. Missing stored revision remains
`None`, actual read/parse failure keeps its error, and failures do not poison
future loads. No HTTP catalog fetch occurs on a request path.

Add migration function `platform.notify_gateway_catalog()` and trigger
`gateway_price_catalogs_notify_gateway_catalog` on
`platform.gateway_price_catalogs`: AFTER INSERT OR
UPDATE, notify `wyrd_gateway_catalog` with `NEW.revision` when a revision is
inserted or its `fetched_at` changes. Define the trigger function with
`LANGUAGE plpgsql SET search_path = ''` and fully qualified objects, without
SECURITY DEFINER. No document bytes in the payload. Existing
`Q/platform/gateway_prices.rs::put_gateway_price_catalog` inserts/upserts
freshness (`:33–49`) and latest selection orders by fetched time then revision
(`:63–72`), so that trigger covers current writers at commit. The snapshot
listener lifecycle queues a coalesced active-catalog reload through
`GatewayPriceCatalogs::adopt_latest` (`G/catalog.rs:234–257`), not a source fetch
or blind adoption of the payload. Reuse a singleton flight for latest metadata;
all pinned document reads still join revision flights. Do not invalidate held
immutable pins. Keep periodic source refresh and reconnect adoption.

For usage, add `wyrd.notify_gateway_usage()` and AFTER INSERT/UPDATE/DELETE
triggers named `<table>_notify_usage` on
`wyrd.gateway_usage_windows`, `gateway_usage_concurrency` and the F4 spend table.
Channel `wyrd_gateway_usage`, payload `<tenant UUID>|<server UUID>` from NEW
or OLD on DELETE; UPDATE emits only when the stored row differs. Define the
function with the same pinned empty search path and invoker security. Use the
existing listener/watch pattern under `GatewaySnapshots`; remote changes mark
that tenant's shared view dirty and wake its shared reload. Own-server
notifications need not invalidate its just-applied committed result. Reads sum
other servers and retain local unflushed totals. A notification during a read
fences that fill and schedules another load. Reconnect marks retained shared
views stale and reloads; keep scheduled refresh/lease renewal.

Separate read-only reload of the shared view from publishing local aggregates
inside `Q/gateway_admission.rs` / `GatewayUsage::sync`. Notification-driven
reads must not rewrite rows or renew leases and generate a notification loop.
Only dirty publication or scheduled lease renewal writes. Listen for commits,
never publish usage values in NOTIFY and never substitute the report's proposed
Bifrost usage source.

### F4 — Per-server spend totals and migration

`Q/gateway_admission.rs` appends call-linked JSON and scans it for spend
(`:141–148,189–206`); `G/usage.rs::Batch`, `batch`, `apply`, `sync`
(`:277–289,550–697`) feed it. Replace `GatewayUsageEntry` and the write's
`entries` with aggregate spend rows. Extend existing `GatewayBudgetSpend` for
typed subject/period/decimal values rather than adding another SQL ledger type.
Use existing `budget_key` (`G/usage.rs:154–176`) for in-memory lookups.

Add one forward migration, after the latest migration at implementation time,
with this precise schema/specification (do not edit an applied migration):

```sql
CREATE TABLE wyrd.gateway_usage_spend (
    data_tenant_id uuid NOT NULL REFERENCES platform.tenants(data_tenant_id),
    subject jsonb NOT NULL,
    period_start timestamptz NOT NULL,
    period_end timestamptz NOT NULL,
    server_id uuid NOT NULL,
    spend numeric NOT NULL CHECK (spend >= 0),
    PRIMARY KEY (data_tenant_id, subject, period_start, period_end, server_id),
    CHECK (period_start < period_end)
);
```

SQL keys the actual budget subject and period, avoiding a second canonical
JSON-text contract. Rust derives its existing `budget_key` from the typed
subject/start/end returned by SQL. Enable and FORCE RLS; copy both tenant
isolation predicates and the operator policy from
`M/20261111000000_gateway_usage_contributions.sql:29–35`.
No call/reservation/attempt IDs, per-call JSON, pricing FK, per-call timestamps
or monetary-event rows. Spend is exact decimal (`GatewayCost` ↔ numeric), never
floating point; period bounds remain domain dates, while pruning/leases use
`statement_timestamp()`. Extend the existing bulk UNNEST upsert style
(`Q/gateway_admission.rs:104–116`): conflict on the primary key replaces
`spend = EXCLUDED.spend`; it never adds, takes a maximum, or overwrites a
different server. The total may decrease when a reservation settles below its
hold. Shared spend SELECT groups subject/start/end and sums `spend` for
`server_id <> this_process`, with `period_end > statement_timestamp()`;
admission/status add this process's entire current total exactly once.

In `G/usage.rs::TenantUsage`, retain one absolute total per budget key plus
in-flight reservation ID → `(budget key, reserved/current cost)` only in
memory. Admission adds the reserved amount to the local total; first settlement
adds the signed difference `actual - reserved` and removes the in-flight entry.
A duplicate settlement changes nothing. Settled spend stays in the period total
after its reservation is removed. Remove old `acked` subtraction: SQL now
excludes this server, unlike the old all-server spend query. Batch snapshots
carry absolute spend totals and a local dirty generation; a commit acknowledges
only that captured generation. Settlement during a flush remains dirty and is
published by the next flush. Retain tenant sync serialization and use the latest
absolute batch after an uncertain commit; replay replaces totals once.
Retain bounded pending-work pressure: reuse `PENDING_ENTRIES` (4,096) for live
reservation/dirty work tracking, with settled SQL event buffers removed. Do not
allow the aggregate conversion to create an unbounded in-flight reservation map
or to reinterpret capacity pressure as an empty-cache failure.

Keep full reserved cost for unsettled work and unknown billed cost
(`G/ledger.rs:361–365`). Unknown analytical cost remains null in Bifrost.
Keep unbilled release, streams, cancellation and normal drain behavior.
`G/owner.rs::drain` waits tracked work then usage persistence (`:219–230`);
`GatewayUsage::drain` must wait until every changed aggregate commits, bounded
by the caller's existing drain deadline. Do not drop local totals merely
because all reservations settled, or evict/reset a process contribution and
later overwrite it with zero in the same period. Prune closed periods only
after no live reservation can update them and their dirty state is flushed.
Process-crash loss remains the existing approximate-quota limitation, not a
new crash-safe ledger requirement.

Change `G/ledger.rs::reservation` / `settlement` (`:712–790`) to hand memory
identity/cost to usage without a SQL entry. Keep the existing accounting facts
in `Accounted.entries` and `G/capture.rs` → `G/invocation.rs::capture`
(`:1329–1348`); per-call cost already reaches Bifrost. Do not introduce another
analytical table or duplicate call/attempt costs.

Migration cutover is drained, not mixed-writer: stop admission on old replicas,
finish/drain their tracked work and flush usage, then apply migration before
starting aggregate-only servers. Within the migration transaction, fold each
tenant's existing unfinished budget periods using the old SPEND_SQL rule:
join creation/settlement by reservation ID, charge settled actual or otherwise
full reserved cost, and group by subject/start/end. Seed one aggregate per
group under reserved migration server UUID
`00000000-0000-0000-0000-000000000001`; it is never a runtime server identity.
The backfill SELECT extracts `subject` as jsonb and casts stored `period_start`
and `period_end` to timestamptz; it groups by tenant and those three fields,
using the creation/settlement JSON paths in `Q/gateway_admission.rs:189–206`.
Its INSERT supplies the reserved server UUID and the summed numeric cost;
there is no text-key conversion or new migration runner. Preserve total spend
across cutover; no historical repricing. Retain already-existing Bifrost call
facts; do not copy SQL history into a second store.

Then explicitly drop the obsolete `wyrd.gateway_admit(uuid,uuid,timestamptz,
timestamptz,timestamptz,jsonb,jsonb)` and
`wyrd.gateway_settle(uuid,uuid,timestamptz,timestamptz,timestamptz,jsonb,jsonb,boolean)`
functions, whose bodies still append entries
(`M/20261023000001_gateway_admission_statements.sql:28–35,124,141–149,177`;
replacement admit body in `M/20261111000001_gateway_usage_overlap.sql`).
Drop `wyrd.gateway_accounting_entries` with ordinary DROP TABLE, not CASCADE.
Its indexes and its outbound composite pricing FK disappear with the table
(`M/20260924000000_gateway_administration.sql:141–175`); do not add an aggregate
FK to pricing or alter TASK-005's immutable price history. Update the old
rolling-ledger tests in `wyrd-sql/tests/integration/pg_gateway_usage.rs:43–90`
to exercise the supported aggregate cutover/two-server invariants; preserve
their tenant and no-double-count assertions. No compatibility writer or shim.
Existing window/concurrency tables remain intact. Include the drained upgrade
procedure with the task's implementation evidence; do not claim mixed-version
rolling compatibility after removing the old ledger.

### F7 — Projected batch metadata with cached reads

`G/batches.rs::public_batch` rewrites IDs and otherwise passes through the
provider object (`:162–174`); `file_content` consumes output/error IDs
(`:734–745`), `settle` consumes id (`:571–578`), and `list` consumes stored
objects (`:676–680`). Store exactly these provider members in `batch`:
`id`, `object`, `status`, `input_file_id`, `output_file_id`, `error_file_id`.
Keep string/null values only; id must match the bound upstream ID. `object`
and `status` preserve the list's batch identity/lifecycle projection; public
id/input id still derive from Wyrd row IDs. Missing optional members remain
absent. Do not persist request counts, usage/cost, errors arrays, arbitrary
metadata, provider extensions, request/response bodies or other whole-object
fields. Existing row columns retain request digest, model/deployment, file ID
and upstream batch ID; the create claim remains authoritative.

Change `G/batches.rs::record`, `settle`, `refresh` (`:571–578,813–837,940–955`)
and `Q/gateway.rs::record_gateway_batch` / `RECORD_BATCH_SQL`
(`:609–614,764–776`) so every write passes through one allowlist projection.
Reuse `GatewayBatchRow.batch`'s JSON shape; no new public batch DTO is necessary.
Enforce the same projection at the SQL writer, so a caller cannot bypass it.
Add migration UPDATE of existing non-null objects using `jsonb_each` +
`jsonb_object_agg` restricted to the six keys and string/null types, defaulting
to `{}`; leave pending NULL rows NULL. Add a CHECK requiring non-null objects
to be JSON objects containing only those keys/types and an `id` equal to
`upstream_batch_id`; retain the existing pending/object null equivalence
(`M/20260924000002_gateway_batches.sql:35–54`). Existing valid bound rows derive
their id from `upstream_batch_id` during backfill. No full-object copy remains
in Postgres. Fresh create/retrieve/cancel can still relay the live provider
response through `public_batch`; list returns the stored six-field metadata
projection. Preserve existing Bifrost capture policy, without a new capture
guarantee or mandatory analytical field retention.

Replace `file_row`, `batch_row` and list SQL reads
(`G/batches.rs:905–932,649–660`) with the snapshot slots defined above.
`gateway_batch_by_request` inside `claim_and_settle` (`:513–525`) stays in the
claim transaction: an idempotency mutation must not trust cached ownership.
Cache metadata rows/pages, never the caller's permission verdict. Preserve SQL
filter-before-limit, `limit + 1`, descending cursor semantics and per-request
audited `decide` (`Q/gateway.rs:597–604,739–754`; G/batches.rs:637–678).

Add AFTER INSERT/UPDATE/DELETE triggers on `gateway_batches` and
`gateway_batch_files`, named `gateway_batches_notify_snapshot` and
`gateway_batch_files_notify_snapshot`, reusing `wyrd.notify_gateway_snapshot()` and
`wyrd_gateway_snapshot` with the tenant UUID payload
(`M/20261023000000_gateway_snapshot_notify.sql:9–37`). Invalidate that tenant's
batch/file/page slots at commit and generation-fence in-flight fills; allow
the existing config reload mechanism to coalesce the broader tenant signal.
The writing replica invalidates its slots after a successful commit too, so it
cannot return its own stale negative/page hit before listener delivery. Pending
claim, creation completion, refresh/cancel and file deletion all participate.
Unchanged projected metadata need not issue an UPDATE; a changed projection
still commits normally. Never use a hit to skip current authorization or
provider refresh where the endpoint promises refresh. Preserve pending-create
conflict and ambiguous-dispatch recovery; genuine storage/provider failures
retain their errors, and missing resources retain GatewayResourceNotFound.

## Cohesive implementation order

Each increment must compile and pass its focused tests before the next. Keep
schema and every changed caller/test in the same increment when they depend
on one another; do not introduce temporary compatibility code.

1. Generalize the existing snapshot participant machinery only for its actual
   consumers; implement authority coalescing/current-revision retry and API-key
   exchange coalescing. Prove cancellation/failure cleanup inline and authority
   fencing against real Postgres.
2. Add Card INSERT coverage, auth root slots, snapshot attribution slots and
   token invalidation wiring. Complete listener reset/notification fencing and
   prove rooted/unrestricted ingress plus committed credential/scope changes.
3. Join remote preparation and move the one request deadline before new waits.
   Prove cold remote-secret success, independent usable credentials and true
   KMS failure/deadline behavior.
4. Add the spend migration and aggregate writer/local accounting changes
   together, including obsolete function/table removal and test adaptation.
   Preserve windows/concurrency, retry, settlement and drain; prove migration
   conservation before switching N3's read-through onto that owner.
5. Add N3 readiness and catalog/usage notification propagation, reusing the
   shared slots; retain reconciliation. Prove first-call success, warm zero
   SQL, cross-tenant revision coalescing and two-replica convergence.
6. Add batch projection/backfill/check/notifications and snapshot row/page
   read-through together; prove pagination, invalidation, routing and claims.
   Run the final focused set and reconcile every closure row.

During implementation, correct only the superseded cache-miss refusal and
call-linked SQL statements in `architecture/wyrd-design.md`'s Gateway quota
section (`:1185–1211`) to reflect these explicit maintainer rulings, while
preserving approximate enforcement and failure/drain limits. No broader
architecture rewrite. Apply `crates/wyrd/wyrd-sql/AGENTS.md`: TenantConn/
OperatorPool, caller-owned commits, FORCE RLS, immutable forward migrations.
Changed Rust items need rustdoc and fallible-item `# Errors`; use owning
WyrdError mappings, no compatibility shims, `#[allow]` or `#[ignore]`.

## Ordered acceptance and execution evidence

The table is the single closure/evidence record, one row per scoped diagnosis
item. All `gateway_cache_*` names below are **new tests to add**, not claims
that tests already exist. Test locations use existing targets/modules. Inline
pure tests need no credentials; Postgres tests live in `pg_tests` or `pg_*`;
user-visible success/refusal is proved through a real SDK/HTTP client →
WyrdTestServer + repository Postgres → client, with local provider/KMS fixtures.
Use barriers/notification counters to order races, not sleeps or host load.
For every row record final assertion locations, commands/results and material
limits here; no test/build has been executed to author this task.

| Item | Named test and tier/owner | Starting state, action and assertion | Expected result / execution evidence |
|---|---|---|---|
| N3 | `gateway_cache_usage_read_through` — journey, Rust SDK `gateway_inference/status.rs`; `gateway_cache_usage_coalesces` — `G/usage.rs::pg_tests` | Empty, evicted and stale shared views; simultaneous permissive quota-covered calls block the first load, then release it. Inspect provider dispatch and the next hit. Repeat with already exhausted limit/budget and expired deadline. | One shared load per tenant; valid calls succeed first try; next hit zero SQL; exhausted calls deny without dispatch/charge, expired waiter dispatches nothing. Closed: `gateway_cache_usage_read_through` (SDK journey) two simultaneous cold covered calls under a 2/min limit return (200, 200), the third 429, and a restarted cold server answers 429 with upstream count 2; `gateway_cache_usage_coalesces` (pg) one shared usage read, next hit zero SQL. PASS. |
| N4 | `gateway_cache_remote_preparation` — journey, `wyrd-testing/tests/gateway/resilience.rs`; `gateway_cache_preparation_completion` — inline `G/snapshots.rs::tests` | Cold/evicted snapshot and healthy delayed remote managed-secret open; concurrent calls join. Another route has a usable credential. Then true KMS failure, notification during open, waiter cancellation and deadline expiry. | One preparation per generation; selected-secret calls succeed when ready; usable route proceeds independently; real mapped KMS error survives, stale secret never installs, expired waiter fails at original deadline. Closed: `gateway_cache_remote_preparation` (journey) four concurrent cold calls behind a 300 ms Transit decrypt all return 200, decrypt delta 1, upstream sees the provider key four times; `gateway_cache_preparation_completion` (inline) first completion wins and a mapped KMS refusal survives. PASS. r1 (FIND-TASK-010-1/-2): `gateway_cache_snapshot_supersession` (inline) a held first load invalidated before release hands the caller the version-2 successor, cached, and a late caller gets the same Arc with no third load (2 loads); `gateway_cache_snapshot_reload` (pg) a joined foreground `load_through` and reconnect `reload` read `gateway_provider_deployments` once, and after an invalidation the old snapshot keeps serving until reload reads once and replaces it. PASS. r2 (FIND-TASK-010-1 evidence gap): `gateway_cache_remote_preparation` (journey, selector `test(=resilience::gateway_cache_remote_preparation)`) now pins an older catalog revision under a budget and restarts again. Four cold calls start while `platform.gateway_price_catalogs` is held under `ACCESS EXCLUSIVE`, and once `pg_stat_activity` shows their configuration load waiting on the pinned-revision read, the administrator rotates the managed credential through `PUT provider-credentials/openai-key`. The lock is released only after the server's snapshot invalidation count rises. All four original `post_once` requests answer 200 within their own deadline, and the upstream receives only `Bearer sk-rotated-upstream` from them. With the successor loop removed, the same test fails with four obsolete keys. PASS. |
| N5 | `gateway_cache_authority_superseded` — `A/authority.rs::pg_tests`; same case through `gateway_cache_current_authority` journey in Rust SDK `gateway_inference/status.rs` | Hold first authority read, commit unrelated authority change and deliver notification, release old read. Repeat with revocation and malformed-notification generation advance. | Current reload/join succeeds for still-authorized caller; no supersession unavailable and no stale grants; actual revocation denies. Closed: `gateway_cache_authority_superseded` (pg) a read held across `advance` + notification returns current authority, reads 2, grants authorize; `gateway_cache_current_authority` (SDK journey) an unrelated role change keeps the caller at 200 and narrowing its role yields `WYRD_PERMISSION_403_DENIED_RBAC` within propagation. PASS. |
| F4 | `gateway_cache_spend_cutover` and `gateway_cache_spend_server_totals` — integration `wyrd-sql/tests/integration/pg_gateway_usage.rs`; `gateway_cache_spend_settlement` — inline `G/usage.rs::tests`; `gateway_cache_budget_drain` — Rust SDK status journey | Seed old settled/unsettled periods and a priced entry/FK, migrate; use two servers/two tenants. Reserve, settle lower/higher, unknown billed/unbilled, duplicate settlement, uncertain commit/retry, settle during flush, clean eviction attempt and stream shutdown drain. Query Bifrost recorded call cost and aggregate SQL state. | Backfill conserves spend; old table/FK/functions absent; no call-linked SQL payload; local + other totals count once, decrease on release, unknown billed retains full hold, periods/tenants isolated, drain persists final aggregate. Bifrost cost/provenance unchanged. Closed (spec rev 5 REQ-018): `gateway_cache_spend_cutover` (migration from the pre-spend version conserves spend), `gateway_cache_spend_server_totals` (per-server totals counted once, isolated per tenant and period), `gateway_cache_spend_settlement` (inline), `gateway_cache_budget_drain` (SDK journey: spend after restart is 0.038 and each Bifrost call costs 0.019). PASS. Changed old test: `resilience::gateway_cached_governance_answers_before_background_accounting` now expects a cold restarted first call to answer 429. r1 (FIND-TASK-010-3): `gateway_cache_spend_publication` (pg) budget-only spend 0.25 under a held `LOCK TABLE wyrd.gateway_usage_spend`: a sync cancelled after capture leaves it unpersisted; a second sync committing 0.25 while 0.5 settles stays unpersisted; drain persists 0.75 and reports clean. PASS. |
| F2 | `gateway_cache_root_and_attribution` — Rust SDK status journey; `gateway_cache_root_notifications` — `A/authority.rs::pg_tests`; `gateway_cache_root_bounds` — inline `A/card_scope.rs::tests` | Same root/subject cold then warm, with unrestricted and restricted principals. Commit root/descendant status/spec/delete and missing-Card insert on a second connection. Test foreign tenant, signed ceiling/delegation and overlarge/cyclic graph. | Cold success/fill and warm zero registry SQL; notification changes next resolution, negative hits recover, no cross-principal grant reuse, same denials and bounded walk. Closed: `gateway_cache_root_notifications` (pg) six cold `root_scope` calls give 1 read, warm 0, an unknown uid is None until a committed insert is delivered; `gateway_cache_root_and_attribution` (SDK journey) cold and warm rooted calls attribute to the Agent and an outside Card is refused each time. `gateway_cache_root_bounds` not added: existing `card_scope` bound and foreign-root tests own those denials (maintainer ruling 2026-11-26). PASS. r1 (FIND-TASK-010-1/-4): `gateway_cache_root_notifications` now also holds a cold negative read of a missing root while its insert commits and the notification is delivered; the original call returns the root graph (2 reads), and a genuinely unknown root stays None. `gateway_cache_root_and_attribution` now pins a catalog revision, warms key/root/authority/snapshot/usage/attribution through raw-key ingress, and asserts `StatementCapture::installed(&["request"])` `take()` is empty on the warm request (non-empty on the cold one). PASS. |
| N1a | `gateway_cache_exchange_single_flight` — inline `G/api_keys.rs::tests`; `gateway_cache_key_ingress` — Rust SDK status journey | Hold exchange while identical key/root callers join; vary key/root; cancel leader, fail one exchange then recover. | One exchange per identical key/root flight, distinct keys isolated; live waiters succeed; failures/cancellation retire flight; every call authorizes/audits independently. Closed: `gateway_cache_exchange_single_flight` (inline) identical key/root calls share one exchange; `gateway_cache_key_ingress` (SDK journey) four simultaneous calls with one key all 200 and four rows recorded for its principal. Race, cancellation and failure sharing are proven once on `wyrd_runtime::Flights`. PASS. r1 (FIND-TASK-010-2): `gateway_cache_exchange_single_flight` also asserts identical callers share one token, and a caller delayed after its outer miss while another fill publishes returns the published token with no exchange; fills publish inside the flight before it retires. PASS. |
| N1b | `gateway_cache_authority_single_flight` — `A/authority.rs::pg_tests`; `gateway_cache_authority_participants` — inline `A/authority.rs::tests` | Concurrent cold/acquire, predates and confirmation reload for same tenant, with failure/recovery and cancelled leader. | One authority-state load for same required fence; cache recheck prevents sequential duplicates; peers survive cancellation and no poisoned flight remains. Closed: `gateway_cache_authority_single_flight` (pg) eight cold `authorize` calls give 1 read, warm 0, notification makes the next `acquire` current (2 reads). `gateway_cache_authority_participants` not added: cancellation and failure sharing live once on `wyrd_runtime::Flights` (maintainer ruling), so the wyrd-auth `::tests::gateway_cache_` selector is empty. PASS. |
| N1c | `gateway_cache_catalog_revision_single_flight` — `G/catalog.rs::pg_tests` (new inline pg module) | Distinct cold tenants pin the same non-active stored revision; hold read, join, release. Fail/recover a read and cancel a waiter; retain a pin across active refresh. | One revision SELECT/parse across tenants; subsequent held-pin hit zero SQL; immutable Arc unchanged; recovery succeeds. Closed: `gateway_cache_catalog_revision_single_flight` (pg) distinct cold tenants pinning one stored revision issue one SELECT, a held-pin hit zero SQL. PASS. |
| N2 | `gateway_cache_key_notifications` — Rust SDK status journey; `gateway_cache_exchange_generation` — inline `G/api_keys.rs::tests` | Warm key/root, commit ceiling/credential/root change, await listener, call again. Race notification with first exchange; revoke key; advance beyond original TTL; reconnect listener. | Fresh coalesced exchange after change, later hit zero exchange SQL; raced result never reinstalled, revoked key denies; expiry never exceeds original 60 s/token expiry ceiling; tenant/root isolation holds. Closed: `gateway_cache_exchange_generation` (inline) a tenant eviction forces a fresh exchange, later calls hit; `gateway_cache_key_notifications` (SDK journey) revoking the key yields 401 within propagation, inside the 60 s reuse window. Changed old test: `native::gateway_api_key_exchange_is_scoped_cached_and_revocable` now expects the retired key refused after its committed retirement. PASS. r1 (FIND-TASK-010-4): `gateway_cache_exchange_generation` blocks an exchange, delivers an eviction while it is pending and joins a current caller; after release all three callers get the successor token, a later call hits it, 3 exchanges total, and the obsolete token is never served. PASS. |
| F5 | `gateway_cache_catalog_notifications` — `G/catalog.rs::pg_tests`; `gateway_cache_usage_notifications` — `G/usage.rs::pg_tests`; `gateway_cache_shared_changes` — Rust SDK status journey | Two replicas; hold periodic refresh ticks, commit catalog revision/freshness and another server's aggregate change. Roll back equivalent writes; interrupt listeners, change state, reconnect. | Commit drives current metadata/shared usage without waiting for poll or external source fetch; rollback sends no visible change; read reload causes no notify/write loop; reconnect reconciles; old pin/local pending spend survives. Closed: `gateway_cache_catalog_notifications` and `gateway_cache_usage_notifications` (pg) committed catalog and usage changes reach the next read; `gateway_cache_shared_changes` (SDK journey) after one call on each of two replicas the first counts 2 and refuses its next call with 429, upstream count 2. PASS. r1: reconnect/background tenant reload now joins the foreground `(tenant, generation)` flight (`gateway_cache_snapshot_reload`, pg). PASS. |
| F7 | `gateway_cache_batch_projection` — inline `G/batches.rs::tests`; `gateway_cache_batch_storage` — `wyrd-sql/tests/integration/pg_gateway_usage.rs`; `gateway_cache_batches` — journey `wyrd-testing/tests/gateway/operations.rs` | Provider returns six metadata fields plus usage/counts/arbitrary payload. Create/retrieve/cancel/list and route output/error files; cold/warm row/page loads, concurrent misses, cross-replica create/delete/refresh, restricted pagination and negative-cache insert. Duplicate creates and ambiguous 5xx retain existing behavior. | SQL/backfill contain exactly allowed metadata; direct unprojected writes rejected; live response relay remains usable; warm read hit zero SQL, commit invalidates, one provider create, pending/ambiguous claim retained, authorization and cursor/has_more correct. Closed: `gateway_cache_batch_projection` (inline) keeps only id and the five allowed members; `gateway_cache_batch_storage` (wyrd-sql) backfill keeps exactly the projection, a pending claim stays NULL, a fuller UPDATE is refused by `gateway_batches_batch_projection`; `gateway_cache_batch_rows` (pg) four concurrent misses run one statement, warm reads run none, a committed status reaches the next read; `gateway_cache_batches` (journey) relays `request_counts` live and lists only the projection. PASS. |

### Statement-count expectations

Use `wyrd_testing::StatementCapture::installed` / `take` (`wyrd-testing/src/
statements.rs:28–53`), installed once before any global subscriber. Instrument
the existing ingress/extractor and keyed miss spans with scrubbed fields where
needed so auth/root SQL before `gateway.call` is captured too; capturing only
that invocation span (`G/invocation.rs:480–490`) would miss F2/N1a/N1b. Select
the request spans, clear setup events, then assert `take().is_empty()` on a
warm inference (key/root, authority, tenant snapshot, shared usage, attribution
and pinned revision warm). Do not hide BEGIN/COMMIT with `take_touching` for
this zero-SQL assertion. Background flush/audit/Bifrost work uses independent
spans; do not stop production workers to manufacture a hit count.

Hold actual miss boundaries and count statements naming the relevant owner:
one logical exchange per key/root (issuance may contain several statements),
one authority-state SELECT per tenant/current fence, one pinned catalog SELECT
per revision across tenants, one root traversal per tenant/root, one
attribution SELECT per tenant/UID, one batch/file/page SELECT per exact key.
Root traversal keeps its existing bounded multi-statement walk. Usage permits
one shared synchronization transaction per tenant cold/stale flight, containing
its existing aggregate reads/writes; joining callers must not each run one.
Successor reads after a delivered invalidation are expected and counted
separately. Remote preparation opens no transaction during the KMS wait.

Warm batch/file metadata lookups and list pages issue zero read SQL. A refresh
endpoint may still call the provider and commit changed projected metadata;
assert zero SQL specifically for its cached lookup span, while separately
asserting its legitimate mutation. Upload/delete/claim mutations retain their
required SQL. Do not claim “99%” from one test or impose a benchmark: these
counts prove cache behavior, not an operational hit-rate measurement.

### Exact focused verification commands

Run only during implementation, sequentially, through mise. Commands select
the new names above; they are not execution evidence. `test:sql` owns the full
SQL lane (`mise.toml:1685–1692`), and the existing Gateway journey targets are
declared at `mise.toml:212–244`. Reuse their repository Postgres lifecycle for
these narrower selections. Run tests for each completed increment, then one
final focused set; no whole-change gate or broad journey suite here.

```bash
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/::tests::gateway_cache_/)'
mise exec -- cargo nextest run --locked -p wyrd-auth --lib -E 'test(/::tests::gateway_cache_/)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --lib -E "test(/::pg_tests::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-auth --lib -E "test(/::pg_tests::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-sql --test integration -E "test(/^pg_gateway_usage::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(/^gateway_inference::status::gateway_cache_/)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E "test(/^resilience::gateway_cache_/) | test(/^operations::gateway_cache_/)"'
mise run fmt
mise run lints
mise run check:tenant-isolation
mise run check:deps
mise exec -- git diff --check
```

Each named test must appear in its selector's test listing and execute; an
empty selection is missing evidence. For migrated historical data, the cutover
test must build the pre-migration schema/data with the repository migration
fixture, then apply the new migration, rather than seeding after migration.
Retain unaffected existing Gateway regression proof; changed old test names
and their actual exact selectors belong in the F4 row. Public wire shapes are
unchanged, so existing cross-language/CLI/MCP journey lanes remain final
change-review coverage; no new SDK export or generated schema is required.

Final evidence includes a source-based wait audit: memory hits have no SQL,
new request waits are shared metadata/authority/usage fills or selected-secret
preparation within the one deadline, and existing batch metadata commits remain
explicit mutations. No added per-call durable SQL, no full provider object
storage, no stale grant/secret install and no F6 changes.

Authoring check: the required bounded independent comprehension pass read the
approved spec and this task, including the clarified deadline, cache and spend
paragraphs, and found no blocking internal ambiguity. This is a comprehension
check only; implementation and behavioral verification remain pending.

Approved basis for these waits: SPEC-wyrd-ui-refresh revision 5 REQ-018 ("A cache miss never refuses a valid call: it reads through once and fills"), which covers the usage view (N3), Card-kind and batch row/page metadata slots (F2, F7) and the tenant snapshot fill including its selected managed secret (N4: the remote KMS/Vault preparation is part of filling the snapshot the call needs, replacing the former 503); and the 2026-11-26 maintainer rulings in implementation-plan.md (Gateway caching; TASK-010 scope N3, N4, F2, F7). No other new PostgreSQL, Scribe, object-storage or Vault wait is added.

Wait audit (implementation, r2): a hit on the snapshot, authority, root graph,
API-key exchange, pinned catalog, usage view, Card kind or batch row/page slot
issues no SQL, and the warm raw-key ingress request is now asserted to issue
none across its whole `request` span. The new request waits are only the
shared misses of those caches, run through `wyrd_runtime::Flights` and boxed so
only a miss allocates, and a remote managed-secret preparation the call joins,
all inside the one ingress deadline. Each fill rechecks memory after joining
and publishes inside its flight before the flight retires; flights are keyed
by the cache's generation or fence, so a caller whose fill was invalidated
joins the successor instead of receiving or reinstalling the rejected result.
Reconnect/background tenant reload shares the foreground flight and still
forces a fresh configuration read. A cold request whose configuration load overlaps a
committed credential rotation and its delivered notification dispatches the
rotated key, not the obsolete one (r2 journey). A request already holding a
snapshot keeps that immutable snapshot, including its selected secret. Usage persists as per-server window, lease
and spend aggregates acknowledged only at commit for the captured change
count; cancellation leaves spend pending and drain reports success only when
nothing remains unpersisted. No per-call row is written. Batch writes remain
the explicit existing mutations and store only the projection. No
price-version (F6) code changed.
