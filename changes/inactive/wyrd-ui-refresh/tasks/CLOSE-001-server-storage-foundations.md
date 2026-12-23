---
id: CLOSE-001
status: passed
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
obligations: [REQ-012, REQ-013, REQ-014, REQ-015, REQ-016, REQ-018, REQ-019, REQ-030, REQ-031]
start_after: []
review_after: []
---

# Shared server/storage foundations and PR integration

## Outcome and boundary

CLOSE-001 is the first part of the final reconciliation of TASK-001–TASK-010 and
their remediation work; CLOSE-002 and CLOSE-003 complete that reconciliation.
Begin with the existing implementations, earlier task outcomes and test evidence.
Retain correct work, adapt or remove what the approved closeout design supersedes,
and finish the identified integration gaps. Do not rebuild prior tasks, treat
historical PASS as proof of the reconciled candidate, or add unrelated features.
The approved foundations below are this task's portion, not the entire closeout.

Tenant administrators can configure optional resource policies and read usage
from one authoritative server implementation. Accepted Bifrost data and retained
standalone objects use separate accounting categories; requests consume cached
policy state, while existing background owners record and refresh usage. The
approved PR metadata and Oracle fixes are integrated without coupling verifier
execution to PR recording.

Implement the server, contracts, migrations, transport projections and owning
verification needed for this outcome. This is the first of three sequential
closeout tasks. CLOSE-002 implements Observe/Verify pages; CLOSE-003 implements
Cards/Home/settings and integrated page checks. The `closeout-001-sql` folder's
name does not move all page rewrites into this task. Experiment page work stays
deferred. No enterprise plan, example price, invoice/payment flow, PromQL engine,
new proof framework, benchmark or synthetic host load belongs here.

The approved spec includes its **CLOSE-001 shared resource policy foundation**
section and 2026-11-30 reconciled clauses. The exact contracts remain defined once
in the linked design owners below; do not redesign or seek approval of them
again. Requirements and expected acceptance behavior stay fixed while the
implementer adds actual assertions, commands, results and limitations under each
scenario. Scenarios are coverage, not separate implementation cycles or tasks.

## Inputs, owners and consumers

| Input / existing owner | Agreed change and consumer |
|---|---|
| [Policy contract](../design/closeout-001-tenant-policy.md), `wyrd-spec` usage/Gateway/expiration contracts | Add the approved versioned resource, policy, pricing and fixed-slot snapshot contracts; reuse existing decimal, currency, target and period vocabulary. Server policy/usage/Gateway owners and TypeScript UI projections consume them. |
| [Policy flow](../design/closeout-001-tenant-policy-flow.md); tenant lifecycle, shared runtime cache fills, Gateway snapshots/usage and `wyrd-sql` | One shared `TenantPolicies` capability, separately protected operator sources, effective revision activation, due-tenant rows, background calculations and per-process cache updates. Admission callers consume its decisions; do not build parallel route enforcers. |
| [Storage recording](../design/closeout-001-storage-recording.md); `wyrd-storage/src/{handle,cloud,service,tenant_path}.rs`, server `components/storage/inventory.rs`, Bifrost `storage/mod.rs` and existing outbox | Shared `RecordedObjectStore` and verified completion record confirmed effects once. Cards, File output, RUM, Gateway and Forge use that owner; `storage.objects` feeds usage and policy measurement, while file_list/Iceberg keep custody/reference safety. |
| [Resource accounting](../design/closeout-001-resource-accounting.md); Bifrost `usage.rs`, persistence/publication custody, `vala-sql` usage queries and server `components/usage/{projector,service}.rs` | Correct the unshipped ingress definition and implement inventory capacity/storage-time and configured estimates. Keep existing contribution/delivery recovery and no new foreground accounting ledger. |
| [Usage SQL and DTOs](../design/closeout-001-sql/usage/overview.md); `UsageReports`, `SystemReadAuthority`, existing `/v1/usage` and TypeScript transport | Execute the three approved shared aggregates and return authoritative typed totals/freshness/storage/estimates. Later pages consume these projections; no new Rust/Python usage-read implementation. |
| [PR branch disposition](../design/closeout-001-disposition.md) and [flat schema](../design/closeout-001-schema.md) | Reuse selected existing branch implementation and adapt its writer/registration/access tests. CLOSE-002 reads the resulting metadata through existing Bifrost and execution readers. |

These paths locate owners, not a file allowlist. Reuse existing stateful owners,
transactions, caches, outbox, maintenance claims and tests; private factoring
remains implementation-owned. You are not alone in the codebase: preserve other
contributors' edits. Do not add reverse dependencies from storage to the server
or Bifrost, a single-implementation trait framework, a second numeric engine,
per-call PostgreSQL usage rows or a new quota coordinator.

### Existing PR implementation is an input, not a prerequisite task

The source worktree is `../wyrd-ui-refresh-UIPERF-PR-REVIEWS`, branch
`task/wyrd-ui-refresh/UIPERF-PR-REVIEWS` at `b73be90b1`. It already implements the
protected PR table/writer and selected Oracle fixes. Its committed writer still
uses `frozen_members`; core checked at `b857207b5` lacks that PR table/integration.
Use the disposition's exact keep/adapt/defer/exclude list. Do not wholesale merge
the branch, import its page-query packing, or carry its dirty FIND-8 acknowledged
handoff migration and recovery machinery. Leave source worktrees intact. Git
commit, integration mechanics and review initiation remain caller-owned.

## Acceptance and execution evidence

For each applicable scenario, inspect the earlier TASK-001–TASK-010 and remediation
owners before changing code. Record retained, adapted or removed behavior and
its actual assertion locations in that scenario's existing evidence section;
no separate reconciliation ledger is required. Reuse sufficient existing tests
and add proof only for changed behavior or uncovered required seams. Whole-change
reconciliation remains the combined outcome of CLOSE-001–003.

### 1. Versioned contracts reach their actual consumers

Maps: REQ-018/019/030 and the spec's shared resource policy foundation.

An authorized administrator submits the approved policy/pricing documents through
their server-owned administration path. Contracts validate using existing shared
request limits and owner validation, retain independent policy/pricing/meter
identities, and reject malformed amounts, duplicate rules and invalid references
without mutation. Preserve `TenantPolicyRevision.document`; operator source
records are separately protected, not a new public operator/tenant wrapper.
Missing budgets default to tracking/no rejection. Include the retained member
limit through its provisioning owner, separately from byte counters. Configured
rates may be zero; absent pricing yields no monetary estimate.

Proof: pure contract tests for validation/serialization plus the existing real
server administration journey and TypeScript consumer path. Generated types come
from their generator. No Rust/Python usage-read API, new MCP surface or page
redesign is introduced. Update the owning architecture/security definitions and
machine-readable contracts for the approved changes rather than adding aliases.

**Evidence (final verification, candidate `close001/integration` ad9efe12c + uncommitted fixes): FAIL.**
Step ids (u/p/s/j/r) are the commands under "Final verification evidence" below.

- Proven: admin submit and refusal paths in
  `platform_admin_e2e/tenant_policy.rs` (`E2E`) :143-150, 218-224, 419-429 and
  :117-118, 133-137, 298-317. Independent revision/pricing/meter identities:
  `wyrd-spec/src/tenant_policy.rs` (`SP`) :746, 756, 759, 771-772 and
  `pg_tenant_policies.rs` (`SQLT`) :639. Duplicate rules: SP:668, 672-678.
  Invalid references: E2E:194, SP:759. `document` preserved: E2E:229-230, 292-295.
  Operator source protected: SQLT:283-288 (SQLSTATE 42501). Report defaults:
  SP:577-583, 597-600, 620-623; `accounting.rs` :206-209;
  `tenant_policy/mod.rs` :905-909. Member limit through its provisioning owner:
  E2E:341, 411; SQLT:600-601. Zero rates: SP:706-710. No pricing means no
  estimate: `sdks/wyrd-sdk-ts/wyrd/tests/integration/usage.test.ts` :137, 165.
  Generated types: `codegen:check` rc=0. Owner docs: `architecture/wyrd-design.md`
  :1311-1397 and `architecture/wyrd-security-posture.md`. No new usage-read API
  or MCP surface (inspection: the Python stub only adds `UsageReport` fields;
  `wyrd-mcp` changes only test assertions).
- Runs: u01 849/849, p01 55/55, p06 192/192, j02 rc=0, codegen:check rc=0.
- Open (no assertion):
  - No test proves validation runs through the shared request limits;
    `routes.rs decoded()` only wraps the axum rejection.
  - Malformed amounts are refused only at contract level (SP:649, 724;
    `accounting.rs`:153-156). No server test sends one and shows no mutation.
    E2E:174-214 shows no mutation only for retention and stale-revision refusals.
  - Keeping `member_limit` separate from the byte counters is shown only in code
    (`has_budget` ignores it, mod.rs:126-130).
  - The TypeScript consumer reads only the usage estimate (usage.test.ts:119-164,
    pricing PUT through raw `fetch`). It never reads or writes a policy document.

### 2. Tenant and policy lifecycle preserve the effective revision

Maps: shared resource policy foundation; REQ-018/030/031.

Create a tenant with default policy and its one scheduling row in the same
transaction. Enable, edit and disable budgets through authorized admin writes;
also change protected operator terms. Both rule sources evaluate, tenant writes
preserve operator rules, and `has_budget` covers either source, including tracking
budgets. Disabling the last tenant budget must not disable an operator budget.
Each successful expected-revision update atomically activates the new effective
revision and refresh/claim state; a competing stale update loses without partial
mutation. Policy edits do not reset period usage. A stale worker cannot publish
against a replaced revision or claim. Tenant deletion removes its current row
and cached state; no per-refresh history or bespoke history sweeper is added.

Proof: `wyrd-sql` forced-RLS integration and real server admin/lifecycle tests,
including denied/cross-tenant writes and concurrent updates. Assert stored and
returned state, not SQL syntax. PostgreSQL supplies coordination timestamps.

**Evidence: PASS.**

- Creation with default policy and one schedule row: SQLT:188-196, 201-206. The
  same-transaction guarantee comes from the migration's AFTER INSERT trigger.
- Enable, edit and disable, plus operator terms: SQLT:226-230, 240-244, 250-274;
  E2E:209-224.
- Both sources evaluate: `tenant_policy/mod.rs` :851-866, 934-940; E2E:655-660.
- Tenant writes keep operator rules; `has_budget` covers either source:
  SQLT:254-262, 273.
- Atomic activation and a stale loser with no partial mutation: SQLT:229-238,
  320-331 (concurrent, one winner, schedule revision equals the winner's),
  440-442, 452-455; E2E:174.
- Stale worker can't publish: SQLT:367-374, 399-410, 447-450, 521, 529-536.
- Deletion removes the row and the cache entry: SQLT:809-827; mod.rs:1235-1238.
- Forced RLS and denied/cross-tenant writes: SQLT:283-288, 303-304; E2E:133-137,
  298-317.
- Usage not reset: E2E:548-551. Bytes stored before the budget existed are
  measured after it is enabled. The measurement comes from inventory and ingress
  facts that policy writes never touch.
- PostgreSQL timestamps: `statement_timestamp()` in `WRITE_SQL`/`CLAIM_SQL`
  (`wyrd-sql/src/queries/tenant_policies.rs`). No history sweeper: inspection of
  the single-row upserts.
- Runs: p01 55/55, p02 2/2, p05 and r01 (`components::tenant_policy::`), p06.
- Limitation (approved design, recorded, not changed): every write clears the
  snapshot, so budgets read Pending until re-measured
  (closeout-001-tenant-policy-flow.md:189-192).

### 3. Startup, cache reads and background refresh form one complete flow

Maps: shared resource policy foundation; REQ-016/018/030.

Start the server with budget-enabled and disabled tenants. Without incoming
requests, the worker discovers due enabled tenants and calculates outside short
claim transactions. Preserve the approved ceilings: one-second sweep, at most
256 due tenants per batch, eight calculations concurrently, 60-second per-tenant
refresh target, 30-second attempt and 120-second lease. Publish only under a live
matching claim/revision; failure preserves the last successful measurement and
retries through existing scheduling. Targets are not visibility guarantees.

Each replica lazily caches at most 4,096 tenant entries. A Disabled or Ready hit
performs zero policy SQL. Concurrent misses share one policy/snapshot PostgreSQL
read; no request starts a calculation. Pending admits under approximate
enforcement without inventing zero usage; failed cold configuration lookup is
retryable unavailable. A prior period's exhausted result cannot deny the new
period. LISTEN stays open and coalesces dirty hints; one-second bounded pulls and
60-second reconciliation include Disabled keys. Disable/re-enable, dropped hints,
late fills and stale calculations cannot restore an obsolete result or evicted
entry. No lock is held across calculation/IO or fleet activation barrier added.

Proof: owning cache/worker tests with existing deterministic synchronization,
PostgreSQL integration and StatementCapture for hit/single-flight behavior.
Exercise the real startup/listener/background lifecycle in a server journey;
disconnected fixtures alone do not establish the flow.

**Evidence: FAIL.**

- Proven:
  - Startup journey `startup_refresh_measures_budget_tenants_and_the_cache_follows_changes`
    (E2E:457-565): a real `start_bound` server, discovery without requests
    (E2E:532-541) and LISTEN updates within 30 s (under the 60 s reconcile).
  - Zero SQL on Disabled and Ready hits: E2E:534; mod.rs:1126-1128.
  - Single-flight misses: mod.rs:1112-1118 (StatementCapture, `Arc::ptr_eq`).
  - Bounded pulls are one read at 1 and 50 tenants: mod.rs:1216, 1234.
  - Late fills, eviction and stale calculations: mod.rs:1016-1054.
  - Prior-period exhaustion doesn't deny the new period: mod.rs:831-832, 941-945.
  - Worker (`worker.rs`): calculation outside the claim with 8 concurrent
    (:461-465), live-claim publish (:400-412), and failure keeps the last result
    (:336-350, plus SQLT:415-420).
  - EXPLAIN for the cache read and claim: `queries::tenant_policies::pg_tests`.
- Runs: p02 2/2, p05/r01, p06.
- Open:
  - The 4,096-entry cap (mod.rs:54) is untested.
  - The 30 s ATTEMPT timeout (worker.rs:46, 120) is never exercised.
  - A failed cold lookup mapping to retryable unavailable (mod.rs:520, 733) is
    untested.
  - `admit()` is never called while Pending; only `NotMeasured` is asserted
    (mod.rs:837-840).
  - The journey starts with no budget-enabled tenant (enabled mid-run at
    E2E:513-525).
  - The 1 s sweep, 256 batch, 60 s target and 120 s lease exist as constants
    only.
  - "No request starts a calculation" and "no lock held across IO" are shown by
    inspection only.
- Fix made here (test fixture): the Gateway fixture never started this
  capability's listener, so warm-path Gateway tests read policy SQL. See failure
  F1 below.

### 4. Shared admission covers new work and permits accepted work to finish

Maps: shared resource policy foundation; REQ-012/014/018/030.

Drive public native/OTLP Gate ingestion, Card registration, shared upload
authorization/internal File writes, RUM ingest, Gateway invocation/fallback and
direct/queued/scheduled/PR verifier admission through their existing entry owners.
Use the policy-flow boundary inventory to cover producers bypassing Gate. Each
uses the shared policy mechanism with trusted operation context; Card envelopes
and standalone uploads are storage-only, not ingress merely because they write.
An exhausted AllowAndReport budget reports but admits; an applicable exhausted
explicit Reject rule refuses new covered work before acceptance/dispatch.

Already admitted inputs/results/captures/checkpoints, required audit/accounting,
settlement, replay, maintenance and cleanup drain normally. Reads, policy
administration and authorized deletion stay available. Existing signed upload
bytes may already have transferred; completion records accepted bytes rather
than applying a late inventory rejection. Do not put a blanket quota check in
Scribe or the raw storage recorder, or accept a caller-supplied bypass flag.

Proof: existing real server/Gate/upload/Gateway/verification integration and
journey owners, grouping equivalent paths at their shared boundary. Assert the
expected refusal/acceptance and absence of provider dispatch or accepted writes
on rejection, plus successful completion/cleanup of previously accepted work.
Source-based call-path inspection complements, not replaces, these assertions.

**Evidence: FAIL.**

- Proven:
  - Native/OTLP Gate Reject and AllowAndReport:
    `pg_grpc_ingest_smoke::exhausted_ingress_budget_refuses_public_appends_at_the_gate`
    :844, 850-855, 861, 867-877; `either_source_rejects_new_ingress_whatever_the_other_reports`
    E2E:654-660.
  - Card registration and upload init/plan:
    `storage_e2e::exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads`
    :679-717, 734, 748, 773-782.
  - RUM: `pg_rum_admission::exhausted_budgets_refuse_new_browser_events_and_source_maps`
    :153-193.
  - Gateway call, fallback and capture (no dispatch on refusal, admitted work
    completes): `pg_invocation_tests` `exhausted_resource_budget_refuses_new_calls_before_dispatch`
    :1259-1284, `exhausted_budgets_refuse_new_capturing_calls_and_keep_admitted_captures`
    :1350-1378, `exhausted_resource_budget_refuses_new_batch_work_and_keeps_accepted_batches`
    :3929+.
  - Verification:
    - direct/queued: `pg_verification_routes::exhausted_ingress_budget_refuses_new_verification_work`
      :1819-1844;
    - scheduled: `pg_verification_runtime::exhausted_ingress_budget_skips_scheduled_occurrences`
      :3686-3712;
    - groups: `pg_verification_groups::exhausted_ingress_budget_refuses_due_groups`
      :1579-1585;
    - PR: `pg_github_pull_requests::exhausted_ingress_budget_settles_pull_request_bindings_refused`
      :1364-1392.
  - No bypass flag: `nested(Workload)` is `pub(crate)` (invocation.rs:349).
- Runs: p05/r01, p06/r02, p07 1/1.
- Open:
  - Internal File output is not admitted against ObjectStorage. Verification
    admission checks only BifrostIngress (`components/verification/service.rs`
    :736-741, :977; `verification/scheduler.rs`:854;
    `github/pull_requests.rs`:729). `hosted/publications.rs`:217 `put_file`
    has no check, and nested Payload capture skips resource admission
    (`gateway/invocation.rs`:842-847). This contradicts the flow-inventory row
    "Internal File output … Covers internal writes". It is a production gap, not
    fixed here.
  - Accepted queued work is asserted only as `pending` (routes :1826-1829), not
    run to completion.
  - Tenant-side policy PUT under exhaustion is not asserted (only the operator
    PUT, E2E:654-656).
  - Signed upload completion is not asserted in inventory.
  - `part_url` is not driven under exhaustion.
- Recorded implementer choices:
  - The local upload URL reuses the existing upload authorization.
  - Internal `put_file` is exempt.
  - A refused group is consumed as errored.
  - A refused cron occurrence is skipped and its cursor advances.

### 5. Gateway budgets reuse reservation and settlement

Maps: REQ-018/019 and shared resource policy foundation.

With Tenant/Principal/Role subjects and All/Deployment/Model targets, reserve and
settle through the existing in-memory Gateway owner. Charge each actual provider
attempt to its actual model/deployment, including chargeable failed/fallback
attempts; tenant totals include those costs without summing call and attempt
cost twice. Check each fallback candidate before dispatch. Preserve background
per-server aggregate synchronization and no per-call database ledger.

An unpriced cost remains unknown. AllowAndReport does not itself refuse it;
explicit Reject requires a bounded maximum cost. Independently configured
UnknownCostPolicy still applies. Provider rates and immutable per-attempt
provenance remain separate from resource-pricing revisions. Use the existing
decimal implementation/API precision, not display-rounded amounts for checks.

Proof: owner pure arithmetic/reservation tests, existing Gateway PostgreSQL
aggregate integration and actual provider-mock journey through admission,
fallback and settlement. Assert no added SQL on cache hits and independent
tenant/target accounting. Reuse unchanged evidence rather than duplicate tests.

**Evidence: FAIL.**

- Proven:
  - Per-attempt charge, no double count, and fallback checked before dispatch:
    `gateway_budgets_charge_actual_attempts_by_target_and_action`
    (`pg_invocation_tests`, around :2006-2117). Tenant/All 0.012 is the sum of
    the attempts. Principal/Deployment and Role/Model are covered.
  - Unit: `components::gateway::usage::tests::budget_exhaustion_actions_and_targets_are_independent`
    (usage.rs:1149, 1175).
  - Journey: `resilience::gateway_budgets_fall_back_and_report_per_target`
    (:282) and `gateway_cached_governance_answers_before_background_accounting`
    (:405, 414).
  - Per-target aggregate: `pg_gateway_usage::gateway_budget_spend_targets_are_independent`
    :355, 378.
  - Reject needs a bounded cost: :2112, :1449.
  - Provider rates separate: `a_price_change_values_only_calls_admitted_after_it`
    :1152.
  - No SQL on warm hits: :2074 and :2091. These failed on the candidate and pass
    after fix F1.
- Runs: u04 83/83, p01, p05 (78/81 before the fixes) then r01, p13 10/10.
- Open:
  - Defect: `ledger.rs`:383-386 with :557 settles an unpriced billable attempt
    under a report-only budget as known `0`. The reserve is the bounded sum
    (`filter_map(bound)`), and settlement charges `reservation.reserved` when
    the valuation is unknown. This contradicts "An unpriced cost remains unknown".
    It is a production change outside this verification's authority, so it is
    not fixed here.
  - UnknownCostPolicy independence has no test. Every `unknown_cost:"reject"`
    case also has a rejecting budget (:1869, :1918, :6944).
  - The other six subject/target combinations are covered only by predicate
    independence.

### 6. One storage boundary records confirmed physical effects

Maps: REQ-014/030.

Write/read/delete through existing Card/File, Bifrost/Scribe/Forge, RUM source-map
and Gateway capture owners. Their shared recorded backend emits one confirmed
physical lifecycle fact; producer-specific emitters are removed. Server puts,
create-if-absent, multipart completion, verified presigned completion,
copy/replacement and local atomic writes preserve their existing backend
semantics. Parts/URL creation are not completed objects. Bulk deletion records
confirmed members only; failed/uncertain operations do not fabricate success.
Retries reuse existing identities and confirmed-effect `recorded_at`; managed
`wyrd_ingested_at` stays the acceptance timestamp, with no third time column or
new generation/event-ID framework.

Trusted origins retain standalone categories and add BifrostData/BifrostMetadata.
All ordinary Bifrost objects enter inventory, including retained old files, but
the inventory table's own physical backing files do not recursively record or
bill themselves. Existing file_list/Iceberg reference/custody safety is unchanged.
Outbox capacity is reserved nonblocking before server-controlled mutation; full
capacity uses existing retryable errors/recovery without a new per-object Scribe
ACK, queue, database journal or stronger pre-Scribe crash guarantee.

Proof: shared storage owner tests once for confirmed effects, replay, saturation
and partial failure, then connected producer assertions proving actual callers
use it. Reuse existing storage-emulator journeys for the supported backends and
native Bifrost/Forge fixtures; do not emulate cloud success with inventory-only
fixtures or infer safe deletion from inventory alone.

**Evidence: FAIL.**

- Proven at the shared owner (`wyrd-storage`):
  - `recorded::tests::put_records_only_confirmed_creations` (recorded.rs:754-771)
  - `multipart_records_once_at_completion` (:786-790)
  - `a_full_inventory_refuses_before_mutating` (:815-835, confirmed bulk members
    only)
  - `rename_records_both_ends` (:859)
  - `paths_classify_by_scope` (:916-928, Bifrost origins; `storage/objects`
    excluded)
  - `handle::tests::put_object_local_records_only_written_objects`
    (handle.rs:632-661)
- Connected producers:
  - Card/File: `pg_card_declaration_route::completed_objects_use_one_inventory`
    :6411-6425 and `deleted_objects_survive_completion_replay` :6556-6612.
  - Scribe: `scribe usage::accepted_rows_are_counted_once_and_read_by_their_tenant`.
  - RUM: `rum::accepted_events_and_source_maps_count_once_in_usage`
    (rum.rs:1070-1106).
  - Gateway capture: `gateway_payload_objects_are_authorized_convergent_and_stable_when_expired`,
    asserting per physical write after fix F3.
  - Cloud backends: `mise run test:storage:e2e` (s01) passed local, S3, GCS and
    Azure.
- Runs: u02 60/60, u03 88/88, p05/r01, p06/r02, p09/r05 7/7, s01, p15/r03.
- Open:
  - No connected Forge producer assertion. Forge writes through the same
    `BifrostStorage::objects()` (`forge/compact.rs`:312), so this is structural
    only. The candidate removed the stored-bytes assertions from
    `forge/managed_rewrite.rs::compaction_publishes_replacements_without_deleting_inputs`
    together with the deleted file-list `stored_bytes` API, and nothing replaced
    them.
  - Cloud presigned and multipart completion are not asserted in inventory.
  - Reuse of `recorded_at` on replay is not asserted. Server `put_file`
    (`wyrd-storage/src/service.rs`:774-783) and Bifrost facts (recorded.rs:241)
    mint a new time per attempt.
  - One manual emitter remains: `cards/service.rs`:3211-3236
    `record_card_deletion`. The implementer kept the Card-wide deletion row.
  - On S3, deleting an absent key still records a Deleted fact
    (handle.rs:532-538).
- Fix made here (production, F4): `BuiltinTables::ensure_tenant` creates
  `bifrost.storage.objects` before the other built-ins. Saturation behavior is
  unchanged.

### 7. Accepted ingress and retained storage never double count content

Maps: REQ-012–016.

For mixed Bifrost/object tenants and an artifact-only tenant, ingest typed rows,
upload standalone content and publish/compact data. Logical Bifrost intake uses
the existing persistence/custody/projector flow exactly once. Standalone content
and internal accounting bookkeeping do not enter that ingress meter. Bifrost
files appear in physical storage but not standalone-object tariffs; Card/File,
RumSource and GatewayCapture file bytes use standalone storage. Separate event
rows and provider spend retain their own distinct measurements.

Correct the current unshipped meter in place without a version bump/backfill or
compatibility branch. Existing immutable contribution/delivery IDs and receipts
preserve retry/takeover recovery, including read-time delivery identity semantics.
Compaction adds no ingress. Deletion does not refund ingress or provider spend.

Proof: pure meter tests at its owner plus existing Scribe/usage custody journeys
through acceptance, publication, delivery and `/v1/usage`. Compare returned
categories to the real accepted objects/rows; failed storage/ingress attempts
must not fabricate accepted bytes or successful effects, and replay must not add
duplicate measurements. Actual accepted bytes and chargeable failed provider
attempts retain their approved accounting. Preserve already-correct recovery
tests without re-proving WAL guarantees in each producer.

**Evidence: FAIL.**

- Proven:
  - Intake counted once across retry, takeover and restart: `scribe usage::`
    tests.
  - Inventory adds no ingress: `vala-bifrost-redux usage::tests::object_inventory_rows_add_no_ingress`
    (usage/tests.rs:487-497).
  - File bytes are not in ingress and `object_content` is gone:
    pg_card_declaration_route:6631-6646.
  - Bifrost bytes are stored but not standalone: scribe usage (standalone = 0,
    stored > 0).
  - RUM and File content are standalone storage: rum.rs:1070;
    pg_card_declaration_route:6631.
  - `pg_usage_custody` is unchanged and passes.
- Runs: u03, p03 19/19, p06/r02, p09/r05, p15/r03.
- Open:
  - "Compaction adds no ingress" holds only by construction (the meter is at
    `scribe/member_stager.rs`:198).
  - "Deletion does not refund ingress or provider spend" is not asserted.
    rum.rs:1104 checks storage only.
  - The artifact-only tenant case is not exercised. `usage.rs record_objects`
    seeds inventory-only facts.
  - Gateway capture reaches standalone storage via its inventory row, not via
    `/v1/usage`.
  - Stale comments still say object content is counted per intake:
    `components/storage/inventory.rs`:107 and `scribe_outbox.rs`:1721.

### 8. Usage report executes the approved queries with honest estimates

Maps: REQ-016/019/030 and shared resource policy foundation.

A tenant member with only `usage:read` requests a selected UTC month through the
existing `/v1/usage`; another tenant and denied member cannot read it. Resolve the
existing restricted tenant-bound internal report authority, never grant arbitrary
SYSTEM SQL. Execute the approved monthly ingress, current inventory and monthly
storage-time queries, even when no budget is configured. The budget worker reuses
applicable measurement SQL; a report does not require a calculated snapshot.

Use the Usage owner's exact SQL and DTOs. Current storage includes old objects
outside the selected month until confirmed deletion; monthly byte-time includes
the in-period lifetime of deleted objects. Preserve exact byte-microseconds and
full-calendar-month GiB-month conversion. Resource estimates pin one revision per
UTC month; edits take effect next month without repricing history or proration.
No pricing means no estimate. Unknown components cannot become a claimed complete
total; known uncharged components are zero. Use existing decimal/API precision
and separate currency formatting. No report cache or per-object HEAD/listing.

Proof: real Usage HTTP/TypeScript journey plus native Oracle query fixtures for
period/deletion/replay/replacement and integer/decimal/unknown transport. Capture
one HTTP request, at most three Bifrost statements and three report-owned
PostgreSQL data SELECTs at two inventory/result sizes, with zero warm or at most
two cold registration lookups. Authentication/transaction setup and existing
Oracle machinery remain separately accounted. Preserve two warm report data
waves, at most one extra cold registration wave. Run the exact native queries and
inspect plans/work: ingress time bounds must prune appropriately; all-history
latest-state/lifetime scans must not gain an incorrect month-start lower bound
or be falsely claimed partition-pruned. No per-result statement growth.

**Evidence: FAIL.**

- Proven:
  - Other tenant reads zero: scribe usage.rs:249-258. Restricted SYSTEM
    authority: `pg_grpc_ingest_smoke::system_read_authority_reads_only_the_named_table`.
  - `a_read_issues_three_queries_whatever_its_range_sources_or_inventory`: three
    Oracle profiles (:887) and at most three cuts (:892) at 1 and 50 objects,
    with pricing set and no budget.
  - `a_read_resolves_its_principal_state_and_accounting_start_once`: cold
    registration at most 2 (:392), warm 0 (:464), and each of the three known
    statements once (:424-461).
  - Storage semantics: `inventory::tests::stored_bytes_keep_each_objects_latest_state`
    and `storage_time_counts_each_interval_inside_the_month` (DataFusion
    `MemTable`).
  - Native inventory plan has one scan, not falsely pruned: `explain_storage`
    in `deleted_objects_survive_completion_replay` (:6640).
  - Whole-month GiB-month: `usage::service::tests::storage_rates_whole_months_and_totals_truncate_once`.
  - Month-pinned revision: `pg_tenant_policies::the_report_reads_the_revision_pinned_to_its_month`.
  - Pricing seek: `queries::tenant_policies::pg_tests::usage_report_read_seeks_its_pricing_revision`.
  - Unknown is never a claimed total: `unknown_usage_is_never_a_claimed_total_and_unpriced_is_zero`.
  - Exact decimals: `wyrd-gateway pricing::tests::scaled_amounts_are_exact_and_render_truncated`.
  - TS `usage.test.ts`.
- Runs: u04, p01, p02, p05/r01, p06/r02, p09/r05, p14 5/5, p15/r03, j02 rc=0,
  j03 29/29.
- Open:
  - No member holding only `usage:read` reads anywhere. Every reader is `admin`
    (scribe `support.rs`:183; usage.test.ts:59, 121).
  - No ingress `usage_hourly` pruning EXPLAIN.
  - Total SELECT count and data waves are not bounded. A fourth SELECT would
    pass.
  - One-HTTP-request and HEAD/listing counts are not asserted.
  - The worker's ingress snapshot is not compared with the report.
- Recorded implementer choices:
  - Estimates only for exact UTC months.
  - The pricing lookup is folded into the SYSTEM-principal SELECT
    (`USAGE_REPORT_SQL`, still at most three SELECTs; a departure from the
    design's literal metadata query that the owner should acknowledge).
  - `arrow_cast` around bind placeholders.
  - `UsagePricing` is operator-written.
  - Provisional flags: storage totals are always provisional, and
    `storage_period` is provisional until its range has ended.

### 9. Retention and explicit deletion reclaim storage safely

Maps: REQ-014/030/031 and shared resource policy foundation.

Set tenant default retention and exact table overrides through authorized server
and CLI policy paths. Existing Forge eligibility/minimum/reader/custody/reference
protections still govern physical cleanup. No rule/explicit retain remains
distinct from an inherited default. Cards and completed standalone Files never
auto-expire, even when a capacity budget is exceeded. Do not configure provider
age-expiration for completed managed objects; incomplete multipart cleanup stays.

An explicitly authorized admin deletes a Card through its existing owning
operation, coordinating registry/attached-file cleanup. Delete a standalone File
using `DELETE /v1/storage/files/{upload_id}` and explicitly granted
`storage:delete`; `verifier:run` alone is insufficient. Resolve persisted ownership
under the authenticated tenant, reject Card-owned uploads, and accept no arbitrary
object path/new File identity. Safe retries complete cleanup without resurrection
or fabricated deletion facts. Inventory changes follow confirmed physical effects;
capacity rejection clears after visibility/background measurement permits it.

Proof: existing Card/upload/hosted-File server journeys and SQL/Forge integration,
including other-tenant/denied deletion, partial cleanup/retry and reader-retained
files. Assert registry state, actual storage state, inventory and later capacity
recovery through their actual owners. Future UI deletion remains on the owning
Card page; its page wiring belongs CLOSE-003, not a new storage browser here.

**Evidence: FAIL.**

- Proven:
  - Server and CLI policy paths:
    `expiration_journey::pg_tests::tenant_admin_manages_expiration_through_the_cli`
    (expiration_journey.rs:150-270) and E2E compose test.
  - No rule vs explicit retain vs inherited default:
    `pg_table_expiration::explicit_retain_and_tenant_default_resolve_for_forge`;
    `vala::expiration::tests::effective_horizon_resolves_rule_defaults_and_minimum`.
  - Operator ceiling: `operator_ceilings_are_operator_written_and_join_every_read`.
  - Standalone File deletion:
    `pg_card_declaration_route::explicit_storage_delete_removes_only_standalone_files`
    (around :6965-7035). `verifier:run` and wildcard admin get 403; another
    tenant gets 404; a Card-owned upload gets 409 `UPLOAD_CARD_OWNED`; a retry
    doesn't resurrect.
  - `auth::permission::tests::contains_admits_only_a_grant_naming_storage_delete`.
  - Card deletion frees inventory and disk: `deleted_objects_survive_completion_replay`
    :6765-6810.
  - Server expiration journey.
- Runs: u01, p03, p04 10/10, p06/r02, p08 1/1, p12 3/3.
- Open:
  - Capacity rejection clearing after deletion and re-measurement is untested.
    Every capacity test seeds usage through `set_usage_for_test`.
  - Card deletion authorization and registry rows are not asserted in that test.
  - Cards/Files not expiring over capacity holds by construction only.
- Recorded implementer choice: `storage:delete` is explicit-only; wildcard
  doesn't grant it.

### 10. Existing PR implementation produces independent flat metadata

Maps: REQ-030 and the approved PR schema/disposition.

Use real GitHub mock events and explicit review requests against the existing
integration. A generation with multiple admitted/refused Verifiers produces one
flat row per actual execution, with the schema's frozen metadata/refs, required
execution/Verifier IDs, nullability, shared columns and layout. A fresh review of
the same head records a new generation; later PR edits or execution transitions
do not rewrite the frozen metadata. Preserve deterministic latest-review ties.
Do not copy verdict/lifecycle authority into PR rows or introduce member arrays,
ordinals, UNNEST, new generic execution APIs or per-execution PR-aware reads.

Repository-scoped readers retain historical access, denied/other-tenant readers
are refused, and public appends remain forbidden. Unavailable/saturated PR history
recording cannot become a verifier admission/input/activation prerequisite.
Ordinary queue input acknowledgments, refusal, cancellation, supersession and
idempotency remain intact. FIND-8-specific recovery and PR-history ACK waits are
excluded, including dirty source-worktree changes.

Proof: existing row-builder unit tests for field mapping and real server/GitHub
integration for persisted facts, permissions and ordinary queued verifier progress
when PR recording is unavailable. Existing branch evidence is input, not an
integrated PASS. PR page SQL/wiring and its page-budget journey belong CLOSE-002.

**Evidence: FAIL.**

- Proven:
  - Field mapping: `tables::github::pull_request_reviews::tests::each_admitted_execution_is_one_row_repeating_the_generation`
    (prr:360-455). Two rows, exact 18-field order and nullability.
  - Persisted rows: `pg_github_pull_requests::every_admitted_member_is_retained_with_its_status`
    :2656-2700.
  - New generation and frozen titles: `retained_reads_resolve_current_and_history_membership`
    :3290-3336.
  - Access: :3413-3552 and `pull_request_inspection_requires_repository_read`.
  - Lifecycle, refusal, cancellation, supersession and idempotency: existing
    pgpr tests and `pg_verifier_executions`.
  - Public appends refused: `gate::tests::public_result_table_writes_are_refused_for_every_principal`
    (`vala-bifrost-redux/src/gate/mod.rs` around :2920, names
    `bifrost.github.pull_request_reviews`).
  - SDK flat pins: Rust `repository_declaration::`, Python
    `test_repository_declaration.py`, TS `repository-declaration.test.ts`.
- Runs: u03 88/88, p01, p06/r02, p14, p15/r03, j02, j03.
- Open:
  - Only a stalled history write is tested (`held_review_history_never_holds_back_admission`
    :1233). No queued execution is claimed and run while recording is
    unavailable or saturated, as the Proof clause requires.
  - Rows are not re-read after an execution transition (immutability is
    structural).
  - Latest-review ties are proven only by test-local ordering.

### 11. Retained Oracle fixes work on the integrated candidate

Maps: REQ-030, closeout read standards and approved PR-REVIEWS disposition.

Integrate the selected sorted-LIMIT, footer-free planning and newest-first
published-file behavior through actual Oracle sources. Exercise persisted/live
and multi-day retained history, selective distributed predicate/projection
pruning, query deadline/cancellation and cleanup. Results/order remain correct;
the fixes do not become unrelated optimizer/cache/layout-cap redesigns.

Proof: reuse existing native Oracle fixtures, including the three exact tests in
the focused command below. Diagnose current results rather than assuming the
recorded failures still reproduce. Extend their behavioral assertions only where
the integration changes require it; do not replace them with SQL-text checks.

**Evidence: PASS.**

- Unit tests in `oracle::exec::tests::`:
  - `sorted_limit_reads_newest_footered_files_first` and
    `sorted_limit_skips_older_files_by_declared_bounds_unopened` (exec.rs
    3798+, pruned 3, 2 unopened);
  - `live_union_sort_reaches_the_persisted_scan` and
    `live_union_sort_with_an_unbounded_tie_break_orders_files_by_time`;
  - `nanosecond_time_bounds_cover_the_microsecond_interval`.
- Journeys:
  - `sorted_limit::sorted_limits_read_the_newest_rows_of_multi_day_history`
    (results and order);
  - the task's three exact tests: `footer_read_stall_ends_at_query_deadline`
    (QueryTimeout, then cleanup), the distributed pruning test (rows `[2,5]`,
    hot reads `(1,0)`), and the published cache test (owner rows `[1,6]`).
- Fixture change: the two-rows-per-object change in `distributed.rs` and
  `published.rs` states its reason, and its expectations are stricter.
- Runs: u03 88/88, p10 3/3 (the task's command), p11 1/1.
- Limitation: the sorted_limit journey prints its scan counters and plan rather
  than asserting them. The work reduction is asserted by the unit tests above.

## Verification owners and commands

Run focused affected tests during development, then one final non-overlapping
affected set. Keep Cargo-backed commands sequential. Record exact selectors for
new tests under the corresponding scenarios once they exist; do not invent test
names or claim these planning commands were executed. Existing owners include:

- `wyrd-spec` contract units and `wyrd-storage` shared backend tests.
- `wyrd-sql` tenant lifecycle/policy integration and `vala-sql` usage custody,
  schema usage and table expiration integration.
- Server `components/{usage,storage,gateway}` tests and `tests/integration`
  Card/upload/hosted-File/GitHub modules; shared runtime cache tests as affected.
- `wyrd-testing` Scribe usage, Forge and Oracle capability fixtures; Gateway
  journey owner for provider admission/settlement; existing TypeScript
  `tests/integration/usage.test.ts` for the UI-required read projection.

The three named Oracle tests have this focused execution after selected branch
integration (the footer-stall test is supplied by that branch):

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E "test(=published::published_cache_pruning_and_shutdown_are_production_governed) | test(=distributed::pg_bifrost_selective_predicate_and_projection_prune_distributed_reads) | test(=published::footer_read_stall_ends_at_query_deadline)"'
```

Reuse `mise run test:storage:e2e` for the required local/cloud-emulator storage
seam; it supplies backend configuration and Postgres. The existing
`test:bifrost:journey:scribe`, `test:bifrost:journey:forge`,
`test:bifrost:journey:oracle`, `test:sql` and TypeScript integration runners locate
their owner suites. Select only affected tests/scenarios unless an owning lane
adds proof not already covered; do not run every listed lane automatically.
Build the server/TypeScript native artifacts once through their existing tasks
when the consumer proof needs them; rebuild only after relevant native changes.

Required boundary/generation/format checks for the changed foundation:

```bash
mise run codegen:check
mise run check:tenant-isolation
mise run check:deps
mise run fmt
mise run lints
mise exec -- git diff --check
```

Keep native EXPLAIN and fixed-count proof at each changed read's owner; callers
test only their behavior. Existing RUM SQL proof remains limited evidence for RUM,
not proof of these new reads or published-file pruning. No `gate`, performance
benchmark, new generic harness, automatic review loop or extra decision ledger.

### Final verification evidence

**Candidate.**

- Worktree `../wyrd-ui-refresh-CLOSE-001`, branch `close001/integration` at
  `ad9efe12c` (base `b857207b5`, 23 commits).
- The fixes F1–F4 below are uncommitted, as the coordinator instructed. Files:
  `components/tenant_policy/mod.rs`, `components/gateway/pg_invocation_tests.rs`,
  `components/platform/builtins.rs`, `wyrd-sql/src/queries/tenant_policies.rs`
  (rustdoc only) and `architecture/bifrost-design.md`.

**Overall: BLOCKED.** S2 and S11 pass. S1 and S3–S10 have open items listed in
their evidence. Two of those are production defects outside verification
authority: S4 internal File output is unadmitted, and S5 records an unpriced
attempt as known zero.

**Command corrections (stale planning commands).**

- `storage_e2e::exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads`
  is outside the `test:storage:e2e:inner` filter, so it runs explicitly (p07).
- `platform_admin_e2e`, `pg_grpc_ingest_smoke`, `pg_verification_runtime` and
  `pg_verification_groups` need `--features test-support`.
- `wyrd-ai` (the Rust SDK) journeys need `-P journey --run-ignored=all`.
- Every Postgres step runs in one `scripts/postgres/with-test-postgres.sh`
  wrapper, after `mise run db:migrate:all:inner` (`db:migrate:inner` for the
  TypeScript/Python wrapper).

**Static checks**, each `mise run <task>`, rc=0 on the candidate:

- `fmt`, `codegen:check`, `check:tenant-isolation`, `check:deps`
- `lints` (302 s)
- `docs:check` (a11y: 49 pages OK)
- `py:format:check`, `py:lints`, `py:typecheck`
- `ts:format:check`, `ts:lints`
- `mise exec -- git diff --check`

Post-fix re-check: see "Post-fix re-runs".

**Unit steps (no Postgres).** `NX` = `cargo nextest run --locked --no-fail-fast`.

| Id | Command | Result |
|---|---|---|
| u01 | `NX -p wyrd-spec --lib` | 849/849 |
| u02 | `NX -p wyrd-storage --lib` | 60/60 |
| u03 | `NX -p vala-bifrost-redux --lib -E 'test(/^usage::/) \| test(/^oracle::exec::tests::/) \| test(/^tables::github::/) \| test(/^storage::/) \| test(/^gate::/)'` | 88/88 |
| u04 | `NX -p wyrd-gateway --lib` | 83/83 |
| u05 | `mise run build:server` | rc=0 |

**Postgres steps.** All run sequentially inside one
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash <script>`:

| Id | Command | Result |
|---|---|---|
| p00 | `mise run db:migrate:all:inner` | rc=0 |
| p01 | `NX -p wyrd-sql --test integration --test-threads=1 -E 'test(/^pg_tenant_policies::/) \| test(/^pg_gateway_usage::/) \| test(/^pg_verifier_executions::/)'` | 55/55 |
| p02 | `NX -p wyrd-sql --lib --test-threads=1 -E 'test(/^queries::tenant_policies::/)'` | 2/2 |
| p03 | `NX -p vala-sql --test integration --test-threads=1 -E 'test(/^pg_table_expiration::/) \| test(/^pg_usage_custody::/) \| test(/^pg_oracle_membership::/)'` | 19/19 |
| p04 | `NX -p vala-bifrost-redux --features test-support --test integration -E 'test(/^forge::partition_expiry::/) \| test(/^forge::managed_rewrite::/)'` | 10/10 |
| p05 | `NX -p wyrd-server --lib -E 'test(/^components::tenant_policy::/) \| test(/^components::gateway::pg_invocation_tests::/) \| test(/^components::gateway::pg_administration_tests::/) \| test(/^components::usage::/) \| test(/^components::storage::/)'` | 78/81: F1 (two tests) and F3 |
| p06 | `NX -p wyrd-server --features test-support --test integration -E 'test(/^platform_admin_e2e::tenant_policy::/) \| test(/^pg_grpc_ingest_smoke::/) \| test(/^pg_rum_admission::/) \| test(/^pg_verification_routes::/) \| test(=pg_verification_runtime::exhausted_ingress_budget_skips_scheduled_occurrences) \| test(=pg_verification_groups::exhausted_ingress_budget_refuses_due_groups) \| test(/^pg_github_pull_requests::/) \| test(/^pg_github_delivery::/) \| test(/^pg_card_declaration_route::/) \| test(/^pg_hosted_files::/) \| test(/^pg_hosted_artifacts::/) \| test(/^pg_openapi_contract::/)'` | 192/192 |
| p07 | `NX -p wyrd-server --features storage-emulator,test-support --test integration --test-threads=1 -E 'test(=storage_e2e::exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads)'` | 1/1 |
| p08 | `NX -p wyrd-cli --test cli -E 'test(/^expiration_journey::/)'` | 1/1 |
| p09 | `NX -p wyrd-testing --test scribe -P journey --run-ignored=all -E 'test(/^usage::/)'` | 7/7 |
| p10 | the task's three Oracle tests, exact selector above, `-p wyrd-testing --test oracle -P journey --run-ignored=all` | 3/3 |
| p11 | `NX -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^sorted_limit::/)'` | 1/1 |
| p12 | `NX -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(/^expiration::/)'` | 3/3 |
| p13 | `WYRD_TEST_GATEWAY_PROVIDER_KEY=sk-native-upstream NX -p wyrd-testing --test gateway -P journey --run-ignored=all -E 'test(/^resilience::/)'` | 10/10 |
| p14 | `NX -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/^usage::/) \| test(/^github::/)'` | 5/5 |
| p15 | `NX -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^repository_declaration::/) \| test(/^deferred_evidence::/) \| test(/^usage::/) \| test(/^rum::/) \| test(/^gateway_inference::pricing::/) \| test(/^gateway_inference::status::/)'` | 34/35: F4 |
| s01 | `mise run test:storage:e2e` | rc=0 (local 3 tests, S3, GCS, Azure) |

**TypeScript and Python journeys.**

- Builds: `mise run ts:build`, `ts:build:testing`, `py:setup` and
  `build:server`, all rc=0.
- Then inside the Postgres wrapper after `mise run db:migrate:inner`:

| Id | Command | Result |
|---|---|---|
| j02 | `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/usage.test.ts tests/integration/repository-declaration.test.ts tests/integration/deferred-evidence.test.ts` | rc=0 |
| j03 | `cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m 'integration and not identity and not local_dev' tests/integration/test_usage.py tests/integration/test_deferred_evidence.py tests/integration/test_repository_declaration.py tests/integration/test_principal_roles.py` | 29 passed |

**Failures, diagnoses and fixes.**

The diagnostician was
`codex exec -s read-only -C <worktree> -o <scratch>/diag_<name>.md`. It received
only the failing command, the trace and `git diff b857207b5..HEAD`.

- **F1. Policy cache never live in the Gateway fixture (test).**
  - Symptom: `pg_invocation_tests.rs:2074`,
    `gateway_budgets_charge_actual_attempts_by_target_and_action`, failed with
    "warm budgets issue no SQL": left held one `gateway_cache_budgets` SELECT
    on `wyrd.tenant_policies`/`tenant_policy_snapshots`, right `[]`.
  - Cause (diag_budget): the candidate adds `admit_resources()` before
    dispatch (`gateway/invocation.rs:715`), which reads `TenantPolicies`. The
    fixture's `serving()` started only the Gateway worker, while production
    starts the policy worker at boot (`boot/mod.rs:1532`). `keep()` retains a
    fill only while the listener is live, so every lookup was cold.
  - Same cause (diag_lane): `lane_wait_spends_the_agent_call_budget` (:7811)
    recorded one `gateway.invoke` decision instead of two. The pending cold
    policy read let the expired bound end preparation before fallback
    authorization. Production deadline handling is correct.
  - Fix, in the fixture:
    - `serving()` spawns `TenantPolicies::follow_for_test`: the listener and
      bounded pulls of `refresh_worker`, without its calculations.
    - `warm()` calls `warm_for_test`, which awaits listener liveness through a
      new `watch` channel. `live` replaced the `AtomicBool`, following
      `GatewaySnapshots::listening()`, so there is no sleep or poll. It then
      reads the tenant once.
    - `keep()` semantics are unchanged.
  - First attempt: `serving()` spawned the full `refresh_worker`. That
    regressed six tests, for example
    `captured_speech_stays_charged_until_its_capture_settles`, which panicked at
    `state.rs:2425` ("a unit-test state is unshared…"). The worker clones the
    whole `AppState` for its measurements (mod.rs:698, 703), and those tests
    take the owners back after `serving()`. Hence the listener-only starter.
- **Fix status after re-runs.** F2 and F3 are complete. F1 fixes `budgets_charge` but not `lane_wait`, and it regresses three tests (r01). F4 is incomplete (r04). Both are left uncommitted and unresolved, pending a coordinator decision.
- **F2. Undocumented SQL consts (rustdoc).** The diff audit found four private
  consts without rustdoc in `wyrd-sql/src/queries/tenant_policies.rs`:
  `POLICY_SQL`, `ENTRIES_SQL`, `RELEASE_SQL` and `PUT_PRICING_SQL`. Rustdoc was
  added.
- **F3. Capture inventory is per physical write (decision; test fixed).**
  - Symptom: `pg_invocation_tests.rs:4991`,
    `gateway_payload_objects_are_authorized_convergent_and_stable_when_expired`,
    "one inventory row per capturing call", found one row instead of two. It
    failed in the parallel run and passed alone.
  - Cause (diag_payload): `PayloadObjects::persist` skips the write when
    identical bytes already exist (`gateway/capture.rs:920`). Facts now come
    only from the recorded store, so the second call records nothing whenever
    the first call's capture landed first.
  - The diagnostician proposed a per-call intake on reuse, citing
    `architecture/bifrost-design.md:1234`.
  - Coordinator decision: inventory is per physical write. A reuse that skips
    the write is not a storage effect and gets no fact. The architecture
    sentence was drift.
  - Basis, `design/closeout-001-storage-recording.md`:
    - Outcome: "Cards, Gateway, RUM and Forge do not append their own inventory
      facts".
    - Recorded effects: "Successful put/create | completed object with actual
      accepted size"; "Failed/uncertain operation | no invented successful
      fact"; "source-map/capture writes must also use the recorded backend";
      "Physical accounting uses backend/storage_path".
  - Fix:
    - The test now asserts that at least one row exists, that every row names
      one `(backend, storage_path)`, and each row's origin `gateway_capture`,
      path, `completed` state, exact size and digest-suffixed intake. It no
      longer asserts an exact row count.
    - `list_objects == 1` convergence is kept.
    - The `bifrost-design.md` sentence now says a capture fact is recorded by
      the shared storage boundary when a call writes the object, and a call
      that finds identical bytes writes nothing and records no fact.
    - Production is unchanged.
- **F4. Tenant bootstrap starves the inventory outbox (production).**
  - Symptom: `wyrd-ai gateway_inference::status::shed_call_row_answers_and_status_reports_the_loss_to_its_tenant`
    panicked while seeding a tenant: "built-in tables could not be ensured …
    object inventory capacity is full".
  - Trace, in order:
    - `Scribe refused a frame … table="bifrost.storage.objects" reason="unavailable"`
    - `wyrd_storage::recorded: an object mutation got no inventory slot admitted=3 limit=3`
    - the panic.
  - Cause (diag_shed):
    - The test outbox's capacity of 4 leaves 3 reservable slots.
    - The first three built-ins' metadata facts fill them.
    - Those facts can't drain until `bifrost.storage.objects` exists, and it is
      created 15th (`vala-bifrost-redux/src/tables/mod.rs:1296`).
    - The fourth table then fails with `InventoryFull`.
  - Fix: `BuiltinTables::ensure_tenant` (`components/platform/builtins.rs`)
    ensures the inventory table first. The canonical `BUILTIN_TABLES` order,
    the system-owner filter and saturation behavior are unchanged.
  - Basis, storage-recording.md:
    - "Approved saturation behavior" (lines 122-129): a full outbox refuses
      with the existing retryable error.
    - "Approved Bifrost origins" (line 84): the inventory table's own backing
      files are excluded from recording, so it can be created with no
      reservation.

**Post-fix re-runs** (same wrapper; `migrate` first):

| Id | Command | Result |
|---|---|---|
| r00 | `mise run db:migrate:all:inner` | rc=0 |
| r01 | `NX -p wyrd-server --lib -E 'test(/^components::gateway::/) \| test(/^components::tenant_policy::/) \| test(/^components::platform::/) \| test(/^components::usage::/) \| test(/^components::storage::/)'` | 143/147 FAIL: `budgets_charge` (F1) and the payload test (F3) now pass. `lane_wait_spends_the_agent_call_budget` (:7825) still records one decision. Three tests that passed in p05 now fail with "gateway administration storage is unavailable" (`gateway/service.rs:1571`): `gateway_batch_creations_release_claims_only_without_dispatch` :3794, `gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call` :4532, `gateway_managed_credentials_resolve_per_tenant_across_restart_and_rotation` :806. The F1 fixture regressed them. Undiagnosed hypothesis: the policy listener adds an app-pool connection per served replica (`wyrd-sql/src/postgres.rs:160`) |
| r02 | p06's selector plus `test(/^platform_admin_e2e::/)` | 299/300 FAIL: `pg_github_pull_requests::uninstalling_the_app_cancels_unfinished_pull_request_work` failed at server start with "sorry, too many clients already". It passed in p06, and no fix touches this binary. Not yet rerun alone |
| r03 | p15's selector with `test(/^gateway_inference::/)` | 47/48 FAIL: the shed test (F4 not effective) |
| r04 | `NX -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_inference::status::shed_call_row_answers_and_status_reports_the_loss_to_its_tenant)'`, three times | 0/3 FAIL. The trace no longer shows the `storage.objects` refusal. It starts with "outbox is full; staged items were shed" (the deliberate capacity-4 outbox, `status.rs:186`) before `other_tenant_admin` seeds a neighbour (`status.rs:203`). The neighbour's ~15 built-in table creations then exhaust the 3 reservable slots. That is the approved saturation refusal, so the cause is the test's ordering against the new inventory reservation. F4 is incomplete |
| r05 | p09 | 7/7 |
| r06 | `mise run fmt` / `lints` / `docs:check`, `mise exec -- git diff --check` | not run: verification stopped after two fix approaches failed (see F1/F4 status) |

**Diff audit** (`git diff b857207b5` plus the uncommitted fixes).

- Scope: only owning crates, SDKs, docs, `Cargo.lock`, architecture and the
  generator script. No unrelated files.
- Attribution: none in the 23 commit messages (no Co-Authored-By, session
  trailers or links).
- No `#[allow]` added.
- Two `#[ignore]` attributes were added, on the new journey tests in
  `wyrd-testing` `oracle/sorted_limit.rs` and `gateway/resilience.rs`. They
  follow the existing journey-lane convention, and both ran (p11, p13).
- Removed assertions: the two stored-bytes assertions in
  `forge/managed_rewrite.rs` went with the deleted file-list `stored_bytes` API,
  but no inventory proof replaced them (S6 open item). Other edited tests keep
  or strengthen their assertions; the `distributed`/`published` fixtures state
  their reason.
- Rustdoc: present on new and changed items after F2.
- Stale comments: `inventory.rs:107` and `scribe_outbox.rs:1721` (S7).

**Out of scope, for CLOSE-002/003.**

- `wyrd-ui` `observe.ts loadReviewSets` reads PR fields the flat schema removed
  (CLOSE-002).
- UI usage/settings still reference `object_content`
  (`usage/+page.server.ts:7`, `ui-fixtures.ts:941`, `ui-pages.test.ts:1543`)
  (CLOSE-003).
- The Gateway settings UI (CLOSE-003).
- `wyrd-ui` `src/lib/gateway.test.ts` didn't load in this worktree:
  `wyrd-ai-ui/node` failed to resolve because the UI package wasn't built. The
  owning lane is `mise run ui:check`; not run.

## Handoff

No predecessor task or new product decision blocks this work. Existing integrated
code and the identified PR branch supply the inputs. Downstream page tasks receive
the approved authoritative contracts, shared usage/policy reads, physical inventory
and flat PR metadata. Private factoring and actual focused test selections remain
implementation-owned. Return implementation evidence to the caller; the maintainer
initiates review. Planning does not implement, commit, merge or declare PASS.
