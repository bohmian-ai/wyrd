---
id: TASK-002
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-005, REQ-030]
start_after: []
review_after: [TASK-003]
---

# Observe Overview and removal of obsolete GenAI navigation

## Outcome and scope

An engineer opens Observe Overview, selects range/Service/environment and follows
coherent signal summaries into existing investigations. Own Overview composition,
server aggregates, navigation removal and its Save as dashboard integration.
Existing Logs/Metrics/Traces continue to work; no second signal implementation.

## Existing owners and connected flow

Reuse `observe/+layout.*`, `observe-host.ts`, `src/lib/server/support.ts` and
`packages/ui/src/lib/observe.ts` signal/query owners. Inputs are authorized canonical
telemetry and one resolved absolute range. Outputs are independently loaded sections,
labelled observed populations and contextual links. TASK-003 supplies saved-dashboard
creation for Overview copies; implement the independent Overview first, then exercise
the real copy API before review. Never use the mock's weighted quantile approximation.

## Ownership and dependencies

Own `wyrd-ui/src/routes/t/[tenantKey]/observe/` Overview/nav and its specific
loaders. TASK-003 owns dashboard routes/components, TASK-008 RUM routes/components.
Coordinate shared Observe layout edits. References: `design/observe-rum-dashboards.md`
Overview section and `design/mock/src/observe/Overview.svelte`.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

Required predecessor outputs are named above. Early UI/transport fixtures are
development aids only; completion proof must consume those real integrated outputs.

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Root count

Maps: REQ-005.

Ingest a real root and nested children, then open Overview for that range. Assert a unique observed-root request count without nested-span inflation.

Proof owner/tier: Real Bifrost/client journey plus loader seam tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Seam: `src/lib/ui-library.integration.test.ts` "TASK-002: Overview counts each observed root once and pools its latency" ingests real OTLP roots with nested children through `WyrdTestServer` and asserts ten roots, not the nested span count; rerunning each chart's `executed` SQL reproduces its rows. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t 'TASK-002'`.
- RED (stub loader): `AssertionError: {"state":"loading"}: expected 'loading' to be 'populated'`. GREEN: `Tests 1 passed | 26 skipped`.
- Journey: `src/lib/ui-pages.integration.test.ts` "TASK-002: Observe Overview investigates one population…" asserts `stat-requests` reads `10` over the seeded range. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'TASK-002'`. GREEN `Tests 1 passed`.
- Bifrost query audit (hard rule 2): one page load is one batch of six concurrent reads, five Bifrost queries and one tenant-scoped registry page. The unit test guards the count: one batch of six, five `bifrost.query` reads that each bind the range as `::timestamptz`, and one `cards.list` read with `kind: 'Service'` and `limit: 200`.

  | Read | Table | Predicates | Answers |
  |---|---|---|---|
  | roots | `bifrost.traces.spans` | range `$1/$2`, selection, root (`parent_span_id IS NULL` or a matching child's trace) | all three trends and the totals, via `GROUPING SETS ((at, environment), (at), ())` |
  | services | `bifrost.traces.spans` | range; selection as a `CASE` flag; `LEFT JOIN` of the range's roots | Services rows (count, errors, pooled p95, latest) and the trace Service/environment choices; `LIMIT 201` |
  | logs | `bifrost.logs.records` | range; selection as `FILTER` | per-Service error logs, totals and log choices; `GROUPING SETS ((key), ())`, `LIMIT 202` |
  | metrics | metrics table | range; selection as `FILTER` | per-Service points, totals and metric choices; `LIMIT 202` |
  | failures | `bifrost.traces.spans` | range, selection, root, `status_code = 2` | Recent failures, `LIMIT 6` |
  | Service Cards | registry (PostgreSQL, not Bifrost) | tenant transaction, `kind = Service`, prerelease included, `limit 200` | each row's Service description (`CardSummary.description`), keyed `name@version`; the projection comes from the same list row, with no per-row read |

  Before: 8 reads per load (the five Bifrost reads plus three separate choice reads). After: 5 Bifrost reads plus 1 registry page, in one concurrent batch. Per interaction: a range preset, brush, environment or Service change reloads the same five; Open in Query runs one read on the Query page. Percentiles are `approx_percentile_cont` over the pooled root population, never averaged.

### S01b — Filtered errors and pooled latency

Maps: REQ-005.

Add unequal duration populations and error roots across Services/environments/buckets. Filter Overview and assert aligned populations, pooled percentiles and labelled sampling/coverage rather than averaged quantiles.

Proof owner/tier: Real Bifrost/client journey plus loader seam tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Seam (same test as S01a) seeds unequal durations and error roots across `checkout` production/staging and asserts the filtered error rate, pooled p50/p95 and the environment/Service choices. RED (before the selection flag): `AssertionError: expected [ [ 'checkout', 'staging' ], …(2) ] to deeply equal [ [ 'checkout', 'production' ], …(2) ]`; GREEN after comparing sorted choices.
- Journey asserts `stat-errors` `20%`, the staging filter reading `1`, and the population label `/root spans.*sampled/s` ("They are the sampled traces Wyrd received, not all traffic").
- Unit `pnpm exec vitest run src/lib/ui-pages.test.ts -t 'TASK-002'` (from `crates/wyrd/wyrd-server/wyrd-ui`): "each Overview section reads on its own…" asserts the sampling label (`/sampled/`), "ledger and meter send no traces", and the read-count guard (5 Bifrost plus 1 `cards.list`). GREEN `Tests 3 passed | 27 skipped`.

### S02a — Contextual investigation

Maps: REQ-005.

Change range/Service/environment, reload and navigate Back, then follow trace/log/metric and Service links. Assert URL-preserved investigation context.

Proof owner/tier: Production browser journey and source-authorized server tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Journey covers range presets (7d), brush-to-zoom (the URL's `from` changes, then Back), Environment and Service selects with reload and Back, the Open-traces/logs/metrics `where` clauses, the signal tabs carrying context back to the Overview, failure Trace links and the Service-link href. RED: `AssertionError: expected '/t/ui-overview/observe' to be '/t/ui-overview/observe/overview'` (the rail still opened Traces). GREEN: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'TASK-002'` `Tests 1 passed | 29 skipped`.
- Unit "the Overview selection lives in the URL…" RED: `expected { last: '1h' } to deeply equal { last: '24h' }`; GREEN.

### S02b — Section isolation

Maps: REQ-005.

Revoke one source permission or omit/fail a signal. Assert current scopes, explicit missing/denied states and independently working sections.

Proof owner/tier: Production browser journey and source-authorized server tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Unit `pnpm exec vitest run src/lib/ui-pages.test.ts -t 'TASK-002'` (from `crates/wyrd/wyrd-server/wyrd-ui`): logs denied and metrics failing leave totals, Services and failures populated; logs read "Not readable" with `WYRD_VALA_403_QUERY_FORBIDDEN`, metrics "Unavailable" with `WYRD_SERVER_503_SERVICE_UNAVAILABLE`; "No traces"/"No logs" never read 0; all-denied is the unauthorized state; nothing sent is the empty state. GREEN.
- Journey: a traces-only key (`scopedApiKey('ui_overview_traces', …)`) sees logs and metrics "Not readable" with the stable code in the stat and coverage, and traces "3 of 3".

### S03a — Copy Overview

Maps: REQ-005.

With TASK-003 integrated, Save as dashboard and reopen/edit the persisted copy. Assert the real shared analytics API/Postgres definition and viewer execution; built-in Overview stays unchanged.

Proof owner/tier: Browser → actual analytics API/Postgres → dashboard journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (after TASK-003 was integrated, merged at 07d6fbcda from 7a875f1fb):
- The Overview toolbar has a "Save as dashboard" form. Its `save` action is in `observe/overview/+page.server.ts`, and `overviewDashboard` builds the request in `src/lib/observe-host.ts`. The action issues one `POST /v1/analytics/assets` through TASK-003's shared `call`/`act` owners, then redirects 303 to `/observe/dashboards/{id}?edit=1`. It issues no Bifrost read. A malformed range is refused with `WYRD_SPEC_400_VALIDATION` before anything is saved.
- The copy is a private dashboard. Its three panels, Requests, Error rate and Latency, sit side by side at `w: 4, h: 6`. Each is an inline chart whose SQL is that trend's own portable SQL from `overviewQueries`. The parameters bind `range_start`, `range_end` and `bucket` as the dashboard resolves them, then the selected Service and environment as `service`/`environment` string variables that default to the selection. Its `default_range` is the Overview's absolute range or preset.
  - The selection is bound as variables, not as the `service`/`environment` roles. Those roles fail when the viewer selects nothing, while the variables open on what the reader saw and stay editable in the dashboard toolbar.
  - The dashboard buckets by its own `ResolvedRange::bucket` (at most 200 points), not by the Overview's 30-point bucket. Counts are exact either way.
- Unit test `ui-pages.test.ts` "TASK-002: Save as dashboard creates one editable copy…". It asserts that each panel's SQL equals the Overview chart's SQL, that there is one binding per placeholder, the variables and default range, the preset/no-selection form, the single POST with the exact body, the redirect, that no telemetry client is used, and the 400 refusal. Command (from `crates/wyrd/wyrd-server/wyrd-ui`): `pnpm exec vitest run src/lib/ui-pages.test.ts -t 'TASK-002'`, result `Tests 4 passed`.
- Journey `ui-pages.integration.test.ts` "TASK-002: Observe Overview investigates…", S03a block:
  - It opens the Overview filtered to checkout/production (9 requests) and clicks Save as dashboard. It lands on the copy in edit mode.
  - Through the TS SDK `Analytics`, it reads the persisted Postgres definition: title, revision 1, edit access, panel titles, variable defaults and the absolute default range.
  - It runs `executeDashboard` as the viewer: all three panels are populated, and the Requests panel sums to exactly 9.
  - In the browser the Requests panel draws. Renaming and Save stores revision 2 of the copy alone.
  - The built-in Overview still reads 10 with its charts, and the owner holds exactly one dashboard.
  - Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'TASK-002'`, result `Tests 1 passed`.
- The mock has no Save control, so the "Save as dashboard" button is a spec-required addition (REQ-005). The Overview tabs gain Dashboards, and the Dashboards layout's Overview tab is now a link instead of disabled, with its GenAI tab removed (REQ-001 navigation removal).
- No missing-behavior RED was captured for S03a. The behavior was built together with the merge, and per the 2026-11-25 process ruling the proof here is behavioral. Build target: `POST /v1/analytics/assets`, then `/assets/{id}/copy` (records `provenance.copy`), then `/dashboards/{id}/execute`, with each chart's `executed` portable SQL as the saved definition.

### S04a — Navigation and visual proof

Maps: REQ-001, REQ-005.

Open Overview and existing signal pages in both modes and narrow/desktop widths. Assert GenAI is absent, existing routes remain usable, missing telemetry is not zero and approved Overview composition is preserved.

Proof owner/tier: Existing UI component/browser runner and visual comparison; retain existing signal proof.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Journey S04a block: light and dark at 320/390/768/1000/1440, `scrollWidth <= width`, Services and Signal coverage regions visible, GenAI tab absent, rail Observe opens `/observe/overview` with `aria-current`. Existing signal journeys "authenticated traces and spans" and "observe boards match approved canvas": `Tests 2 passed`.
- Mock fidelity (hard rule 1), unit "TASK-002: the Overview trends, freshness and delays follow the approved mock". RED: `AssertionError: expected '0 0 560 56' to be '0 0 560 140'`. GREEN: `Tests 3 passed | 27 skipped`. It asserts:
  - each trend is a 140px plot with its unit (spans / % of spans / seconds), five gridlines, a latest-value key, Open in Query and no SQL footer;
  - Open in Query navigates to `/query` with the chart's own SQL and binds;
  - absolute and preset freshness ("Last 24 hours to HH:MM UTC");
  - lagging traces show the Partial pill and note, the "· through HH:MM UTC" requests suffix and a Delayed coverage row;
  - a stopped Service shows a warn pill in Last signal and is named in the note.
- The journey asserts the Requests plot box is 140px tall with its unit and key, and that Open in Query → Run → Back works in the TASK-007 workbench (the SQL textbox and `Bind $1` hold the chart's SQL and range).
- Side-by-side screenshots (production `WYRD_UI_CAPTURE_DIR`, mock `node selfcheck.mjs --shots`, `observe-populated`/`observe-partial`) were taken at the mock's 1440/390 breakpoints in both modes. Production matches the mock's composition: toolbar; five stats; population label; three trend cards with title + muted subtitle, unit, axes and latest-value key; Services table with blue Service links, version line, Last signal ages and signal links; Recent failures with the operation in bold; Signal coverage with `HH:MM UTC`.
- Service description (maintainer reversal, 2026-11-25). The Services row reads "{description} · {version}", as the mock does, for example "Checkout API · 1.0.0". `CardSummary.description` projects a Service Card's `spec.description` from the same list row, and every other kind gets `None`. It is carried by `wyrd-spec`, the server's `summary_from_row`, the generated TS `card-types.ts` (`codegen:regen`), the Python `CardSummary.description` getter and `.pyi`, and the Rust client through its re-export. `architecture/wyrd-design.md` (Heavy artifacts, Card reads paragraph) records it. Each journey lists `support-desk` (Service, `description: Support agent`) and `support-model` (Model):
  - Rust `declare_and_pull::a_listed_service_names_its_description`. RED (projection disabled): `left: None right: Some("Support agent")`. GREEN: 1 passed. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner >/dev/null 2>&1 && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(=declare_and_pull::a_listed_service_names_its_description)'"`.
  - Python `test_declare_and_pull.py::test_a_listed_service_names_its_description`. RED: `assert None == 'Support agent'`. GREEN: file 14 passed. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner >/dev/null 2>&1 && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -p no:logging tests/integration/test_declare_and_pull.py"`.
  - TS `declare-and-pull.test.ts` "a listed Service names its description and other kinds none". RED: `expected null to be 'Support agent'`. GREEN: 16/16. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner >/dev/null 2>&1; cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/declare-and-pull.test.ts"`. Also `tests/types/card-types.test-d.ts` pins `string | null` (`tsc --noEmit` clean).
  - UI: the unit test asserts `service-what` "Checkout API · v1.0.0" for a described Service and a bare version for one without a description. The journey declares `fixtures/cards/ui_cards/checkout-service.yaml` and asserts "Checkout API · 1.0.0". The seeded checkout telemetry version changed from `v1.0.0` to `1.0.0` so it names the declared Card, and the library seam expectation followed.
- The Verify dashboard journey navigates to Observe while its support gate holds grouped queries and Card lists. The Overview is now the Observe entry and reads both, so the journey releases the destination's own reads after the click. It still asserts that the left page's held reads are abandoned.
- Remaining differences:
  - The mock-only "Sample telemetry" tag is omitted; the REQ-005 sampling label is present in `observe-population`.
  - Ages use the shared `fmtAgo` spelling ("36d ago").
  - The error-rate key reads the column name `error_rate`.
  - Open in Query is an addition the coordinator required, carried by the shared Chart header.
  - Delayed/stopped use a fixed 15-minute lag behind the newest record of the other signals, and only on live presets. This is marked `ponytail:` in the page.

## Hyphenated role sign-in defect

Authority: role names follow `RoleRef::new`, `^[a-z0-9_]{1,64}$` (`crates/shared/wyrd-runtime/src/principal.rs`), and the public role API already refuses `ledger-reader` with `WYRD_SPEC_400_VALIDATION`. Hyphens are not legal, so the fix is on the write side.

- Symptom: API-key sign-in for a key whose role was seeded as `ui-overview-traces` returned 500 on `/auth/browser/api-key` (`wyrd_auth::authority: a stored role binding is corrupt; its subjects hold no authority role=ui-overview-traces`, then `token issuance failed`).
- Root cause: the shared writer `insert_role` (`crates/wyrd/wyrd-sql/src/queries/auth/roles.rs`) took a bare `&str`, so the test harness `seed_role` persisted a name that sign-in then reads as corrupt.
- Fix: `insert_role` takes a validated `&RoleRef`. Every caller now validates: the server access component, which maps the error to the stable refusal; the harness `seed_role`, which errors with "role name must match"; dev fixtures; the capacity workload; and the `pg_admin_principals` probes, renamed `rls_probe`/`holder_probe`.
- Test: `sdks/wyrd-sdk-ts/wyrd/tests/integration/principal-roles.test.ts` "a role name outside the role-name rule is refused wherever a role is created". RED: `scopedApiKey("ledger-reader", …)` seeded the role without throwing. GREEN after the fix. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null 2>&1; cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/principal-roles.test.ts'`.
- The Overview journey keeps `ui_overview_traces`, because a hyphenated name is now refused at creation by design rather than accepted and broken at sign-in.

## Integration with TASK-001 (merge of change/wyrd-ui-refresh at 7bbf60488)

- The two conflicted test files keep both sides: TASK-001's Home/Service/Model/Data tests and the TASK-002 Overview tests. `CardSummary.description` composes with TASK-001's `CardInventoryResponse.recent`, which projects through the same `summary_from_row`.
- Two existing journeys had gone stale after TASK-001, and are fixed in 383201b5d. Sign-in now lands on Home, so the Observe lifecycle journey counts support reads only from the point it opens Observe. Model pages have no Files tab, so both Model-files assertions read the overview's Artifacts panel.
- Candidate checks: `mise run ui:check` passed (svelte-check 0 errors, 131 unit tests). `cargo fmt --all --check`, `mise run codegen:check` and `mise run lints` passed. Before the UI journeys ran, the native artifacts were rebuilt with `mise run py:setup` and `mise run ts:build:testing`. Then `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts src/lib/ui-pages.integration.test.ts` ran: 57 of 61 passed, and every TASK-002 test was among them. Of the four failures, two are fixed in 383201b5d. The other two are outside this task:
  - "development environment lifecycle" fails because host port 1080 is held by a local ssh tunnel.
  - "an exact Verifier Card page…" finds the Verifier description twice. TASK-001's `CardHeader` now prints `spec.description`, and `VerifierDefinition` prints it too. This is a TASK-001 regression on the change branch.
- The lifecycle journey's Live step once read `[1, 3]` against `[1, 1]`. That is a timing race in the support hold, and two reruns passed.

## Pre-review gate on 5a12feadf (merge of change/wyrd-ui-refresh 7a875f1fb)

- Merge 07d6fbcda keeps both sides of every conflict. `ui-fixtures.ts` keeps `overviewExecutor` and `STACKED`. `ui-pages.test.ts` keeps the Overview tests and the Query workbench tests. `ui-pages.integration.test.ts` keeps both import lines. In the Observe layout, the Dashboards tab stays and GenAI is gone. `codegen:regen` left `card-types.ts` unchanged.
- The Overview's Open in Query journey step now drives the TASK-007 workbench: the SQL textbox, `Bind $1`, `▶ Run ⌘↵` and `← Back`.
- `cargo fmt --all --check`, `mise run codegen:check` and `mise run lints` passed. `mise run ui:check` passed: svelte-check 0 errors and 0 warnings in both packages, and 163 unit tests.
- `mise run test:bifrost:journey:observe` passed on the same tree before the host restart: 23 tests, plus two single-test runs (1 + 1).
- The TASK-002 browser journey, including S03a, passed: `-t 'TASK-002'`, `Tests 1 passed`.
- Reruns on 9b408000b, after colima was restarted:
  - `mise run test:bifrost:journey:observe` passed: 23 tests, plus two single-test runs (1 + 1).
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts src/lib/ui-pages.integration.test.ts`: 69 of 70 passed. They include every TASK-002 test and "an exact Verifier Card page…", where the description is no longer doubled on this branch.
  - The one failure was "development environment lifecycle": `page.waitForURL` timed out after "Open Prompt/support-reply@1.1.0" (line 2552). That test passed when rerun alone (`-t 'development environment lifecycle'`, `Tests 1 passed`).
  - Its earlier failures, `port 1080 is already serving`, had an environmental cause: a local ssh tunnel held host port 1080. The tunnel was gone at this run. The test was not changed.

## Verification and handoff

Observe signal loaders and production UI browser runner; include server/SDK read journeys where a new read contract ships.

Owning lanes: `mise run ui:check`, `mise run test:bifrost:journey:observe`.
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
