---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-10, VE-11, VE-14, VE-15, VE-16, VE-17, VE-18, VE-19, VE-20, VE-22, VE-25]
depends_on: [TASK-005]
---

# Inspect selected evidence and preserve group and GitHub behavior

[Run only affected checks](../acceptance.md#task-verification-scope) for changed projections and the affected CLI, MCP, SDK, console, group and PR journeys.

Extend 004’s live status and 005’s winner readback with retained
inspection. Use 005’s published winner or 004’s live pair with 003’s decoder.
Keep inspection, group selection and delivery at their existing owners.
Follow [grants](../design/handoff.md#reads-and-grants),
[group timing](../design/handoff.md#group-selection-and-notification) and
[delivery identities](../design/handoff.md#admission-and-delivery-exceptions).
No new public surface, raw union grant or UI workflow.

## 1. Inspect the same execution across retirement · VE-10, 14–16, 20, 22

Start at `runtime/control/{routes,service}.rs`,
`VerificationControl`’s binding, status and detail methods and
`runtime/control/service/{inspection,feedback,approvals,evidence}.rs`. Consolidate
`runtime/inputs.rs` fallbacks into one fixed tenant-scoped SYSTEM read
of the required root, selected history, outcome and delivery. An ID-only
active lookup first resolves the queue pair set. Handle a missing queue
row via the published terminal anchor in that same subsequent Bifrost
query. Feed selected history through 003’s reader with that anchor and
004’s stream completion check. Keep independent delivery records separate.
Never replace a hidden live tail with an older publication. Known
published detail and discovery need no queue read. Apply the [read probes](../acceptance.md#read-and-wait-observations)
at 1 and 50. Each page uses one HTTP request. Live reads use one SQL
and one Bifrost statement in two waves. Published reads use one Bifrost
statement in one wave.

Keep current parent and sensitive-field checks and audit before exposing
counts, handles or content. Preserve repository and local publication
authority. Reuse these existing journeys.

- **Live and retained.** In S1 enqueue unkeyed through HTTP and connect
  the Rust client. Read during 005’s publication lag with a visible losing
  sibling. Save the queue winner ID. After matching version and pair
  appear in Oracle and pending clears, use `testing/src/verification.rs`’s
  removal fixture to delete the row. Reconnect and compare the same
  status, ID, verdict and detail. Match the saved winner through the
  [summary and output reads](TASK-001-baseline-harness.md#2-count-committed-outcomes--ve-26).
  Leave the production deletion barrier and sweeper to 007.
- **Authorization and Files.** In S3 keep the exact private descriptor
  (tenant, producer, path, digest and length) and reject a different File
  with identical bytes. Preserve the ordered invocation and publication
  pages, cursor end, downloads and local content. At the shared read
  owner require a surviving grant after Card deletion and deny revoked,
  cross-tenant or unprovable parent access, including an administrator
  with no proven parent.
- **Surface behavior.** Preserve current [VE-15 journeys](../spec.md#consumers-and-access)
  for pending versus absent detail, latest binding, cancellation, timeout,
  approvals, report, feedback, evidence and independent Operator status.
  Use the existing CLI and MCP verification cases for JSON and exit status,
  discovery, structured results and denied writes. Reuse `test:cli:journey`
  and `test:bifrost:journey:mcp` setup with exact case filters.
- **SDKs.** Retain the real Rust, Python and TypeScript stories in
  `verify_in_real_time.rs`, `test_verify_in_real_time.py` and
  `verify-in-real-time.test.ts`. Check supported submit, typed wait,
  authorized readback and typed denial on each surface. Extend only
  missing caller behavior. Keep retirement and storage faults in the
  server journeys. Use the SDK integration setup from TESTING.md.

## 2. Query authorized logical sources · VE-11, 14, 16, 17, 20, 25

Provision four logical names under `bifrost.verification` with distinct
stable `TableUid` values and independent grants. In
`bifrost-storage/src/catalog/bifrost_catalog.rs` separate registration
from physical creation under the existing lock. Retain logical metadata
in the cached catalog, outside Iceberg creation, append and maintenance.

| Granted logical source | Visible data under current parent authority |
|---|---|
| `execution_inputs` | Delivered direct input or exact root identified by published activation |
| `execution_events` | Authorized lifecycle and delivery facts, queued progress only from validated terminal selection |
| `execution_outputs` | Delivered direct outcome or assembled winning queued detail, without a separate event grant |
| `results` | Narrow winning result projection only |

Keep approval and evidence grants independent. Bind logical permissions,
caller, tenant, parent, projection and pinned cut in
`bifrost-oracle/src/oracle/{planner,codec,exec/provider,profile}.rs`.
Revalidate at peers. Reduce published lifecycle by version before filters.
Apply managed row visibility before caller expressions, joins, counts,
ordering and pagination on hot and compacted sources. Never elevate caller
SQL or consult live PostgreSQL from it. Record logical requirements with
parent scopes for profile reopen in `wyrd-server-analytics/src/query/service.rs`.

### Enforce grants at the query boundary

Use `StatusJourney` in `testing/tests/bifrost/server/verification_runtime.rs`.
Replace timestamp inference in `NEWEST_STATUS_SQL`. Direct input and
detail are visible on delivery even before summary. For 005’s queued
execution compare the same ID through publication.

- Before published activation, no public queued input. Refused input
  stays private.
- With activation published and progress selected, hold terminal
  publication. Dedicated authorized inspection sees the selected progress.
  Public SQL returns the exact input and no graph progress or output.
- Publish the terminal version and deliver the older status last.
  Only selected progress and the winning output appear. Cancellation
  yields no judgment. Conflicting terminal identities raise an integrity
  error at the projection owner.

Use disjoint grants and an unauthorized first row in the existing Oracle
fixture (`tests/part2.rs`, `verify_discovery_nested.sql`). Missing grants
fail before dispatch. Parent filtering must precede a failing expression
on hidden data and yield the same IDs, counts and pages locally and at
peers. Raw names stay inaccessible. Reopen an output-only profile in
`testing/tests/bifrost/oracle/profile.rs`. Revoke source and parent
separately to prove both checks. Share this visibility case across tiers.

### Preserve the live investigation queries

Change `ExecutionSelection` in `wyrd-server-analytics/src/query/executions.rs`
once for all four modes. Use the authorized current lifecycle projection
and winning `results` row for each execution. Remove the checkpoint JSON
join and timestamp-based status choice. Keep unfinished inputs with null
verdict, optional PR associations and caller grants. No per-ID follow-up,
raw history read or direct queue lookup in analytical SQL.

Use [S6](../acceptance.md#s6) and 005’s isolated publication pass in
`integration/pg_verify_search.rs` and the board seed in
`testing/tests/server_platform/identity_ui_e2e.rs`. Publish the queued
fixtures and wait for the expected versions before measuring reads.
Port the winner fixture in `testing/tests/server_registry/pg_analytics.rs`
to 005’s versioned facts. Replace checkpoint-specific plan assertions
with checks for the same bounded scans, sorts and selected rows.

| Caller and trigger | Expected response |
|---|---|
| Verify search, summary and values via `runtime/control/{search,sql}.rs` | For inputs recorded in `[from, to)`, keep later completions attached. A delayed older status cannot replace a terminal state. Pages, series and facet counts agree for the same filters. |
| Home through `wyrd-server-analytics/src/analytics/service.rs` | Count by finish time in `[from, to)`, including an earlier admission. A losing failure beside a winning pass never appears in the failed search or adds a second outcome. Cancellation contributes no verdict. |
| Drift and inspection via `runtime/control/sql.rs` | Match the requested execution and the exact 30 strictly preceding IDs for its binding across ties. Preserve repeated and missing group slots, exact inputs and selected outputs. |

In `testing/src/verification.rs` move `seed_board_execution_evidence`
and `seed_board_runner_evidence` with their writers. Use 003’s direct
records and 004–005’s selected queued facts in place of old physical
input/result rows. Keep the existing board checks for paged invocations,
same-name Files across attempts, pending approval, frozen group slots,
the chosen review finding, publication contents and timeout without a
verdict. These seeds prove readback only.

Use the existing [read limits](../../platform-console/design/ui-architecture.md#verify-read-contract-and-budgets)
and probes. With both default facets, three parallel HTTP requests cost
at most five Bifrost statements (one page, two series, two facets).
Preserve bounded label resolution and zero warm catalog reads. Reuse the
typed journeys and existing browser observations. No new UI suite.

Inspect the logical names and grants in `wyrd-server-mcp/src/guide.rs`,
`crates/wyrd-spec/src/setup-prompt.md`, MCP investigation, documented SQL,
`wyrd-capacity/src/bin/capacity/query/ui/workload.rs` and the frozen
`benchmarks/fixtures/bifrost/ui-sql/queries.json` corpus. Fix affected
consumers and grant docs. Reuse S6 for the live query behavior.

## 3. Select a cumulative group · VE-18, 20

Extend 004’s supplied-input ACK path and `GroupPoller` source selection.
At `outbox/scribe_outbox.rs` feed direct and winning queued summary ACKs
to the same `record_group_activity` owner. Add the result arm to the
fixed authorized source read in `runtime/groups.rs`. No private candidate,
renewal, cancellation or losing result does. Preserve the existing
notification crash window. Keep the one bounded `Sources::read` under
the scheduling-row lock. Deduplicate before comparing first actual ingest
against exclusive PostgreSQL due time, then break result ties by ID.

Through S2/S5 hold visibility and notification independently. Test first
ingest before, at and after cutoff, earlier visible data with delayed ACK,
hidden data joining the next cumulative selection, repeated deliveries
and concurrent generation changes. Missing selected detail keeps work
pending until the existing five-minute refusal. Compare exact ordered
selector, digest, values and null placeholders.

Stage a distinctive supplied value between controls through 004’s real
handoff. Refuse activation after ACK for an otherwise eligible group
source. Preserve the original source authority. Resolve it through the
fixed authorized internal source reader, including nested slots and
reclaim, without reselecting, exposing it via public input SQL or
activating it. In 007 sweep before the first selection to check retention.

## 4. Deliver the pinned PR outcome · VE-11, 19, 25

Use `runtime/{github_delivery,github_pull_requests}.rs`,
`wyrd-server-github/src/extraction.rs`, `GithubDeliveries` and
`runtime/inputs.rs`. Store independent private
`github_delivery` and `github_delivery_cancelled` by tenant, execution,
selected pair and kind. Use explicit reservation identity without input.
Recheck access and generation immediately before sending. Reconcile the
same identity on uncertainty. Preserve first recorded outcome, safe reason,
refused anchors and report references, never a body copy or graph advance.

In S5 hold provider reply and durable receipt separately. Restart before
and after visible recording. A missing outcome may redeliver using existing
lookup-before-create. A visible recorded outcome survives re-parking.
Cover principal revocation, stale generation, both kinds at one pair,
pre-activation cancellation and authorized readback after cleanup.
Keep the existing PR membership and pagination coverage at its owner.

### Retire the old readers

After the last consumer moves remove the four obsolete physical
registrations from storage, Gate, Scribe, capture and Oracle. Remove the snapshot decoder.
Keep four logical grants and specialist owners. Verify the final inventory
with B1. Reuse consumer evidence where removal did not change the path.
Give 007 the published anchor, group references and delivery receipts.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
