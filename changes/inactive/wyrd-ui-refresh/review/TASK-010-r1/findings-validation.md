# TASK-010 r1 findings validation

Verdict: FIX_REQUIRED

Subject: base `212871fffa739e37c2d70fe909179bd67b7dd455`, candidate
`6acec0c9ed76049adc415657a27489d3699e95a1`. Approved authority is spec revision 5
and the original task on `change/wyrd-ui-refresh`, together with the current
maintainer rulings. Candidate closure rows are claims checked against source
and assertions. A fresh validator independently checked discovery proposals,
their callers, coverage and correction boundaries. No validator-only blocker
was introduced.

## FIND-TASK-010-1 — Superseded preparation reads serve obsolete results

Disposition: CONFIRMED, consolidating primary B1 and invariant I2.
Classification: INCORRECT.

Authority: TASK-010 “Shared cache machinery and lifecycle” requires joining a
current successor after supersession within the original deadline; F2 requires
negative-cache recovery; N4 requires the prepared current snapshot. A cache miss
must not refuse valid work merely because the cache missed.

Locations:

- `crates/wyrd/wyrd-auth/src/authority.rs:950–966`
- `crates/wyrd/wyrd-server/src/components/gateway/snapshots.rs:467–475,698–713,946–955`
- Consumers: `crates/wyrd/wyrd-auth/src/issuance.rs:448–460` and Gateway invocation
  preparation beginning at `crates/wyrd/wyrd-server/src/components/gateway/invocation.rs:709`.

Starting condition and trigger: a cold root, attribution, metadata-slot or
tenant-snapshot read starts. A relevant committed mutation's notification
arrives before that read finishes. The mutation can create a previously absent
root/Card or replace credentials/configuration.

Expected: discard the superseded preparation result and join/read the current
generation under the existing deadline.

Actual: root resolution ignores the failed fence returned by `Roots::keep` and
returns the old graph. Generic snapshot slots suppress installation on a failed
fence but still return the old value. Tenant snapshot `share` returns
`insert(...).0` even when insertion reports an obsolete generation.

An obsolete negative root/Card result can therefore refuse a now-valid request
despite healthy storage. A cold tenant snapshot can continue routing/preparing
from superseded configuration. Remote opening completes that old snapshot's
retained secret state; the cold caller does not obtain a current snapshot.
This is not a claim that an obsolete secret is installed globally.

Evidence: the relevant branches unconditionally return the read value after
fence rejection. Existing concurrent-miss and completed-read invalidation tests
do not deliver invalidation between the dependency read and its completion.

Smallest correction: correct successor handling at `AuthorityCache` root
resolution and `GatewaySnapshots` tenant/slot fill owners. Reuse `Flights`,
bounded metadata caches and the original deadline. Preserve already admitted
executions' held immutable snapshots and existing cached stale-while-reload
behavior; the defect is the rejected in-flight cold/preparation result.

Closure: hold an actual cold negative root/Card read, commit insertion and
deliver notification, then release it. The original caller must resolve the
current resource without an external retry. Exercise tenant configuration or
credential preparation supersession and show that the obsolete preparation is
not used for dispatch.

## FIND-TASK-010-2 — Cache fill protocol permits duplicate dependency reads

Disposition: CONFIRMED, consolidating invariant I1 and primary B3.
Classification: INCORRECT.

Authority: TASK-010 shared lifecycle requires a memory recheck inside the flight
initializer; N1a requires rechecking after joining. Tenant reloads and requests
must share the existing load owner. The maintainer requires one shared
read-through fill for concurrent misses.

Locations:

- `crates/wyrd/wyrd-server/src/components/gateway/api_keys.rs:257–273`
- `crates/wyrd/wyrd-auth/src/authority.rs:950–965`
- `crates/wyrd/wyrd-server/src/components/gateway/snapshots.rs:603–620,946–955`

Starting condition and trigger: two callers see the same cold key. One is
descheduled before joining `Flights`; the other completes and fills memory
before the first resumes. Separately, listener reconnect clears tenant
snapshots and queues their reload while a foreground request misses that
tenant.

Expected: delayed joiners use the now-filled memory entry. Background and
foreground producers share one tenant configuration load.

Actual: API-key, root and generic metadata initializers perform their dependency
operation without rechecking memory. A delayed joiner starts another
exchange/traversal/SELECT after the previous flight retires. API-key publication
also happens after `Flights::share` returns, leaving an interval between flight
retirement and cache publication. Snapshot `reload` directly calls
`load_snapshot`, bypassing the tenant flights used by foreground misses.

Consequence: accepted-diagnosis SQL amplification remains on supported cold
request paths, including duplicated API-key issuance work and configuration
reads. Sharing secret opens alone does not share configuration loading.

Evidence: existing coalescing tests hold participants inside one overlapping
flight. They do not cover a delayed join after completion/publication or the
competing background load. Generic `Flights` cannot prove a cache owner's
recheck or publication ordering.

Smallest correction: complete the protocol at the existing owners: recheck
inside initialization, publish reusable results before flight retirement, and
route competing tenant configuration producers through one shared boundary.
Reload must still obtain changed configuration rather than return its old
cached snapshot. Add no cache framework or copied flight implementation.

Closure: deterministically order a delayed join after another caller's filled
result and assert one logical dependency read/exchange. Overlap a queued tenant
reload with a cold foreground load and assert one configuration load.

## FIND-TASK-010-3 — Cancellation acknowledges spend before commit

Disposition: CONFIRMED, persistence D1. Classification: REGRESSION.

Authority: TASK-010 F4 requires acknowledging only a committed captured dirty
generation, preserving cancellation and normal drain, and waiting until every
changed aggregate commits. `architecture/wyrd-design.md:1185–1214` permits loss
on abrupt death or an expired drain deadline, not a successful normal drain.

Locations:

- `crates/wyrd/wyrd-server/src/components/gateway/usage.rs:675–679,805–839`
- Drain selection: `usage.rs:280–292,880–896`
- Production cancellation: `crates/wyrd/wyrd-server/src/components/gateway/owner.rs:240–247`.

Starting condition and trigger: a completed budget-only call leaves changed
spend but no windows, active calls or reservations. Background synchronization
takes its batch and starts SQL. Normal shutdown cancels the refresh worker
while that transaction is pending.

Expected: uncommitted spend stays dirty and the subsequent drain persists it
before reporting success.

Actual: `batch` clears `dirty` and sets `published` before awaiting storage.
Dropping synchronization bypasses its `Err` restoration. After cancellation
releases the synchronization clone, the tenant can satisfy `clean`, which does
not examine spend, while `unpersisted` only checks `dirty`. Drain skips the
tenant and can report success without persisting final spend. Retained windows
do not repair the publication decision: a later synchronization can use
`publish=false`.

Evidence: `tokio::select!` in the production shutdown path drops the background
future. Existing synchronization-pinning cancellation proof cancels before
acquiring the serial lock; it does not cover cancellation after batch capture.
The passing ordinary drain journey does not exercise this phase. The old
pending-settlement design did not clear this new publication flag before IO.

Smallest correction: make acknowledgement commit-owned or reliably restore
publication state when synchronization is dropped. Preserve absolute
idempotent totals, tenant serialization and settlement during an active flush.

Closure: at the owning PostgreSQL seam, create completed budget-only spend,
block real synchronization after batch capture, cancel it, then permit storage
and drain with time remaining. Assert complete persisted spend exactly once,
including a settlement newer than the captured batch where applicable.

## FIND-TASK-010-4 — Required request-wide SQL and exchange-fence proof is absent

Disposition: CONFIRMED, consolidating primary B2 and invariant N2 proof gap.
Classification: EVIDENCE_GAP; this finding alone alleges no production defect.

Authority: TASK-010 “Statement-count expectations” explicitly requires warmed
inference's unfiltered `StatementCapture::take().is_empty()` across ingress
key/root/authority, snapshot, usage, attribution and pinned catalog. N2 requires
notification delivery racing exchange completion.

Locations:

- `sdks/wyrd-sdk-rust/tests/integration/gateway_inference/status.rs` and its parent fixture
- `crates/wyrd/wyrd-testing/tests/gateway/` journeys
- `crates/wyrd/wyrd-server/src/components/gateway/api_keys.rs:656–677`.

Missing proof: neither Gateway journey owner contains the request-wide statement
capture. Component tests capture selected dependency reads and cannot establish
the full hit claim or detect SQL before `gateway.call`.
`gateway_cache_exchange_generation` finishes its first exchange before eviction:
it proves warm eviction, not fencing an exchange already in flight. Generic
Flights tests do not exercise token-cache eviction epochs. Passing logs for
these tests do not establish their stronger closure claims.

Smallest correction: one focused warmed real ingress assertion using the
existing statement-capture owner, including authentication/root spans, without
filtering transaction statements or disabling production workers. Add one
bounded API-key owner test that blocks exchange, evicts during it, releases it,
and asserts the obsolete exchange result is neither served nor reused, followed
by a successful shared successor exchange and hit. Reconcile closure claims
with assertions and actual execution. No benchmark is required.

## Rejected and narrowed proposals

- Empty wyrd-auth inline selector: not a finding. The three executed Flights
  owner tests cover shared completion, failure/retry, initializer cancellation
  with a surviving peer and final-participant cleanup. Cache-specific rechecks
  and eviction fences remain separate obligations.
- Immediate foreground usage reload after every notification: rejected. The
  owning architecture specifies background reload and approximate cross-replica
  enforcement. The existing notification-convergence proof fits that contract.
- Retired-key expectation changed to 401: required by N2, not a weakened test.
  TTL and token expiry remain backstops with existing inline expiry coverage.
- Diff size alone: rejected as a proportionality defect. Flights replaces
  duplicated lifecycle machinery; concrete typed slots extend the existing
  cache owner. Projection, SQL migration/constraint and live-response tests
  protect different boundaries. No separate unnecessary-code or redundant-test
  proposal survived validation. FIND-TASK-010-2 names the concrete competing
  load path that must reuse the owner.
- Four broad gateway failures: independently reproduced in the available base
  run. Their answered/refused population assertions and malformed peer fixture
  need the owning test corrections recorded in verdict.md. They do not prove
  a TASK-010 production regression.
- Two Vault failures: missing/unhealthy development Vault setup does not prove
  a TASK-010 defect. They require the managed Vault lane.

The reconciled acceptance matrix and execution limits are in verdict.md. The
four retained findings remain within settled approved behavior.
