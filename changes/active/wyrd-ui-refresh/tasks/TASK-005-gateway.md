---
id: TASK-005
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-017, REQ-018, REQ-019, REQ-030]
start_after: []
review_after: []
---

# Gateway metadata, pricing, controls and administration

## Outcome and scope

A tenant investigates Gateway calls, usage/cost, remaining policy capacity and
refusals, then manages deployments/pricing/controls using existing Secrets. Own
runtime metadata, pricing/budget integration, public projections and the whole
Gateway administration UI. This is one end-to-end task, not three handoffs.

## Existing owners and connected flow

Reuse gateway.calls, existing invocation/capture/accounting/telemetry, provider
adapters, governance snapshot/lifecycle, gateway pricing, credential APIs and the
merged Settings Secrets page. Runtime facts → independent metadata/outbox → tenant
analytics; background validated catalog/custom revisions → analytics/pinned budget
valuation → control APIs/UI. Capture policy remains independently controlled.
See `design/gateway-performance-query.md` section 2, decision 3 and the revision-2
quota display clarification. LiteLLM is comparison evidence, not extra scope.

## Ownership and dependencies

Own Gateway-specific spec/record/table/provider mapping, gateway pricing and
server governance/read contracts, clients and `settings/(admin)/gateway/` pages.
Extend existing Secrets only for missing binding/context integration. Coordinate
shared ScribeOutbox, Settings section list, schema generators, permission/SDK
exports and migrations; do not replace the Secrets lifecycle or other admin UI.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Capture-disabled metadata

Maps: REQ-017.

Invoke one real local-provider call with payload capture disabled. Query gateway.calls and assert independent non-content facts without metadata-only slot/persistence waits.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- Rust journey `sdks/wyrd-sdk-rust/tests/integration/gateway_inference/status.rs::disabled_capture_records_metadata_and_status_reports_quota`. Capture is disabled; one call through a local mock provider leaves one `gateway.calls` row with model, outcome, usage, attempts and timing, and no payload columns. The call is not slowed by recording.
- Server pg test `components::gateway::pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call`.
- Spec unit test `crates/wyrd-spec/src/gateway/record.rs::call_metadata_fields_are_additive_and_bounded`.
- Python `test_gateway_inference.py::test_status_reports_the_request_quota_a_refused_call_met` and TS `gateway-streaming.test.ts` "status counts the streamed call's metadata row and reports no quota" check that `recording.staged` grows for capture-free calls.
- Commands: `scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(/^gateway_inference::/)"'`; `scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E "test(/components::gateway::/)"'`; `cargo nextest run --locked -p wyrd-spec --lib -E 'test(/gateway/)'`.

### S01b — Payload and terminal variants

Maps: REQ-017.

Exercise oversized/failed payloads, streaming, cancellation/errors and authenticated refusals. Assert independent metadata, actual-content TTFT/phase/generation facts and recording health.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `crates/wyrd/wyrd-gateway/src/adapter/stream.rs::first_content_is_an_answer_delta_not_a_lifecycle_event`: time to first token is taken from real content, never from role-only or lifecycle events.
- `crates/wyrd/wyrd-server/src/components/gateway/capture.rs::attempts_and_timing_reach_the_row`.
- pg tests `capturing_call_waits_for_a_capture_slot_and_refuses_at_its_deadline` and `gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call`: oversized or failed payloads still leave a metadata row, and refusals are recorded.
- Streaming: the TS streaming journey above.
- Authenticated refusals now leave a row. `gateway_inference.rs::stable_account_gateway_calls_keep_execution_identity` and `::user_through_service_gateway_delegation_keeps_the_intersection` assert one row per refused call. Each refused row has no `subject_card_uid`, so a Card the caller cannot reach is never attributed.
- Full Rust `gateway_inference::` set: 16/16. TS gateway suites (admin, inference, streaming, JEV): 27/27. Python gateway suites: 48/48.
- Commands: the server command in S01a; `cargo nextest run --locked -p wyrd-gateway --lib`.

### S01c — Recording saturation

Maps: REQ-017.

Fill/fail metadata recording while successful calls finish. Assert visible loss/health without stalling/failing those calls.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `crates/shared/wyrd-runtime/src/outbox.rs::large_items_shed_on_bytes_before_items`: `stage` reports a shed item.
- `crates/wyrd/wyrd-server/src/components/gateway/recorder.rs::recording_counts_are_per_tenant`: the Gateway counts staged and dropped rows per tenant, and status reports them as `recording.staged` and `recording.dropped`.
- Metadata-only rows are staged unreserved, so a successful call never waits for or fails on recording.
- Commands: `cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/outbox::/)'`; the server command in S01a.

### S02a — Attempts

Maps: REQ-017.

Fail a provider attempt then succeed by retry/fallback. Assert one logical call, bounded structured attempt outcomes/timing/stable errors and no call-plus-attempt cost duplication.

Proof owner/tier: Provider-adapter unit/seam tests and official-client/machine-surface journeys with local providers;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `capture.rs::attempts_and_timing_reach_the_row`: a failed attempt followed by a fallback success is one row, with bounded attempts that each carry an outcome, timing and a stable error code. Cost is charged on the call only.
- Fallback pg tests in `pg_invocation_tests.rs` still pass.
- Command: the server command in S01a.

### S02b — Usage dimensions

Maps: REQ-017.

Exercise supported cache/reasoning/audio/token dimensions and unsupported variants. Assert correct translation, missing unknown and no overlapping sums or tenant fleet labels.

Proof owner/tier: Provider-adapter unit/seam tests and official-client/machine-surface journeys with local providers;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `crates/wyrd/wyrd-gateway/src/adapter/tests.rs::provider_usage_details_become_subset_dimensions`: cache, reasoning and audio details become subset dimensions; unsupported variants stay absent.
- `crates/wyrd/wyrd-gateway/src/pricing.rs::subsets_are_never_double_charged_and_tiers_follow_input`.
- No tenant fleet labels are added.
- Command: `cargo nextest run --locked -p wyrd-gateway --lib`.

### S03a — Catalog activation

Maps: REQ-019.

Refresh a validated catalog and execute later calls. Assert prospective automatic analytics activation, historical provenance/cost preservation and no request-time price fetch.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- Rust journey `gateway_inference/pricing.rs::catalog_refresh_moves_analytics_and_budgets_stay_pinned`, against a local mock catalog refreshed every second. A changed document activates for later calls, and earlier rows keep their revision and cost.
- Calls never fetch prices: the catalog loads in the background (`components/gateway/catalog.rs`).
- SQL `crates/wyrd/wyrd-sql/tests/integration/pg_gateway_prices.rs::catalog_revisions_are_deduplicated_pinned_and_operator_only`.
- Commands: `scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(/^gateway_inference::/)"'`; `scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-sql --test integration --run-ignored=all -E "test(/pg_gateway_prices::/)"'`.

### S03b — Refresh failure and override

Maps: REQ-019.

Fail refresh and apply custom/conditional rates. Assert last-good age, override precedence and unsupported conditions remain unpriced.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `catalog.rs::refresh_failure_keeps_the_last_good_revision`: status reports the last good revision and its age.
- `pricing.rs::catalog_prices_supported_entries_and_tenant_prices_win`: tenant prices win over the catalog, and unsupported conditions leave the model unpriced.
- The UI journey sets and removes a tenant override.
- Commands: the server command in S01a; `cargo nextest run --locked -p wyrd-gateway --lib`.

### S03c — Pinned enforcement

Maps: REQ-019.

Execute budgeted calls before/after analytics refresh and an explicit budget revision update. Assert enforcement stays pinned until policy change and dual provenance is retained where different.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- The same journey `catalog_refresh_moves_analytics_and_budgets_stay_pinned`: a governance PUT with budgets pins the catalog revision for enforcement. Budget valuation stays on that revision across an analytics refresh, until the policy is saved again.
- Rows record `budget_*` only when enforcement differs from analytics.
- Command: the Rust journey in S03a.

### S03d — Unpriceable routes

Maps: REQ-019.

Execute an unpriced route with/without a monetary budget. Assert budget-covered work refuses without a usable price and permitted unbudgeted work remains visibly unpriced.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be):
- `gateway_inference/pricing.rs::unpriced_routes_are_refused_only_under_a_budget`: an unpriced route is refused with a stable code under a monetary budget, and admitted but counted unpriced without one.
- The UI journey shows 2 unpriced calls, "Unknown" cost and "+ unknown".
- Command: the Rust journey in S03a.

### S04a — Admin operations

Maps: REQ-018.

Filter real calls and update authorized governance/deployment bindings from the Gateway tabs. Assert the public owner applies changes and unauthorized actions are refused.

Proof owner/tier: SDK/HTTP/MCP/CLI administration journeys as shipped and production browser forms;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be). The UI journey is `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts` › "an administrator reads Gateway calls, prices a model, saves limits and budgets, and follows its key to Secrets and back". It runs against a real server and local provider, through the production `node build` BFF:
- It filters the Overview by range and reads real totals: 2, then 3 requests, and $0.75 known cost.
- It sets and removes a price override, then saves a limit and a budget and asserts governance over HTTP. Each save replaces only its own section and keeps the others.
- A reader sees the refusal page, and the reader's direct POST is refused with 4xx while governance is unchanged.

Other surfaces:
- MCP `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/gateway.rs::pg_tests::agent_administers_redacted_gateway_configuration`.
- CLI `crates/wyrd/wyrd-cli/tests/gateway_server_journey.rs::gateway_commands_manage_redacted_tenant_configuration`.

Query budget: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/gateway.test.ts` › "each Gateway tab issues its Bifrost reads in one batch, every one bound to a started_at range" is the query-count regression test. It also pins exact `percentile_cont` for p50 and p95 and forbids `approx_`.

Commands:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c "mise run db:migrate:all:inner; env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'an administrator reads Gateway calls'"` (1 passed).
- `mise run ui:check` (127 passed).
- MCP and CLI: `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E "test(=gateway::pg_tests::agent_administers_redacted_gateway_configuration)"`, and `-p wyrd-cli --test cli ... -E "test(=gateway_server_journey::gateway_commands_manage_redacted_tenant_configuration)"`, under `with-test-postgres.sh`.

### S04b — Quota display

Maps: REQ-018.

Read limit, consumption, remaining, applicable reset and refusal reason. Assert enforcement-owner values, labelled freshness/approximation, unknown missing values, separate provider limits and preserved unhealthy-policy refusal/approximate cross-replica semantics.

Proof owner/tier: SDK/HTTP/MCP/CLI administration journeys as shipped and production browser forms;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be). The status view comes from the enforcement owner: `GET /admin/gateway/status`, MCP `gateway.get_status`, `wyrd gateway status`, and the Rust, Python and TS SDKs. It reports the catalog state, the prices in force, quotas, cooling deployments and recording counts.
- Rust journey `status.rs::disabled_capture_records_metadata_and_status_reports_quota`.
- Python `test_status_reports_the_request_quota_a_refused_call_met`: after an RPM-1 limit refuses with `WYRD_GATEWAY_429_LIMIT_EXCEEDED`, status reports limit 1, consumed 1, remaining 0, `approximate` and `resets_at`.
- TS streaming journey.
- MCP and CLI journeys: status matches HTTP, the catalog reads "unavailable" offline, and a reader gets 403.
- UI: Budgets "Known cost so far" comes from the quota view, is labelled approximate with its refresh time, and shows "—" when unknown (`gateway.test.ts` › "Budgets show enforcement known cost so far…").
- Commands: Python `cd sdks/wyrd-sdk-python && uv run --no-sync python -m pytest -q -m integration tests/integration/test_gateway_inference.py` under `with-test-postgres.sh` after `mise run py:setup` (8 passed). TS `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/gateway-streaming.test.ts` after `mise run ts:build` and `ts:build:testing` (2 passed).
- Per the maintainer ruling on mock difference 14, the Limits card follows the mock and has no consumed, remaining or reset columns. Those values are served by status on every machine surface.

### S05a — Secrets owner

Maps: REQ-001, REQ-018.

Follow a binding to Secrets and create/replace/revoke/renew through its real owner, then return. Assert no readback/duplicate store, current permissions and independent payload controls.

Proof owner/tier: Real Secrets/Gateway client/browser journey and visual comparison; no duplicate credential store.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be): the UI journey goes from Deployments to the credential link, then Secrets `?key=openai-key`. That row is selected, and its "Gateway: openai" link returns to `?tab=deployments&d=openai`, where the detail shows.
- Secrets remains the only owner of credentials. Gateway reads `provider-credentials` for state only, never stores or reads back secret material, and has no credential form.
- Payload capture stays a separate Controls card.

### S05b — Gateway layout

Maps: REQ-001, REQ-018.

Compare actual known/unpriced/error Gateway views and forms in both modes/narrow widths against approved mock.

Proof owner/tier: Real Secrets/Gateway client/browser journey and visual comparison; no duplicate credential store.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (candidate b7a41d7be): production and mock screenshots for Overview (known and unpriced), Deployments, Controls and Pricing, in light and dark at 1440 and 390. Production comes from the UI journey with `WYRD_UI_CAPTURE_DIR`; the mock from `selfcheck.mjs --shots`. The page never scrolls sideways (asserted).

Fixed during comparison:
- The Overview deployment filter was pushed right by the console `.toolbar .app-input` rule.
- Credential links were not in the link colour.

Mock differences and the maintainer's rulings (2026-11-25):

| # | Difference | Ruling |
|---|---|---|
| 1 | "Sample data" and "Sample prices" chips dropped | Accepted |
| 2 | Real saves replace the preview copy; "Saved at HH:MM UTC" | Accepted |
| 3 | A refused save shows "Not saved: …" in that card's footer | Accepted |
| 4 | Deployment name shown where the mock has a display name | Accepted: the server has no display name |
| 5 | Grant holders for Granted deployments dropped; Roles link kept | Accepted: not surfaced |
| 6 | Third status pill, "Cooling down", from status | Accepted |
| 7 | Observe links filter to `service_name='wyrd.gateway'` only | Accepted: Observe has no deployment filter |
| 8 | Pricing rows show "adapter · deployment" | Accepted: the server prices a deployment's model |
| 9 | No "Partly unpriced" pill; tiered rates show a condition note | Accepted |
| 10 | No override "Note" field; label generated as `tenant-<date>` | Accepted: nowhere to store a note |
| 11 | "Budgets value calls at <version>" line | Accepted: REQ-019 |
| 12 | Third catalog pill, "Unavailable: no snapshot yet" | Accepted |
| 13 | Budget "Known cost so far" from the quota view, labelled approximate | Accepted |
| 14 | Limits consumption columns | Follow the mock: not added |
| 15 | Secrets `?key=` highlight and links back to Gateway | Accepted |

One difference was found after the check-in and has no ruling yet: Controls selects are capped at 280px because real principal names can be long.

## Bifrost query audit

Every Bifrost read runs as the session's tenant catalog and binds `started_at` to
`[$1, $2)`. A deployment filter is a bound `$3`, never interpolated. Each tab issues
its reads in one concurrent batch. The page did not exist before this task.

| Tab | Bifrost reads per load | Purpose | Table | Predicates and bounds | REST |
|---|---|---|---|---|---|
| Overview | 2 | (1) One `GROUPING SETS` scan: totals, hourly or daily buckets, per-model and per-currency counts, exact `DECIMAL` cost, exact `percentile_cont` p50/p95. (2) One `unnest(usage)` token sum per model and dimension. | `bifrost.gateway.calls` | `started_at` range, optional deployment; `max_rows` 5000 | 1 (deployments) |
| Controls | 1 | This UTC month's unpriced-call count, using `count(*) FILTER` | `bifrost.gateway.calls` | `started_at` [month start, now); `max_rows` 1 | 7 |
| Deployments | 0 | — | — | — | 4 |
| Pricing | 0 | — | — | — | 3 |

A save does GET governance, then one PUT, then a tab reload. Nothing runs a
query per row, per deployment or per model. The regression test is `gateway.test.ts`
› "each Gateway tab issues its Bifrost reads in one batch…".

## Pre-fix failures and diagnoses

- **Production build.** `node build` failed with "Invalid export 'TABS'" from `gateway/+page.server.ts`; svelte-check and vitest did not catch it. Cause: SvelteKit rejects non-route exports. Fix: un-export.
- **Unpriced-month count.** The query returned a 500, "DataInvalid => Accessor for Field usage not found". Cause: Bifrost pushes a `WHERE` predicate on the `usage` list column into the Iceberg scan, which fails. Fix site: the UI query, which moves the predicate into `count(*) FILTER (WHERE …)`. The pushdown bug is a Vala/Bifrost limit, reported rather than fixed here.
- **Overflow assertion.** It saw 61px at 390. Cause: the chart had not re-measured after the viewport resize. Fix: poll until the page settles.
- **`check:tenant-isolation`.** `gateway_prices.rs` was an operator-pool module in the tenant queries tree. Fix: move it to `queries/platform/`.
- **Workspace Clippy.**
  - In the gateway crate: an item after statements, an extension-style `ends_with`, a redundant closure, and a complex type.
  - Large futures from the bigger invocation state and test builder. Fixed by boxing at the route handlers and boxing the builder's catalog URL.
  - Eight arguments to `facts`. Fixed by passing the call task.
- **Rust gateway journeys.** `stable_account_gateway_calls_keep_execution_identity` and `user_through_service_gateway_delegation_keeps_the_intersection` failed: they found extra attribution rows. Cause: REQ-017 now records authenticated refusals, and the tests expected answered calls only. Fix: update the expectations; refused rows carry no Card.
- **Overview latency percentiles.** Overview p50 and p95 used `approx_percentile_cont`, which breaks the exact-aggregate rule (the same finding as TASK-001's FIND-7). The new `gateway.test.ts` assertion for `percentile_cont(…) WITHIN GROUP (ORDER BY latency_s)` failed against the old query: "expected 'SELECT grouping(at)…' to contain 'percentile_cont(0.5) WITHIN GROUP (OR…'", 1 failed, 3 passed. Fix: use DataFusion's exact `percentile_cont`; then 4/4 pass. The browser journey now checks the row's p95 against the interpolated percentile of the three recorded latencies read from `bifrost.gateway.calls`, and it passes.
- Earlier implementation predates the revised workflow, so no per-scenario RED history is claimed.

## Verification and handoff

Gateway/provider/pricing owners and current administration/inference journeys, including official clients and all shipped SDK/machine surfaces. SQL checks apply to durable pricing changes.

Owning lanes: `mise run ui:check`, `mise run test:gateway:journey`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

Update owning architecture/contracts and consumed generated/client projections
within this task's scope (REQ-030). UI changes use `$wyrd-ui` and compare actual
production against the approved mock where one exists. New durable/client behavior
requires real user journeys on every surface it ships, not disconnected fixtures.

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation, fixes it in the same worktree,
updates evidence and returns for focused re-review. Do not self-review, merge, push,
spawn a reviewer or rewrite approved behavior. A material ambiguity returns
SPEC_REVISION_REQUIRED with the exact missing decision; ordinary private mechanics
remain implementation-owned.
