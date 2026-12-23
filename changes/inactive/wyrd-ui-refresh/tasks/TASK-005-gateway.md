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
- UI: Budgets "Known cost so far" and the facts row under it come from the quota view; see R1 remediation evidence.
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

Finding-required deviations added in R1 (orchestrator ruling 2026-11-25: allowed under the standing deviation rule, spec-required data the mock lacks):

| # | Difference | Ruling |
|---|---|---|
| 16 | Overview "Call recording" card: staged/lost counts, last times, drop reason, "This server only"; unknown on a failed status read (FIND-TASK-005-2) | Accepted, finding-required |
| 17 | Budgets: a muted facts row under each stored budget (limit, remaining, reset, refusal code, approximation, refresh); the mock's columns and its single "Known cost so far" value are kept; Limits card unchanged per ruling 14 (FIND-TASK-005-3) | Accepted, finding-required |
| 18 | Deployments: grey "Status unknown" pill when the credential or status read fails; cooldown detail copy states the health owner's behavior with no credential remediation (FIND-TASK-005-4) | Accepted, finding-required |

## Bifrost query audit

Every Bifrost read runs as the session's tenant catalog and binds `started_at` to
`[$1, $2)`. A deployment filter is a bound `$3`, never interpolated. Each tab issues
its reads in one concurrent batch. The page did not exist before this task.

| Tab | Bifrost reads per load | Purpose | Table | Predicates and bounds | REST |
|---|---|---|---|---|---|
| Overview | 1 | One `GROUPING SETS` scan: totals, buckets, per-model and per-currency counts, exact `DECIMAL` cost and token sums, exact `percentile_cont` p50/p95 | `bifrost.gateway.calls` | `started_at` range, optional `requested_deployment = $3`; `max_rows` 5000 | 1 (`views/overview`) |
| Controls | 1 | This UTC month's unpriced-call count, using `count(*) FILTER` | `bifrost.gateway.calls` | `started_at` [month start, now); `max_rows` 1 | 2 (`views/controls`, `principals/choices`), plus one `ids` batch only for stored subjects beyond page one |
| Deployments | 0 | — | — | — | 1 (`views/deployments`) |
| Pricing | 0 | — | — | — | 1 (`views/pricing`, history included when `model` is set) |

Each save is one section or model mutation, then a tab reload. Nothing runs a
query per row, per deployment or per model. Superseded by the UI performance
remediation below.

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

## R1 remediation evidence (TASK-005-R1)

Candidate: the task branch HEAD returned with this record (merged `change/wyrd-ui-refresh` at 17ed37d3d). Every command below ran on that source.

| Finding | Fix | Proof |
|---|---|---|
| FIND-TASK-005-1 | `GatewayInvocation::record_refusal` no longer drops every `ServiceUnavailable`; `govern` skips recording only for drain/caller cancellation (`unsettled` = Cancelled). A cold snapshot still records nothing. | `components::gateway::pg_invocation_tests::warm_unhealthy_policy_refusal_is_recorded`: warm snapshot, unusable usage, stable 503, no dispatch, one row refused=true/failed/`WYRD_SERVER_503_SERVICE_UNAVAILABLE`/0 attempts/no payload refs, recovery call admitted and recorded. |
| FIND-TASK-005-2 | Overview reads `GET /admin/gateway/status` concurrently and shows a "Call recording" card from `status.recording`, scoped "This server only"; null times read "never on this server"; failed read shows "Recording health is unknown" with the code. | `gateway.test.ts` › "Overview shows this server recording health from status, and unknown when status cannot be read"; browser journey asserts the card equals live status (3 staged, 0 lost). |
| FIND-TASK-005-3 | Each stored budget row keeps the mock's "Known cost so far" value and adds a facts row from enforcement: limit, remaining, reset, refusal code, approximation, refresh. Matched by the stored row id, so draft edits never move it; unknown fields read "unknown"; failed status reads "Enforcement status could not be read". Limits card unchanged (maintainer ruling: no consumed/remaining/reset columns there; the finding's Limits exemption agrees). | `gateway.test.ts` › "Budgets show the stored budget enforcement facts, unchanged by unsaved edits, and this month unpriced count"; browser journey makes a priced call under a $50 month budget and asserts consumed and facts equal live status, before and after an unsaved amount edit. |
| FIND-TASK-005-4 | A failed credential or status read gives "Status unknown", never "Admitting calls". Cooldown detail reads the health owner's semantics (other candidates first, still called when none answers, other servers keep their own); the "use an active key" remediation and Secrets link appear only for credential refusals. | `gateway.test.ts` › "Deployments never call a deployment healthy from a failed read, and describe cooldown as this server"; browser journey fails the local provider 5 times (503), status reports `cooling_down`, the row and detail show cooldown without "active key". |
| FIND-TASK-005-5 | Proof only; no production change. | `gateway_inference::status::shed_call_row_answers_and_status_reports_the_loss_to_its_tenant`: 4-slot outbox, held audit write, capture-disabled call answers 200, status dropped +1 with reason `shed` and time, staged unchanged, neighbor tenant dropped 0. |
| FIND-TASK-005-6 | Removed the env-var early return; `PgFixture` setup fails. | Exact test passes under managed Postgres; with `WYRD_DATABASE_URL` unset it FAILS (panic at pg_gateway_prices.rs:22). |
| FIND-TASK-005-7 | Exact-focused records below. | All listed runs passed. |
| FIND-TASK-005-8 | Rustdoc on `GatewayRecorder::default` (recorder.rs) and `GatewayPriceCatalogConfig::default` (config.rs). | Source inspection; fmt and lints green. |

Query accounting change: Overview load = 2 concurrent Bifrost reads (unchanged) + 2 REST reads (deployments, status). No other tab changed. `gateway.test.ts` › "each Gateway tab issues its Bifrost reads in one batch…" now asserts Overview's REST calls are exactly `provider-deployments` and `status`.

Commands and results (sequential):
- `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p wyrd-gateway -p wyrd-runtime -p wyrd-spec --lib -E 'test(=adapter::stream::tests::first_content_is_an_answer_delta_not_a_lifecycle_event) | test(=adapter::tests::provider_usage_details_become_subset_dimensions) | test(=pricing::tests::catalog_prices_supported_entries_and_tenant_prices_win) | test(=pricing::tests::subsets_are_never_double_charged_and_tiers_follow_input) | test(=outbox::tests::large_items_shed_on_bytes_before_items) | test(=gateway::record::tests::call_metadata_fields_are_additive_and_bounded)'`: 6 passed.
- Under `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c 'mise run db:migrate:all:inner && …'`:
  - `cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E "test(=components::gateway::capture::tests::attempts_and_timing_reach_the_row) | test(=components::gateway::catalog::tests::refresh_failure_keeps_the_last_good_revision) | test(=components::gateway::pg_invocation_tests::capturing_call_waits_for_a_capture_slot_and_refuses_at_its_deadline) | test(=components::gateway::pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call) | test(=components::gateway::pg_invocation_tests::warm_unhealthy_policy_refusal_is_recorded) | test(=components::gateway::recorder::tests::recording_counts_are_per_tenant)"`: 6 passed (warm test rerun alone after adding its payload assertion: 1 passed).
  - `cargo nextest run --locked -p wyrd-sql --test integration --run-ignored=all -E "test(=pg_gateway_prices::pg_tests::catalog_revisions_are_deduplicated_pinned_and_operator_only)"`: 1 passed; same selection without Postgres: 1 failed (setup panic), as required.
  - `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E "test(=gateway_inference::pricing::catalog_refresh_moves_analytics_and_budgets_stay_pinned) | test(=gateway_inference::pricing::unpriced_routes_are_refused_only_under_a_budget) | test(=gateway_inference::stable_account_gateway_calls_keep_execution_identity) | test(=gateway_inference::status::disabled_capture_records_metadata_and_status_reports_quota) | test(=gateway_inference::status::shed_call_row_answers_and_status_reports_the_loss_to_its_tenant) | test(=gateway_inference::user_through_service_gateway_delegation_keeps_the_intersection)"`: 6 passed.
  - `env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'an administrator reads Gateway calls'`: 1 passed; captures for every tab, light/dark, 1440/390, no sideways scroll.
  - TS (after `mise run ts:build:testing`): `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/gateway-streaming.test.ts -t "status counts the streamed call's metadata row and reports no quota"`: 1 passed.
  - Python (after `mise run py:setup`): `cd sdks/wyrd-sdk-python && uv run --no-sync python -m pytest -q -m integration 'tests/integration/test_gateway_inference.py::test_status_reports_the_request_quota_a_refused_call_met'`: 1 passed.
- `pnpm exec vitest run src/lib/gateway.test.ts` (wyrd-ui): 6 passed.
- `mise run ui:check`: svelte-check clean, 134 passed.
- `mise exec -- cargo fmt --all -- --check`: clean. `mise run lints`: clean; `cargo clippy --locked -p wyrd-server --all-features --all-targets -- -D warnings` after the last test edit: clean.
- `mise run codegen:check`: clean. `mise run check:tenant-isolation`: "tenant isolation check passed".

After a second merge of `change/wyrd-ui-refresh` (750700ab5, TASK-009 integration; conflicts in `icons.ts` and the Settings `+layout.svelte` resolved by keeping both the Gateway and Data expiration entries), these were rerun green: fmt check, `mise run ui:check` (134 passed), `codegen:check`, `check:tenant-isolation`, `mise run lints`, and the Gateway browser journey (1 passed).

Fixed while proving: the journey's cooldown step first ran after the price was removed, so calls were refused `WYRD_GATEWAY_422_COST_UNBOUNDED` under the budget; it now runs before the removal, and a failing provider's 503 passes through (not 502). The first budget-facts layout pushed Remove out of the 1440 table; the facts moved to their own row.

## UI performance remediation

This section answers audit `review/ui-performance-audit/TASK-005.md`, findings
UIPERF-005-1 to UIPERF-005-8. The fixes are in commits d4910689e, 02910d83c and
05ea14902.

Selectors below use these prefixes:

- `RS` = `CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0 mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server`
- `VT` = `mise run ui:check`, which runs vitest on the named test.
- `BJ` = `(CARGO_BUILD_JOBS=4 mise run ts:build ::: ts:build:testing ::: build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '<name>')`

### Fixes

- **UIPERF-005-1.** Overview makes one Bifrost read. It reads `bifrost.gateway.calls` once:
  - `unnest(array_prepend(NULL, usage))` produces exactly one marker row per call, so call counts, costs and percentile inputs are never multiplied.
  - `GROUPING SETS` produces totals, buckets, per-model and per-currency rows.
  - `FILTER` and `CASE` keep exact `DECIMAL` sums and `percentile_cont`.
  - The Overview view and that read are the page's only calls.
- **UIPERF-005-2.** `requested_deployment` is a managed column of `bifrost.gateway.calls` with a Bloom filter. The layout is `attributed_layout(hourly, "started_at", ["call_id", "requested_deployment"])`.
  - The Overview filter binds `requested_deployment = $3`.
  - It does not get a sort key: the managed environment, service, version and time keys already fill Bifrost's four. Adding a fifth fails `SortKey/TooManyKeys` at server start.
  - Existing warehouses keep their old files until rebuilt under the built-in schema rule (`architecture/wyrd-design.md`, "Gateway pricing and status").
- **UIPERF-005-3.** These administration views are bounded and keyset-paged, at most 200 rows, with an `after`/`limit` and `next` cursor:
  - `GET /gateway/views/{overview,deployments,controls,pricing,inventory}`.
  - Pricing history is a separate page (`model`, `before`), newest first.
  - Controls reads no price history.
- **UIPERF-005-4.** Saves are section or model mutations, each with a fixed statement count:
  - `PATCH /gateway/governance` makes one section edit.
  - `POST /gateway/model-prices` and `POST /gateway/model-prices/retire` each make one set-based write.
  - The full `PUT` replacement is a set-based upsert.
  - No save reads the stored policy first.
- **UIPERF-005-5.** The views build status from configuration SQL and in-memory health only, so they prepare no inference secret and make no KMS call.
- **UIPERF-005-6.** Each tab reads one joined view, and the policy row is read once.
  - Controls takes Role names from the Settings layout result.
  - The partial index `gateway_model_pricing_active_idx` (migration `20261125005100`) keeps the in-force and currency lookups off retained history.
- **UIPERF-005-7.** Secrets reads `GET /gateway/views/inventory`, one joined, keyset-paged statement for credentials and their deployment usage. It is one Gateway HTTP call.
- **UIPERF-005-8.** `GET /principals/choices` returns `{principal_id, label}` pages, at most 200 per page, plus an `ids` batch for stored subjects beyond page one.
  - It hides deleted, `tenant_admin` and foreign principals, and keeps suspended ones selectable.
  - It returns no member counts.

### Closure table

Each statement count comes from `StatementLog::capture(...).naming(GATEWAY_TABLES | auth tables).committed()`. That is the actual statement stream that `sqlx` executes, not a match on the SQL text. The post-commit warm refresh is excluded and listed under the known limits below. Scan counts come from `EXPLAIN ANALYZE` executed through Bifrost: the test counts the plan's scan operators and reads `files_opened` and `output_rows`.

| Finding | Required proof | Test | Assertion | Selector | Result |
|---|---|---|---|---|---|
| 005-1 | Loader request count | `gateway.test.ts` "each Gateway tab reads one administration view, and Overview one scan of its calls" | Overview issues exactly 1 view request and 1 `bifrost.query`; the old two-operation expectation is removed | `VT` | pass |
| 005-1 | Executed-plan scan count; refusals; interpolated p50/p95 | `ui-pages.integration.test.ts` "the Gateway Overview reads its calls in one scan, and a deployment filter prunes the other deployments" | Overview plan scan count = plain `SELECT` reference = 1. Totals `{requests:8, failed:1, refused:1, unpriced:6}`. openai p95 equals the interpolated percentile of the raw latencies. Tokens are 400k/200k and 200k/100k. The failed and refused calls carry no usage, which covers empty usage | `BJ` with `-t 'reads its calls in one scan'` | pass |
| 005-1 | Multiple currencies; empty buckets | `gateway.test.ts` "Overview totals come from SQL rows, keep currencies apart, and leave empty buckets as gaps" | Per-currency rows stay separate, and an empty bucket becomes a gap, not a zero | `VT` | pass |
| 005-1 | Percentiles only for displayed groups | **Partially disputed** | One `GROUPING SETS` aggregate evaluates every aggregate for every set, so the currency sets also compute p50/p95. Avoiding that needs a second scan, which is what the finding removes. Measured: 1 scan over 8 rows vs 2 scans before | — | disputed, measured |
| 005-2 | Mixed deployments; constant request count; executed pruning counters | same journey as above | Whole window: `files_opened` 2, `output_rows` 8. `requested_deployment = 'backup'`: `files_opened` 1, rows 2. The nested `requested_model['deployment']` field opens 2, so pruning comes from the column. Request count is 1 read with or without the filter | `BJ` with `-t 'reads its calls in one scan'` | pass |
| 005-2 | Retained file layout | `vala-bifrost-redux` `tables::tests` Bloom pin (`tables/mod.rs:1616`) | `bifrost.gateway.calls` Bloom columns = `["call_id", "requested_deployment"]` | `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/tables::/)'` | 63 passed |
| 005-2 | Sort-key pruning | **Partially disputed** | A deployment sort key is impossible, because the managed keys fill all four slots. The 1-of-2 file pruning above came from file min/max statistics, with the Bloom filter declared as well. Same-file pruning would rely on the Bloom filter alone | — | disputed, measured |
| 005-3 | Fixed request and statement counts; many inactive versions; more than one page; model filter; stable cursor; server order | `pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements` | Seed: 201 deployments, 1000 gpt-4o versions and 201 models. Overview, Deployments, Controls, Pricing and Inventory each cost 1 statement. Deployments returns 200 in order, `next` = `d199`, then the next page is `["d200"]` in 1 statement. Pricing returns 200 models with `next`, and the next page has 2 and no `next`. Pricing history holds only gpt-4o, newest first, with `since == start+999h`; the older page is 1 statement. Controls returns 1 limit and no history | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements)'` | pass |
| 005-4 | P=0, 1, 1000 with the same budget; zero price writes on a limit-only edit; constant full replacement | same test | Full `PUT` costs `[5,5,5]` for P = 0, 1 and 1000. Patch costs 3 statements, with no `INTO`/`UPDATE wyrd.gateway_model_pricing`. Add price costs 4 and retire costs 4, within the audit's 5. The history of older versions is unchanged | same selector | pass |
| 005-4 | One mutation, no read first (client) | `gateway.test.ts` "each save is one section or model mutation, never a read of the stored policy first" | Each save sends 1 request and no GET first | `VT` | pass |
| 005-5 | Zero KMS calls with 1 and many managed keys, including an unavailable KMS; recording, cooldown, price and quota facts | `pg_administration_tests::gateway_credential_inventory_is_one_statement_and_keyless` | The state has no KMS at all, so any secret preparation would fail. Five managed keys are listed. Every view succeeds: dep-c is Active with no cooldown, Controls quotas are empty, Pricing succeeds, Overview recording staged is 0. Each view costs 1 statement | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_credential_inventory_is_one_statement_and_keyless)'` | pass |
| 005-6 | Layout plus page; one policy read; one roles request | `gateway.test.ts` "Controls takes Role names from the Settings layout, so one render lists Roles once" | Layout and Controls together list Roles once | `VT` | pass |
| 005-6 | One configuration statement per view | the two pg tests above | Each view costs 1 gateway statement | as above | pass |
| 005-7 | Joined listing count with multiple, shared and unused credentials and a tenant neighbor; bounded page | `pg_administration_tests::gateway_credential_inventory_is_one_statement_and_keyless` | Inventory costs 1 statement, with usage pairs exactly `shared: dep-a, dep-b` and `managed: dep-c`; `unused` has none. `limit=2` gives `next` = `managed-2`. The neighbor sees only `["neighbor-key"]`. No secret material appears | same selector | pass |
| 005-7 | One Gateway HTTP call in the Secrets loader | `ui-pages.test.ts` "Secrets lists each owner on its own: a refused owner is its problem, never an empty success" | The loader makes 1 Gateway request and 3 requests to other owners | `VT` | pass |
| 005-7 | Credential return journey | `ui-pages.integration.test.ts` "secrets in Settings" | It passes on the real server | `BJ` with `-t 'secrets in Settings'` | pass |
| 005-8 | Request and statement count with more than 200 principals, a selected id beyond page one, suspended entries and a tenant neighbor | `principals::routes::pg_tests::principal_choices_cost_one_statement_per_page` | Seed: 205 services, plus 3 in a neighbor tenant. Each page and the ids batch costs 1 statement. Page 1 has 200 choices, including the suspended one. Page 2 has 5 and no `next`. The ids batch returns `["choice-000", "choice-204"]` | `RS --lib -E 'test(=components::principals::routes::pg_tests::principal_choices_cost_one_statement_per_page)'` | pass |
| 005-8 | Choice fields and cursor only, over HTTP | `pg_principal_roles::principal_choices_page_and_resolve_referenced_ids` | Fields are exactly `["label", "principal_id"]`. Deleted, `tenant_admin` and foreign principals are hidden. The ids batch is exactly `{"choices":[{beyond, "pc-service-204"}],"next":null}`. Validation errors return 400 and a viewer gets 403 | `RS --test integration -E 'test(=pg_principal_roles::principal_choices_page_and_resolve_referenced_ids)'` | pass |
| 005-8 | Second wave only for stored subjects beyond page one | `gateway.test.ts` "a stored subject beyond the first page of choices is named in one batch" | Controls makes exactly 1 `ids` batch call | `VT` | pass |

### Before and after

The counts on each side come from different places:

- "Before" request and statement counts come from the audit's table and findings, at baseline ea8f60ea1.
- "After" counts come from the count tests above. A statement count of 2 for Overview means 1 SQL statement plus 1 Bifrost statement.

Latency was measured with Playwright request timing on page GETs and form POSTs:

- Each figure is the median of 5 runs after 1 warmup, on the same seed, against ea8f60ea1 and 05ea14902.
- The seed: 60 deployments on 1 credential, 1000 tenant pricing versions (20 models × 50), 1 limit and 30 recorded calls.
- The measurement test was temporary and is not committed. Its data is in the scratchpad.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Overview | 4 -> 2 | 3 + 2 scans -> 1 + 1 (1 scan) | 1 -> 1 | 119 ms -> 112 ms |
| Deployments | 4 -> 1 | 3 -> 1 | 1 -> 1 | 68 ms -> 39 ms |
| Controls | 8 -> 3 (+1 `ids` batch only when needed) | 9 (8 SQL + 1 Bifrost) -> 3 | 1 -> 1 (2 only when needed) | 135 ms -> 74 ms |
| Pricing | 3 -> 1 | 3 -> 1 | 1 -> 1 | 104 ms -> 34 ms |
| Pricing history (model selected) | 3 -> 1 | 3 -> 1 | 1 -> 1 | 96 ms -> 41 ms |
| Secrets (Gateway slice) | 5 -> 4 (Gateway 2 -> 1) | Gateway 2 -> 1 | 1 -> 1 | 73 ms -> 40 ms |
| Limits/budgets save | 2 -> 1; budgets 2 since R1 (`PATCH`, then the Controls view) | P+8 (1008 at P=1000) -> 3; budgets since R1: 8 including warming (`PATCH` 3 domain + 4 post-commit warm, then the Controls view's 1) | 2 -> 1; budgets 2 since R1 | 1428 ms -> 179 ms at 05ea14902; budgets since R1: 64.8 ms on the journey fixture (R2 evidence below) |
| Add price override | 2 -> 1 | P+8 -> 4 | 2 -> 1 | 997 ms -> 187 ms |
| Retire price override | 2 -> 1 | P+8 -> 4 | 2 -> 1 | 1020 ms -> 182 ms |
| Full policy PUT | 1 -> 1 | P+6 -> 5 | 1 -> 1 | not measured |
| Principal choices | 1 -> 1 | 2 -> 1 | 1 -> 1 | not measured |
| Views on a cold KMS | — | K KMS calls -> 0 | — | not measured |

Managed columns: none applicable. Overview filters only on `started_at` and `requested_deployment`. It rebuilds no Service, version, environment or Card membership.

### Known limits

- Superseded by the R1 remediation below: every Gateway selector now pages past 200.
- Post-commit warm refresh (6 to 9 statements) still runs after each mutation, and the counts above exclude it.
- The new routes are HTTP-only. They are covered by the server pg tests and the browser journeys.

### Commands and results

All exited 0:

- `mise run fmt`, `mise run lints`.
- `mise run ts:format`, `mise run ts:lints`, `mise run ts:typecheck`.
- `mise run ui:check`: 170 vitest tests passed.
- `mise run codegen:check`.
- `RS --lib -E 'test(/components::gateway::/) | test(/components::principals::/)'`: 95 passed.
- `RS --lib` with the three exact selectors above: 3 passed.
- `RS --test integration -E 'test(=pg_principal_roles::principal_choices_page_and_resolve_referenced_ids)'`: 1 passed.
- `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/tables::/)'`: 63 passed.
- `cargo nextest run --locked -p wyrd-spec --lib -E 'test(/gateway::record/)'`: 6 passed.
- `BJ` with `-t 'Gateway calls|secrets in Settings|reads its calls in one scan'`: 3 passed.

## Price immutability, paging, saves in place and journey remediation

This section answers F6 of `review/gateway-diagnosis/r2-report.md`, the "More" and no-refresh items, and the gateway journey failures that TASK-010's review assigned here. It sits on `change/wyrd-ui-refresh` after the merge of TASK-010.

### Fixes

- **F6, insert-only price versions.** `wyrd.gateway_model_pricing` keeps `active` as its own column, and new entries no longer carry it. Readers merge it back with `entry || jsonb_build_object('active', active)`.
  - `POST /gateway/model-prices` is a plain `INSERT`, so a version that already exists is a unique violation, never an update.
  - The set-based policy write updates only `active` on conflict.
  - Before any write, `replace_governance` compares each resent version's content (without `active`) with the stored row. A difference is refused with `WYRD_GATEWAY_409_RESOURCE_CONFLICT`, `details.field = pricing[i]`, and nothing is applied. An identical resend writes nothing.
  - Retire, omission and delete set only `active`.
  - The `PUT` OpenAPI entry lists the 409. `architecture/wyrd-design.md` "Gateway pricing and status" states the rule.
- **More past 200.** Deployments ("More deployments"), Pricing ("More models") and Secrets ("More provider keys") follow the repository's `?after=` keyset link.
  - Secrets reads `GET /gateway/views/credentials?after=`.
  - When the `?key=` credential is not on the current page, Secrets makes one `?name=` read for it. `GatewayViewQuery.name` filters the same statement.
- **No refresh after save.** Every Gateway form uses `update({ reset: false, invalidateAll: false })`.
  - Limits, budgets, status limits, fallback and capture apply the mutation's answer to the card in place.
  - Price and unprice re-read only the saved model's pricing view, because the server derives in-force prices.
- **Journey separation.** `settled_calls` and its context reads count only `WHERE NOT refused`. `harness::refused_calls` reads refused rows (`error_code`, `attempt_count`, `usage`, `cost`) so each journey asserts its refusals by code.
  - `assert_tenant_calls` counts all retained rows and waits for one span per answered row, since a refusal never dispatches.
  - The peer fixture `submit_partial_resolved_model` supplies `requested_deployment`, `refused`, `timing`, `attempts` and `budget_pricing_versions`.

### Closure table

| Item | Test | Assertion observes | Selector | Result |
|---|---|---|---|---|
| F6 insert-only; pre-existing rows unchanged; conflict refused; retire sets only `active` | `pg_administration_tests::gateway_governance_retains_referenced_pricing` | A legacy v0 row seeded by SQL, with `active` in its entry, keeps its `version`, `effective_at` and `entry` text across put, identical resend, changed resend (409 `pricing[0]`, contents unchanged), replace, retire and delete. New entries hold no `active` key. Only the `active` flags change | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_governance_retains_referenced_pricing)'` | pass |
| A call before a price change keeps its cost and version | `pg_invocation_tests::a_price_change_values_only_calls_admitted_after_it` | A call parked mid-flight across `add_price` settles with `pricing_versions == ["a-v1"]` and cost 0.0006. A call admitted after the change has the new version and cost 0.0012 | `RS --lib -E 'test(=components::gateway::pg_invocation_tests::a_price_change_values_only_calls_admitted_after_it)'` | pass |
| Fixed statement counts after F6 | `pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements` | Unchanged counts: views cost 1 each; PUT `[5,5,5]`; patch 3; add and retire 4 each | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements)'` | pass |
| Secrets `name` read | `pg_administration_tests::gateway_credential_inventory_is_one_statement_and_keyless` | `?name=` costs 1 statement, returns that credential with `dep-a, dep-b`, and never a neighbor tenant's key | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_credential_inventory_is_one_statement_and_keyless)'` | pass |
| Saves answer in place (loader) | `gateway.test.ts` "each save is one section or model mutation ... and answers what the card shows in place" | Limits returns the stored sections. Fallback PUT and DELETE return the stored or cleared fallback. Price and unprice make one mutation, then one GET of the model's pricing view | `VT` | pass |
| Secrets paging (loader) | `ui-pages.test.ts` Secrets tests | With no `after`, `next` is null. A paged read follows `after`, then a `name=zz-key` read for the selected key, and returns `next = openai-p` with both keys listed | `VT` | pass |
| No reload after save (browser) | `ui-pages.integration.test.ts` "an administrator reads Gateway calls, prices a model, saves limits and budgets, ..." | No `__data.json` request after the price save, the limits and budgets saves, or the override removal. Status limits shows "No changes." | `BJ` with `-t 'Gateway'` | 2 passed (with the Overview scan journey) |
| Answered vs refused, compatible | `compatible::configured_gateway_headers_are_authorized_and_captured` | Context rows are answered only. 3 refused rows are `{error_code: WYRD_VALA_403_BIFROST_CARD_SCOPE, attempt_count: 0}` | `J -E 'test(=compatible::configured_gateway_headers_are_authorized_and_captured)'` | pass |
| Answered vs refused, resilience | `resilience::gateway_capacity_paces_streams_isolates_tenants_and_recovers` | The second tenant has 3 + concurrent answered rows and 3 `WYRD_GATEWAY_429_LIMIT_EXCEEDED` refusals with `attempt_count 0`. It retains 6 + concurrent rows, and every answered row has its span | `J -E 'test(=resilience::gateway_capacity_paces_streams_isolates_tenants_and_recovers)'` | pass |
| Answered vs refused, native (N2) | `native::gateway_api_key_exchange_is_scoped_cached_and_revocable` | The first tenant has 5 answered calls and 2 `WYRD_PERMISSION_403_DENIED_RBAC` refusals. The second tenant has 1 answered call and 1 `WYRD_GATEWAY_404_MODEL_UNAVAILABLE` refusal from before its deployment | `J -E 'test(=native::gateway_api_key_exchange_is_scoped_cached_and_revocable)'` | pass |
| Peer fixture timing | `peer::oracle_only_gateway_captures_through_the_peer_scribe` | The peer Scribe accepts and captures the complete row | `J -E 'test(=peer::oracle_only_gateway_captures_through_the_peer_scribe)'` | pass |
| Vault | `vault::vault_credentials_rotate_and_fail_closed_when_the_latest_version_goes_away`, `vault::vault_refuses_bad_references_and_fails_closed_on_denied_or_unreachable_reads` | Unchanged Vault journeys | `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise run test:gateway:vault:inner'` | 2 passed |

`J` = `WYRD_TEST_GATEWAY_PROVIDER_KEY=sk-native-upstream mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all <filter>"`. The repository has no outer `test:gateway:vault` task; `test:gateway:vault:inner` is what `test:gateway:journey` and `test:gateway:gate` compose.

### Before and after

| Interaction | Before | After |
|---|---|---|
| Limits, budgets, status limits, fallback or capture save | 1 mutation, then a full page reload: the page loader and the Settings layout loader re-run (3 + 3 reads) | 1 mutation, 0 reads |
| Add or retire a price | 1 mutation, then a full page reload | 1 mutation, then 1 pricing-view read for that model |
| Re-sending a stored price version with new content | silently overwrote the stored entry | refused with 409, nothing applied |
| Retire, omit or delete a price | rewrote the entry JSON | updates only `active` |
| Gateway journeys (compatible, resilience, native, peer) | 4 failed | 4 passed |

### Commands and results

All exited 0:

- `mise run fmt`; `cargo clippy --locked --workspace --all-features --all-targets -- -D warnings` (the first `mise run lints` step).
- `mise run codegen:regen` (adds `GatewayViewQuery.name` to `sdks/wyrd-sdk-ts/wyrd/src/card-types.ts`), then `mise run codegen:check`.
- `mise run ui:check`: svelte-check clean, 171 vitest tests passed.
- `mise run check:tenant-isolation`: passed.
- `RS --lib` with the four exact selectors above: 4 passed.
- `J` with the four journey selectors above in one lifecycle: 4 passed.
- `test:gateway:vault:inner` in its lifecycle: 2 passed.
- `BJ` with `-t 'Gateway'`: 2 passed. `BJ` with `-t 'secrets in Settings'`: 1 passed.

## R1 remediation: bounded pricing listing, reachable selectors, percentile dispute, coherent budget facts

This section answers `review/uiperf-005-r1/TASK-005-R1-bounded-pricing-and-ui-facts.md` (FIND-TASK-005-9 to 12), reviewed at candidate a4504099e. It sits on `change/wyrd-ui-refresh` at 21a88d55d (merge 3956b39c8). The F6, cost-pinning and answered/refused tests above are unchanged and were rerun.

### Fixes

- **FIND-9, bounded model enumeration.** `PRICING_VIEW_SQL` no longer runs `SELECT DISTINCT ... LIMIT` over retained versions. A recursive `priced` term seeks the primary key `(data_tenant_id, deployment, model, version)` once per distinct `(deployment, model)`, after the cursor, and stops at the page size. The union with deployed models, inactive-only models, in-force selection, order, `after`/`next` and RLS tenant isolation are unchanged. It is still one statement and one HTTP view call, with no new index or table.
- **FIND-10, reachable selectors.** The loader now passes the cursors it used to drop: Overview's `next`, and Controls' deployment `next` and `principalsNext`. A new `more` action reads exactly one page after the last shown entry from that list's owner: `GET /admin/gateway/views/overview?after=`, `GET /admin/gateway/views/controls?after=`, or `GET /principals/choices?after=`. `More.svelte` appends the page in place, with no `invalidateAll` and no reload.
  - Overview: "More deployments". Controls: "More people and services" and "More deployments".
  - Initial loads are unchanged. A selected deployment and stored subjects beyond the shown pages stay selectable. Stored subjects are still resolved by the one `ids` batch.
- **FIND-11, percentile dispute.** The query is retained, with measurements of the disputed query itself (below).
- **FIND-12, coherent budget facts.** The budgets action follows its `PATCH` with one bounded `GET /admin/gateway/views/controls?limit=1` and answers its `quotas`. These are enforcement's facts computed from the stored governance, so no browser math is involved. Controls replaces its quota state from that answer. If the read fails, the facts become `quotas: null`, which renders "Enforcement status could not be read", never the replaced limit. Unsaved edits still read the stored budget's facts.

### Closure table

| Finding | Test | Assertion observes | Selector | Result |
|---|---|---|---|---|
| 9 | `wyrd-sql` `queries::gateway::pg_tests::pricing_listing_seeks_each_model_once_however_long_its_history` | Seed: an inactive-only model with 10,000 versions, an active model, a history-only model, a deployed-only model and a neighbor tenant's model. Pages of 2 list exactly `[dep-a/hist, dep-a/live]` then `[dep-b/deployed, dep-c/old]`, then nothing. Only `live` has an in-force price, and the neighbor's model never appears. `EXPLAIN (ANALYZE, FORMAT JSON)` of a 200-row page: every `gateway_model_pricing` node is an index scan, and the rows they produced or discarded, times loops, are under 50 (measured 5). Against the old DISTINCT query the same test fails: 10,004 rows, through a Seq Scan | `RS` with `-p wyrd-sql --lib -E 'test(=queries::gateway::pg_tests::pricing_listing_seeks_each_model_once_however_long_its_history)'` | pass |
| 9 | `pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements` | Unchanged Pricing pages over 1000 versions and 201 models: same order, cursors and statement counts | `RS --lib -E 'test(=components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements)'` | pass |
| 10 | `gateway.test.ts` "a select pages past its first 200 choices one bounded owner read per More, and never on load" | Loads make the same calls as before (Controls: its view and one choices page; Overview: its view) and return the cursors. Each `more` makes exactly 1 owner request with `after` and returns its page and `next`. An unknown list is a 400 with no request | `VT` | pass |
| 10 | `ui-pages.integration.test.ts` "an administrator picks a deployment and a principal beyond the first page of choices" | 201 deployments and 201 more services. Overview offers 200 names; one More is 1 POST and makes 201 available. Choosing `d-200` puts it in the URL and filters the stats to its 2 of 3 calls, and the select keeps `d-200`. In Controls, each More is 1 POST until no cursor is left; then a limit for `gw-choice-200` on `d-200` saves, and reads back as that principal (`ids` resolves its label) and that deployment. No `__data.json` request at any point | `BJ` with `-t 'beyond the first page'` | pass |
| 11 | measurement below; `gateway.test.ts` "each Gateway tab reads one administration view, and Overview one scan of its calls" | The pinned SQL keeps one `FROM bifrost.gateway.calls`, `GROUPING SETS`, exact `percentile_cont` and the marker-row counting | `VT` | pass, disputed with measurement |
| 12 | `gateway.test.ts` "each save is one section or model mutation ..." | A budget save is `PATCH` then `GET /admin/gateway/views/controls?limit=1` and answers that view's quotas. When the view cannot be read it answers `quotas: null` | `VT` | pass |
| 12 | `ui-pages.integration.test.ts` "an administrator reads Gateway calls, prices a model, saves limits and budgets, ..." | A real server budget of $50 with nonzero consumption. The unsaved edit to 75 leaves the facts unchanged. After saving 75, status reports limit 75 at the same consumption, and the row shows `Limit $75.00, <status remaining> left` and no `$50.00`. No `__data.json` request | `BJ` with `-t 'Gateway calls'` | pass |
| F6, cost pinning, Secrets name | `gateway_governance_retains_referenced_pricing`, `a_price_change_values_only_calls_admitted_after_it`, `gateway_credential_inventory_is_one_statement_and_keyless` | Unchanged | the selectors above | pass |

### FIND-11 measurement

- **Fixture.** One `routed` real server and Bifrost. 3,000 Chat Completions calls through the local provider, over 2 deployments and 10 models (10 deployment models), flushed. The 24h Overview window has 23 result rows.
- **Method.** The same `nodeExecutor` request. The three forms are interleaved for 15 rounds after 1 warmup each, and wall time is taken per request. The case was temporary and is not committed; its raw samples are in the session scratchpad (`pct.json`, `pct2.json`).
- **Forms measured:**
  - *retained*: today's one-scan query.
  - *none*: the same one scan with both percentiles replaced by `NULL`. No one-scan form can do less percentile work, so this bounds any selective one-scan target.
  - *split*: the conventional selective form. It is the retained aggregation without percentiles, `UNION ALL` a second grouped aggregation computing p50/p95 only for `(at)` and `(deployment, model)`.

| Form | Executed scans (files) | Median ms | Samples ms |
|---|---|---|---|
| retained | 1 (1) | 100.8 | 102.2, 103.6, 103.1, 100.4, 96.3, 95.5, 101.0, 96.5, 100.4, 100.3, 100.8, 97.6, 105.6, 102.0, 107.5 |
| none (lower bound) | 1 (1) | 89.3 | 86.7, 87.8, 92.1, 93.7, 93.0, 87.9, 91.5, 86.7, 87.7, 89.3, 93.9, 87.7, 92.6, 86.8, 109.8 |
| split (selective) | 2 (2) | 109.6 | 107.5, 111.9, 105.1, 120.3, 104.8, 110.4, 101.2, 102.5, 109.6, 108.4, 106.2, 112.3, 112.0, 116.9, 119.2 |

An earlier run of retained and none on the same fixture gave medians of 86.2 and 78.6 ms. The request, statement and wave counts are 1, 1 and 1 for every form.

`GROUPING SETS` evaluates every aggregate for every set, and an aggregate's `FILTER` cannot test `grouping()`. So the only selective form is a second aggregation, and Bifrost scans the table again for it. That form is 8.8 ms (9%) slower than the retained query. Even dropping every percentile saves at most 11.5 ms (11%), and no selective one-scan query can reach that bound. The retained query is the fastest correct form measured, so it stays. The 1-versus-2-scan evidence and the page medians recorded above are kept as they were.

### Before and after

| Interaction | Before (a4504099e) | After |
|---|---|---|
| Pricing listing, one model with 10,000 retained versions | DISTINCT over the history: 10,004 pricing rows, Seq Scan, 3.75 ms executed | 5 pricing rows, index seeks only, 0.21 ms executed |
| Choosing a deployment or principal past the first 200 | impossible | 1 bounded owner read per More; initial load unchanged |
| Budget save | 1 HTTP mutation (3 domain + 4 post-commit warm = 7 gateway statements), facts left stale | 2 HTTP requests in 2 sequential waves (`PATCH` 7 gateway statements, then the Controls view's 1: 8 including warming), facts current; 64.8 ms median end to end (R2) |
| Limits, fallback or capture save | 1 HTTP mutation; patch costs 7 gateway statements including warm | unchanged |
| Price add or retire | `POST` (4 domain + 4 warm = 8) then 1 pricing view read, 9 gateway statements | unchanged |

The end-to-end counts come from the full `StatementLog` of the same pg test, not its `committed()` prefix, printed temporarily: patch 7 gateway statements of 9, add 8 of 10, retire 8 of 10. The domain counts pinned above stay 3, 4 and 4.

### Commands and results

All exited 0:

- `mise run fmt`, `mise run lints`, `mise run check:tenant-isolation`.
- `mise run ui:check`: svelte-check clean, 172 vitest tests passed.
- `RS -p wyrd-sql --lib` with the FIND-9 selector: 1 passed.
- `RS --lib` with the four wyrd-server selectors above: 4 passed.
- `BJ` with `-t 'Gateway calls|beyond the first page'`: the extended Gateway journey passed. The first paging run failed because it assumed two pages of principals while the tenant has more. The fixed journey, rerun with `-t 'beyond the first page'`, passed.
- `codegen:check` was not rerun: no contract or projection changed.

## R2 remediation: one-scan selective percentiles and budget-save timing

Both findings needed evidence only. No shipped code changed, so no SQL read changed and the read-budget gate does not apply. Every measurement below ran at 3e5a25aea, which is 358f13dfc merged with `change/wyrd-ui-refresh` at 35a84db50. The measurement cases were temporary and are not committed. Their raw JSON is in the session scratchpad (`pct3.json`, `save-r2.json`).

### Closure table

| Finding | Outcome | Evidence |
|---|---|---|
| FIND-11 | **Disputed, measured.** The conventional one-scan selective form is correct but 84% slower, so the retained query stays | Table below |
| FIND-12 | **Closed.** A budget save is 2 HTTP requests in 2 sequential waves and 8 gateway statements including warming. It takes 64.8 ms median from the click to the end of the facts response | Table below; both tables above are updated |

### FIND-11: one-scan selective percentiles

- **Form measured: *selective*.** It is one scan and one aggregation pass. Each call row is repeated once per displayed grouping set, using `unnest(make_array(0, 1, 2, 3, 4)) AS s`. The `g_*` flags and grouping keys are derived from `s` and masked to `NULL` outside their set. A plain `GROUP BY s, g_at, g_model, g_currency, at, deployment, model, currency` replaces `GROUPING SETS`. The percentile inputs are CASE-masked to `NULL` outside the displayed sets: `p50` over `CASE WHEN u IS NULL AND s = 0 THEN latency_s END` (buckets only) and `p95` over `CASE WHEN u IS NULL AND s < 2 THEN latency_s END` (buckets and models). The output columns and order are the retained query's, so `shapeOverview` is unchanged.
- **Correctness check.** In the same case, `shapeOverview` of both forms was deep-equal, unfiltered and with `deployment = backup`. The fixture gave 3,000 requests, 2,850 unpriced, `112.500000000000` USD and 20 model rows.
- **Fixture and method.** The FIND-11 R1 fixture: 3,000 Chat Completions calls over 2 deployments × 10 models, plus 1 price, flushed. Both forms went through the same `nodeExecutor` `bifrost.query` with a 24h window. Each had 1 warmup, then 15 interleaved rounds timed by wall clock per request. `EXPLAIN ANALYZE` was taken afterwards.

| Form | Executed scans (files) | Rows into the aggregate | Aggregate | Aggregate compute | Median ms | Samples ms |
|---|---|---|---|---|---|---|
| retained | 1 (1) | 9,000 | `Partial` + `Final` (parallel) | 25.2 + 2.2 ms | 102.6 | 100.0, 99.1, 107.4, 105.5, 103.3, 102.9, 102.5, 99.4, 104.4, 101.2, 99.8, 102.6, 99.9, 103.0, 103.7 |
| selective (one scan) | 1 (1) | 45,000 | `Single` | 69.8 ms | 188.5 | 186.7, 187.8, 186.3, 187.6, 189.2, 189.9, 186.5, 189.2, 187.7, 189.3, 193.6, 188.7, 189.0, 187.2, 188.5 |

Selective plan, from the top: `SortExec` (44 rows) → `ProjectionExec` → `AggregateExec mode=Single` grouped by `s, g_at, g_model, g_currency, at, deployment, model, currency` (44 rows, 69.82 ms) → 4 × `ProjectionExec` (45.00 K rows) → `ProjectionExec` (9.00 K, the usage `unnest`) → `DataSourceExec` (3.00 K rows, 1 file).

Retained plan: `SortExec` → `ProjectionExec` → `AggregateExec mode=Final` (2.22 ms) → `AggregateExec mode=Partial` (25.19 ms) → 2 × `ProjectionExec` (9.00 K rows) → `DataSourceExec` (3.00 K rows, 1 file).

Selective SQL, as run (`$1`/`$2` window, `$3` bucket):

```sql
SELECT g_at, g_model, g_currency, at, deployment, model, currency,
  count(*) FILTER (WHERE u IS NULL) AS requests,
  count(*) FILTER (WHERE u IS NULL AND outcome <> 'succeeded' AND NOT refused) AS failed,
  count(*) FILTER (WHERE u IS NULL AND refused) AS refused,
  count(*) FILTER (WHERE u IS NULL AND cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR has_usage)) AS unpriced,
  CAST(sum(CAST(cost AS DECIMAL(38, 12))) FILTER (WHERE u IS NULL) AS VARCHAR) AS cost,
  CAST(sum(CAST(u['quantity'] AS DECIMAL(38, 0))) FILTER (WHERE u['unit'] = 'tokens' AND u['dimension'] = 'input_tokens') AS VARCHAR) AS input_tokens,
  CAST(sum(CAST(u['quantity'] AS DECIMAL(38, 0))) FILTER (WHERE u['unit'] = 'tokens' AND u['dimension'] = 'output_tokens') AS VARCHAR) AS output_tokens,
  CAST(sum(CAST(u['quantity'] AS DECIMAL(38, 0))) FILTER (WHERE u['unit'] = 'tokens' AND u['dimension'] = 'cache_read_input_tokens') AS VARCHAR) AS cache_read_input_tokens,
  percentile_cont(0.5) WITHIN GROUP (ORDER BY CASE WHEN u IS NULL AND s = 0 THEN latency_s END) AS p50,
  percentile_cont(0.95) WITHIN GROUP (ORDER BY CASE WHEN u IS NULL AND s < 2 THEN latency_s END) AS p95
FROM (SELECT s,
        CASE WHEN s = 0 THEN 0 ELSE 1 END AS g_at,
        CASE WHEN s IN (1, 2) THEN 0 ELSE 1 END AS g_model,
        CASE WHEN s IN (2, 3) THEN 0 ELSE 1 END AS g_currency,
        CASE WHEN s = 0 THEN at_ END AS at,
        CASE WHEN s IN (1, 2) THEN deployment_ END AS deployment,
        CASE WHEN s IN (1, 2) THEN model_ END AS model,
        CASE WHEN s IN (2, 3) THEN currency_ END AS currency,
        outcome, refused, cost, has_usage, latency_s, u
      FROM (SELECT *, unnest(make_array(0, 1, 2, 3, 4)) AS s
            FROM (SELECT date_bin($3::interval, started_at) AS at_, requested_deployment AS deployment_,
                         requested_model['model'] AS model_, outcome, refused, cost, currency AS currency_,
                         usage IS NOT NULL AS has_usage,
                         date_part('epoch', terminal_at) - date_part('epoch', started_at) AS latency_s,
                         unnest(array_prepend(NULL, usage)) AS u
                  FROM bifrost.gateway.calls
                  WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz) AS scoped) AS per_set) AS keyed
GROUP BY s, g_at, g_model, g_currency, at, deployment, model, currency
ORDER BY g_at, at, deployment, model, currency
```

The selective form skips percentile work outside the displayed sets. But to do that in one pass it must give every row a set index, which multiplies the aggregate's input by the number of sets (9,000 → 45,000 rows). DataFusion then plans that keyed aggregate, with its ordered-set percentiles, as one `Single`-mode pass rather than the retained query's parallel `Partial`/`Final` pair. It is 85.9 ms (84%) slower. The R1 *none* bound, 89.3 ms with no percentiles at all, still caps what any one-scan form could save, at 11.5 ms. Both forms that compute percentiles only for the displayed groups have now been measured. The two-scan split is 9% slower and the one-scan mask is 84% slower. So the retained query stays. All R1 measurements and revisions above are kept as they were.

### FIND-12: budget-save timing

- **Path timed.** The Controls page's budget Save posts `?/budgets` to the BFF. The action `PATCH`es `/admin/gateway/governance-policy` (wave 1), then reads `/admin/gateway/views/controls?limit=1` (wave 2), and answers with both. The browser sends exactly 1 request per save; the temporary case asserted this. No page reload happens.
- **Requests and statements.** 2 HTTP requests from the BFF to the server, in 2 sequential waves. `PATCH` is 7 gateway statements (3 domain + 4 post-commit warm), then the Controls view is 1: 8 in all including warming. These are the R1 `StatementLog` and `gateway.test.ts` counts.
- **Fixture.** The "Gateway calls" journey's own seed: 1 credential, 1 deployment (`openai`, `gpt-4o`), metadata capture, 1 price override, a stored limit and a tenant USD budget, plus its few recorded calls. This is not the 60-deployment, 1,000-version seed behind the historical 179 ms (05ea14902), so the two figures are not a before/after pair.
- **Method.** A temporary block ran right after the journey's save of 75. It made 16 saves of distinct amounts (76 to 91) through the real form. The first was discarded as warmup. For each save it measured three things:
  - *click → response end*: `performance.now()` from the Save click until Playwright's `response.finished()` for `?/budgets`.
  - *request timing*: Playwright's `request.timing().responseEnd` for the POST.
  - *click → facts*: until the enforcement row shows `Limit $<amount>`.

| Measure | Median ms | Samples ms (15) |
|---|---|---|
| click → response end | 64.8 | 79.3, 64.8, 64.1, 56.5, 70.0, 64.6, 75.8, 75.6, 68.2, 67.3, 56.5, 63.7, 52.7, 70.3, 63.9 |
| request timing (`responseEnd`) | 36.5 | 43.5, 33.0, 35.1, 30.0, 37.5, 40.6, 38.6, 36.5, 43.2, 35.7, 31.7, 36.1, 29.2, 36.6, 39.5 |
| click → facts shown | 67.0 | 81.7, 67.0, 66.5, 59.3, 72.7, 67.0, 78.2, 78.1, 70.0, 69.7, 58.9, 66.6, 54.0, 72.7, 65.7 |

### Commands and results

Both exited 0, with the temporary cases in place; both cases are now removed:

- `CARGO_TARGET_DIR=$PWD/target mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 PCT_OUT=<scratchpad>/pct3.json pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'PERCENTILE MEASUREMENT'`: 1 passed. Shaped Overviews were equal.
- `CARGO_TARGET_DIR=$PWD/target mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 SAVE_OUT=<scratchpad>/save-r2.json pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Gateway calls'`: 1 passed, including the journey's own assertions.

Not run, because no UI or query code changed: `ui:check`, `fmt`, `lints`, the read-budget gate and `check:tenant-isolation`.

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
