# TASK-010 r2 findings validation

Verdict: FIX_REQUIRED

Immutable candidate: `9d441a11594ef046d6d811e52f3109092abdde6b`.
Previous candidate: `6acec0c9ed76049adc415657a27489d3699e95a1`.
Base: `212871fffa739e37c2d70fe909179bd67b7dd455`.
Reviewed remediation: `git diff 6acec0c9e 9d441a115`, including code commit
`f029121ca` and closure-record commit `9d441a115`. Cumulative source remains
available against the base. HEAD was unchanged during validation.

Authority: SPEC-wyrd-ui-refresh revision 5 and the original TASK-010 packet on
`change/wyrd-ui-refresh`; that branch's TASK-010-r1 verdict, validated findings
and remediation packet; the current maintainer cache/storage/testing rulings;
AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md, rust.md and
maintainer-style.md; TESTING.md; architecture/wyrd-design.md Gateway quota,
pricing and credential ownership; architecture/wyrd-security-posture.md tenant
binding, credential handling and nonblocking audit. The candidate's older spec
copy does not replace revision 5. The seven closure scenarios retain their r1
meaning; none adds a new product requirement.

## Prior finding dispositions

### FIND-TASK-010-1 — Current tenant preparation lacks the required combined proof

Disposition: REVISED; implementation correction accepted, closure incomplete.
Classification: EVIDENCE_GAP. A separate focused source check confirmed the
remaining proof gap. This does not allege that the corrected production code
returns an obsolete snapshot.

Requirement: TASK-010 shared cache lifecycle and N4, and r1 remediation closure
scenario 2: hold cold tenant configuration/credential preparation, commit a
replacement or revocation, deliver its notification before releasing the old
read, and observe current preparation within the original request deadline,
with no obsolete configuration/selected secret dispatched. This is the
existing current-snapshot promise under REQ-018.

Implementation inspected: `authority.rs:1007–1040` loops after a rejected root
fence; `gateway/snapshots.rs:500–519` loops after a rejected cold tenant fill;
`gateway/snapshots.rs:982–1034` rejects fenced metadata-slot results. The root
Postgres test holds an actual negative resolution, commits insertion, awaits
the real Card notification, releases the obsolete result and requires the
original caller to resolve the new graph. This closes the demonstrated root
defect. The snapshot and slot code also have conventional successor loops.

Remaining missing proof and locations:

- `gateway/snapshots.rs:1330–1370`,
  `gateway_cache_snapshot_supersession`, holds a synthetic loader, calls
  `invalidate` directly and asserts `capture.version == 2`. It proves the
  local generation loop. It contains no committed configuration/credential
  mutation, real notification delivery or dispatch observation.
- `gateway/snapshots.rs:1473–1532`, `gateway_cache_snapshot_reload`, shares a
  real configuration SELECT and forces another SELECT after direct
  invalidation. The database configuration does not change; replacing the Arc
  cannot prove consumption of a committed replacement.
- `wyrd-testing/tests/gateway/resilience.rs:313–351`,
  `gateway_cache_remote_preparation`, proves four cold calls share one delayed
  decrypt and dispatch the original provider key. No replacement/revocation
  occurs while preparation is held.
- The existing managed-secret rotation test in `gateway/pg_invocation_tests.rs`
  waits for settled reload before issuing its next request. It does not
  supply the missing overlapping original-request observation.

Starting condition and trigger whose proof is missing: a real cold request is
waiting on tenant preparation when replacement/revocation commits and its
notification arrives, then the old read/preparation completes. Expected:
that original request consumes current preparation under its existing deadline
and obsolete preparation never dispatches. Available assertions do not exercise
these events together. The passing tests cannot establish this scenario merely
by composing their names. The consequence is insufficient acceptance evidence
for the exact race that the r1 packet requires closing.

Smallest correction: extend an existing controlled cold snapshot/provider seam
to commit a replacement or revocation, observe notification delivery before
releasing the obsolete operation, and assert the original request's current
result and absence of obsolete dispatch under its original deadline. Use the
existing owner and fixture. No production change is required without a
demonstrated code defect; do not add a lifecycle framework or duplicate generic
Flights tests. Reconcile the N4 closure claim to the assertion actually run.

### FIND-TASK-010-2 — CLOSED

The corrected owners recheck memory inside initialization and publish before
retiring their shared flight. Root resolution and generic metadata-slot reads
retain the generation/fence in their flight keys. Tenant configuration now
shares `(tenant, generation)` through `GatewaySnapshots::share` for foreground
misses and background reloads; `fresh=true` preserves an owed reload's real
configuration read instead of returning old memory. Remote preparation uses the
existing queue and completion owner. There is no copied flight lifecycle or
competing direct reload orchestration.

`gateway_cache_exchange_single_flight` now uses distinct minted tokens for
distinct key/root exchanges and injects publication on the second clock call,
between the outer lookup and flight initializer. It requires `jwt-filled` and
asserts the exchange never ran. Removing the inner memory recheck breaks this
assertion. Publication ordering is additionally structural: insertion occurs
inside the future passed to Flights, before `share` can finish/remove it.
`gateway_cache_snapshot_reload` runs foreground `load_through` and background
`reload` together, counts exactly one configuration SELECT and requires both to
serve the installed Arc; after invalidation it requires another real read and
replacement. These are distinct owner protocol assertions, not duplicated
generic cancellation tests.

### FIND-TASK-010-3 — CLOSED

`GatewayUsage` replaces early dirty clearing with `changes` and `persisted`.
Taking `Batch` mutates neither acknowledgement nor publication time.
`sync` commits the transaction before `apply`; only `apply` acknowledges the
captured change count and timestamp. Later settlements advance `changes` and
remain unpersisted. Failure or cancellation installs nothing; clean eviction
and drain selection use `unpersisted`. Absolute per-server writes and the
existing tenant serial guard remain intact.

`gateway_cache_spend_publication` earns its Postgres seam: completed budget-only
spend has no windows, running calls or reservations. A real SHARE table lock
blocks the spend INSERT; `pg_stat_activity` must observe its Lock wait before
the synchronization task is aborted. The test checks cancellation and retained
unpersisted state. A subsequent captured 0.25 write is held while 0.5 settles;
after its commit SQL contains 0.25 and memory remains unpersisted. Drain then
must finish within ten seconds, report clean state and persist exactly 0.75.
This reaches the post-capture cancellation phase absent in r1 and distinguishes
captured from newer settlements. Ordinary SDK drain/restart proof is retained.

### FIND-TASK-010-4 — CLOSED

`gateway_cache_root_and_attribution` installs StatementCapture for the entire
`request` span, pins an actual stored catalog revision through budget policy,
and performs raw-key public ingress with workload-root and Agent-attribution
headers. Capture begins outside authentication. A nonempty cold capture
witnesses instrumentation; the next successful inference requires unfiltered
`capture.take() == Vec::new()`. No transaction statements are filtered and no
production workers are disabled. This proves the requested warm request shape,
not an operational hit-rate percentage.

`gateway_cache_exchange_generation` actually holds exchange 2, evicts while it
is pending and joins a post-eviction caller before releasing it. Every waiting
caller must obtain `jwt-3`, never `jwt-2`; a later call hits the same token and
the exchange count remains exactly three including the initial warmed token.
It now observes in-flight invalidation rather than merely completed eviction.

## Seven closure scenarios

| r1 closure scenario | Source and assertion evidence | Result |
|---|---|---|
| 1: superseded cold negative root/Card | Actual root resolution is held; insertion commits and listener delivers before release; original request returns the new graph with exactly obsolete plus successor reads; genuine absence returns None. | PASS |
| 2: superseded real tenant preparation | Synthetic capture-version supersession is useful local proof; no test combines committed replacement/revocation, delivered notification, the held original request and provider observation. FIND-TASK-010-1. | FAIL |
| 3: delayed join and publication | API-key clock injection requires no exchange after inner recheck; root/slot/tenant initializers publish before Flights returns. | PASS |
| 4: background/foreground tenant load | Postgres join counts one configuration read and same installed Arc; owed reload reads despite old cached snapshot. | PASS |
| 5: cancelled publication and newer settlement | Real blocked SQL, post-capture cancellation, captured 0.25 vs newer 0.5, final drain SQL 0.75. | PASS |
| 6: whole warm inference zero SQL | Raw-key/root/attributed public ingress, actual pinned budget catalog, cold nonempty witness, warm unfiltered empty capture. | PASS |
| 7: exchange eviction while pending | Held exchange 2, eviction, shared successor jwt-3 for all callers, later hit and exact exchange count. | PASS |

## Regression and proportionality assessment

The remediation is the conventional correction at existing owners:
generation-keyed flights, recheck after joining, publication before retirement
and commit-acknowledged usage generation. New aliases, public contracts,
dependencies, persistence surfaces and duplicated lifecycle implementations are
absent. Added helper boundaries isolate the production root resolution or
shared snapshot load; the tests exercise those owners rather than a parallel
implementation. No added or extended test is unearned. In particular,
`gateway_cache_snapshot_supersession` earns local fence-loop coverage even
though it does not earn the stronger N4 closure claim.

Carry forward r1 PASS rows N5, N1b, N1c, SQL/RLS/storage boundaries and
repository proportionality: their authority, unchanged dependencies and prior
source-backed evidence remain valid. Affected auth tests rerun current
authority/coalescing; catalog tests rerun revision sharing and notifications.
The latest diff does not modify migrations, spend cutover, projection SQL,
catalog pinning, graph bounds, provider response projection or notification
emitters. Their r1 proof is not reopened. F4 now closes its cancellation
exception; N3/F2/N1a/N2/F5/F7 close their respective -2/-3/-4 exceptions, apart
from N4's specifically retained evidence gap. No new supported regression was
validated. The six broad gateway failures remain with their r1-classified
owners and are not represented as passing evidence.

## Execution evidence and limits

Inspected `scratchpad/r1final/run.sh`, summary and execution output under the
provided evidence root. Actual nextest output reports 3/3 runtime Flights,
6/6 server inline gateway_cache_, 7/7 server Postgres gateway_cache_, 3/3 auth
Postgres gateway_cache_, 7/7 SDK gateway_inference::status::gateway_cache_ and
2/2 gateway resilience/operations gateway_cache_. The summary reports zero
for runtime, unit-server, pg, tenant, deps and diffcheck. Tests' assertions were
traced independently; passing output is not accepted as proof of scenario 2.
These are recorded implementer executions, not fresh validator executions.

The supplied review-TASK-010-r2-checks.log was inspected by the orchestration
pass: workspace Clippy and codegen:check end with `exit 0`. Reviewer-side
Postgres execution is limited by denied Docker socket access; no fresh
Postgres pass is claimed. Focused runtime verification and final immutable
subject checks are recorded in verdict.md. No benchmark is required or run.

The remaining scope is one bounded proof correction, not an unsuccessful
production redesign: the three other findings close and the first narrows
from a demonstrated implementation defect to missing combined execution
evidence. No expanded product expectations are introduced.
