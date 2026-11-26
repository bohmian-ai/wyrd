---
id: TASK-001
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
obligations: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-030]
start_after: []
review_after: []
---

# Home and exact-version Service, Model and Data pages

## Outcome and scope

An engineer opens Home, identifies failed verification or active Services, and
opens the exact Service/component with its declared facts and observed evidence.
Own all production Home and Service/Model/Data overview composition, real actions,
backend read support needed by those pages, and browser/journey proof. Service
Charts persistence is TASK-003; Query is TASK-007; do not duplicate their owners.

## Existing owners and connected flow

Reuse tenant `+page` and `cards/detail/+page` loaders/pages, Card facts/relationships,
existing verification/Observe reads, object inventory/artifact reads and Change
Request workflows. Inputs are registered exact Cards, server-derived relationships,
verification results, telemetry and repository changes. Outputs are authorized
page projections and navigable actions. TASK-003 consumes the Service host and exact
selection context. Share its stable insertion point early; TASK-003 owns Charts.
Do not create another Card renderer or derive server verdicts in the browser.

## Ownership and dependencies

Own `wyrd-ui/src/routes/t/[tenantKey]/+page.*`, the Service/Model/Data composition
inside `cards/detail/`, and page-specific loaders/components. Coordinate shared
shell, common components and Card spec projections through the orchestrator.
Use `design/notes.md` and `design/mock/src/pages/{Home,Service,Model,Data}.svelte`.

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

### S01a — Home counts

Maps: REQ-002.

Register Cards in the real tenant server and open Home. Assert source-matching Card counts rather than fixture totals.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Server: `GET /v1/cards/inventory` (`card.read.inventory`, `CardInventoryResponse` in `wyrd-spec`, one tenant transaction in `wyrd-sql` `card_inventory`). `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::cards::service::pg_tests::the_card_inventory_counts_and_orders_only_readable_versions)'` → 1 passed. TDD: this pg test was written with the implementation, not RED-first.
- Browser: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Home counts what the server lists'` → GREEN, 1 passed. It asserts per-kind counts and `Cards · N registered` equal to `cards.list` (prereleases included), and the five newest registrations in server order.
- RED: the same selector with Home's base `+page.svelte` and no `+page.server.ts` failed `expected 'Test Tenant' to match /^(Good (morning|afternoon|evening)|Hello), /`.
- r1 closure, FIND-12: the same selector, rerun on the candidate → 1 passed. The legend order equals `cards.inventory().counts` (server display order, not totals). The recent links equal the newest registrations by name, and each href carries its exact version. The Service row's trend cell reads `1 root spans` with a Sparkline named `assistant: 1 root spans, per bucket`.
- r1 closure, FIND-13/14: the inventory is projected through every SDK (`Cards::inventory` in Rust, `Cards.inventory()` in Python, `cards.inventory()` in TypeScript), and each SDK has a journey against `WyrdTestServer` and repository Postgres: `the card inventory counts only readable versions`. Each journey covers:
  - family- and version-scoped readers counting only what they may read;
  - an admin count equal to the listing;
  - recent registrations newest first;
  - a no-read key refused with `WYRD_PERMISSION_403_DENIED_RBAC`;
  - another tenant seeing none.

  The served-OpenAPI contract runs under `test:principals:integration`. Commands and results are under S04b "Candidate checks".

### S01b — Actions and activity

Maps: REQ-002.

Add failed verification, Service/Observe activity and recent registrations. Open Home and assert the corresponding source-matching projections, then follow an action item to real evidence without browser-derived judgments.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Home counts what the server lists'` → GREEN. Service row `N% passed` and its title match `bifrost.verification.results` counts for the Service's `workload_card_uid`. Observe vitals come from the exported spans, with a non-zero error rate. The action's `Open in Query ↗` carries the exact pruned SQL and binds. The `answer-check failing` action opens Verify filtered to Verifier, verdict, subject and workload UIDs, showing `Showing 1 of 1`. No verdict is derived in the browser; rates are recorded counts.
- RED: shared with S01a (base Home has none of these sections).
- Query audit (unit): `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'overviews read Bifrost'` → GREEN. Every SQL carries a `>= $1::timestamptz AND … < $2::timestamptz` pruning predicate. RED with the HEAD~1 loaders: `expected { queries: 5 … } to deeply equal { queries: 3 … }`.

| Page | Before (Bifrost queries + Card reads) | After r1 remediation |
|---|---|---|
| Home | 5 + up to 20 `cards.get_by_uid` Verifier names | 3 Bifrost (Observe 1h with GROUPING SETS; one verification read for actions and Service verdicts; one Service activity read) + `cards.inventory` + Services `cards.list` + one Verifier `cards.list` filtered `card_uid in [...]`. Verification and activity start as soon as the Services listing arrives; neither waits for inventory or Observe. |
| Service | 10 + up to 20 `cards.get_by_uid` | 4 Bifrost, concurrent: verification scoped to the workload with subject and binding-occurrence sets; root spans with exact p95; error logs; Gateway calls, tokens and cost per currency in one scan. Plus one filtered Verifier listing only for names no binding gives. |
| Model | 5 | 2 Bifrost (drift JOIN with both `ended_at` ranges and the `"drift":` filter before `LIMIT`; one UNION ALL telemetry read) + one filtered Verifier listing only when drift names a Verifier the Model's relationships do not. No owner-Service Card reads, whatever the number of drift owners (r2, FIND-17). |
| Data | 1 | 1 Bifrost, no Card reads. |

All results are bounded with `LIMIT` or by grouping, and independent reads run in `Promise.all`. There are no per-row reads: Verifier names come from one listing filtered by UID (`card_uid in [...]`, limit = the number of UIDs). A truncated or refused listing leaves the rest unnamed and reads nothing more (FIND-5).
- r1 closure, FIND-5/6/7/12: `mise exec -- pnpm exec vitest run src/lib/ui-pages.test.ts` (from `crates/wyrd/wyrd-server/wyrd-ui`) → 32 passed.
  - `'Home, Service, Model and Data overviews read Bifrost a fixed number of times, each read pruned by its time column'` pins the counts above, the exact Card ops and filters, and the Service verification SQL and binds (`workload_card_uid = $3 AND subject_card_uid IN ($4, $5)`, occurrence `(verifier_card_uid = $8 AND subject_card_uid = $9)`).
  - In the same test, the executor holds `cards.inventory` and the Observe read until both the verification and activity requests are issued. This proves that scheduling.
  - The Model leg asserts the binding's `runsOn`.
  - `'naming Verifiers is one filtered listing: a truncated or refused listing leaves the rest unnamed and reads nothing more'` covers FIND-5.
  - `'Home draws the inventory in the order the server lists it, whatever the totals'` covers FIND-12. The Home journey also asserts the legend equals `cards.inventory().counts`.
  - FIND-6/7 run against real Bifrost: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t 'a Service reads its exact root-span p95'` → 1 passed. Twenty root spans of 1..20 ms give `percentile_cont` p95 = 19.05 ms exactly. One EUR call, two USD calls and one unmetered call give calls 4, tokens 24 and cost `0.000017 EUR` + `0.000068 USD` from one Gateway scan.
- Pre-fix status: these tests were written after the production fixes. No RED was recorded for them, and none is claimed.
- r2 closure, FIND-17: the Model leg of the same query-count test now has drift reports from seven distinct owner Services (S1–S7, more than the old five-owner cap).
  - Loading the Model issues 2 Bifrost queries and one Card read: the `cards.list` naming the one Verifier (`tail`) the relationships do not. It is filtered `card_uid in [...]` with limit 1. There are no per-owner reads.
  - All seven owners' windows are kept, and both Verifier names are resolved.
  - Data still issues 1 query and no Card reads.
  - Command: `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Home, Service, Model and Data overviews read Bifrost a fixed number of times, each read pruned by its time column'` → 1 passed.
  - Pre-fix: against candidate `60d6749aa`, the seven-owner Model leg would issue five `cards.get_by_uid` reads. No separate RED run was recorded.
  - All three r2 checks ran on candidate `ad9a0b8bf`:
    - the focused selector above → 1 passed (32 passed for the whole file);
    - `mise run ui:check` → exit 0;
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 WYRD_LOG=info pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Model and Data pages show'` → 1 passed. It keeps the 31-result crowd-out, artifact permissions and exact-version checks.
  - Prior r1 results stand for untouched inputs; r2 changed only `subject-host.ts`, `SubjectOverview.svelte` and the two UI test files.

### S01c — removed

Removed by spec revision 4 (Change Requests no longer exist in Wyrd); Home's `+ New Change Request` action and its journey assertion are deleted.

### S02a — Exact Service navigation

Maps: REQ-003.

Register multiple exact Service releases with different direct components. Select each and follow component, Versions and YAML links; assert exact declaration identity throughout.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service page binds one exact release'` → GREEN, 1 passed. Release 1.0.0 graph shows `agent` and `model` nodes. Their hrefs are exact `kind/name/version/uid`. Versions lists 2.0.0 and YAML shows `version: "1.0.0"`. Release 2.0.0 (declared in-test with only the Model component, a description and `entry_point: POST /answer`) shows one node, its description and entry point, and `wyrd.card_uid=` for its own UID and the Model's.
- RED: RED ran the same selector with the detail route (`cards/detail/+page.server.ts`, `+page.svelte`) and `src/lib/cards-host.ts` checked out from task base `e262ec5d7`, then restored: `expected +0 to be 2` (no Component graph).

### S02b — Service evidence

Maps: REQ-003.

Add real verification and telemetry to those Services/components. Open the overview and follow evidence links. Assert each component shows its own evidence, current permissions and declared-versus-observed meaning.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service page binds one exact release'` → GREEN. Agent node `✕ 0%`; Model `no results`. Signals `REQUESTS 1 root spans … ERRORS 50.0%`, with Open in Query binding the Service UID. The By component rows are agent `1 100.0%`, model `no records carry this card_uid` and no component `1 0.0%`. The Verification row shows the recorded rate and `Agent component · agent`. Telemetry correlation shows `receiving`, or `nothing in 6h` for 2.0.0. Needs attention opens Verify filtered to subject and workload.
- Permissions: a `cards:read`-only key keeps the graph, Needs attention and Verification rate; Signals and By component show the refusal and never `0.0%` or `REQUESTS 0`.
- RED: shared with S02a.
- r1 closure, FIND-1 (binding occurrences): the same selector → 1 passed on the candidate.
  - The journey declares a twin Service, `assistant-twin@1.0.0`, binding the exact `answer-check` on both agent and model. It is run under its own runtime account: the agent run passes and the model run fails.
  - Occurrence oracles from `bifrost.verification.results` are `0%`, `100%` and `0%`. Each Verification row (`[data-alias=agent|model]`) carries its own title, rate and Verify link, filtered to exactly verifier, subject and workload.
  - On `assistant` the Entry node carries no pill.
  - Unit: `'a Service keeps its read spans and Gateway use beside a refused log read, and rates each binding occurrence apart'` asserts V1 bound on agent and model reads 100% and 0%, each with its own filters.
- r1 closure, FIND-2 (independent reads): the same unit test refuses only the logs read (403). Signals keeps `Requests 4 root spans`, shows `Error logs — WYRD_PERMISSION_403_DENIED_RBAC` and `Model usage 24 tok 0.000017 EUR · gateway.calls`, and By component keeps `Agent a 6 16.7% 2ms`. Each Signals tile and By component column owns its read's state.

### S03a — Model detail

Maps: REQ-004.

Register a Model with interface/signature, artifacts and relevant bound drift evidence. Open its exact detail page and assert declaration, telemetry, artifact permissions, relationships/metadata and version/YAML navigation.

Proof owner/tier: Real Card/client journey and browser detail coverage;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Model and Data pages show'` → GREEN, 1 passed. Signature shows `INPUTS · 1 latency float64 assistant.LatencyModel … OUTPUTS · 1 score float64`; Interface `Custom 0.1.0 · task Other`. The Artifacts row reads `latency-model.bin application/octet-stream sha256 … ⧉` with a copy button. Telemetry vitals match a `traces.spans` count oracle for `subject_card_uid` (absent logs/metrics read `—`). Drift score, threshold and verdict equal the recorded `execution_outputs` of the scheduled drift execution, with the Verifier named. The Drift `Open in Query` binds the Model UID. Relationships show `component of Service/assistant@1.0.0`. Metadata reads `interface Custom 0.1.0 task Other`.
- Artifact permissions: a `cards:read`-only key keeps Artifacts and Drift but Telemetry shows `WYRD_VALA_403_QUERY_FORBIDDEN`. A `bifrost_query:read`-only key gets `WYRD_PERMISSION_403_DENIED_RBAC` and no Card content.
- RED: RED ran the same selector with the detail route (`cards/detail/+page.server.ts`, `+page.svelte`) and `src/lib/cards-host.ts` checked out from task base `e262ec5d7`, then restored: `expect.poll()` timed out waiting for the Drift region.
- r1 closure: the same selector → 1 passed on the candidate.
  - FIND-3: a `model-checked` Service binds `answer-check` on the Model and records 31 runs before the page opens (the oracle counts 31 results). Drift still shows the retained drift report, because the read filters `"drift":` outputs before `LIMIT`.
  - FIND-10 (r1): the Drift note showed the owning binding's cadence, read from at most 5 owner-Service `cards.get_by_uid` reads.
  - Superseded by r2 (FIND-17): those per-owner reads were an N+1 and are deleted. The note is back to the maintainer-accepted `reported by the Verifiers judging this Model · last 30d`, and the journey asserts that text. The series still names its Verifier (`latency-drift`) with the recorded score, threshold and verdict. No threshold line is drawn.
  - FIND-8: the Artifacts row's `Download` link is `cards/artifact?uid=<uid>&path=latency-model.bin`. It is served by the new BFF route `cards/artifact/+server.ts` over the existing `POST /v1/cards/download/init` owner, and returns 200 with the fixture bytes and `content-disposition: attachment`. `missing.bin` returns 404 with the server's `WYRD_` problem. A `bifrost_query:read`-only key gets 403 `WYRD_PERMISSION_403_DENIED_RBAC`.
  - FIND-11: Model Metadata lists exactly `interface`, `task`, `spec hash`, `updated`.
- Diagnosis during remediation:
  - Symptom: the Drift note read `binding context unavailable (WYRD_CLIENT_400_CONFIG_INVALID)`.
  - Evidence: `WYRD_LOG=info` server trace with no by-UID request.
  - Cause: the detail loader built `nodeExecutor(session.client())` without the session GET, so `cards.get_by_uid` fell back to `client.httpAuth`, which a browser-session client refuses.
  - Fix site: `cards/detail/+page.server.ts` passes `(path) => session.api('GET', path)`, as Home and the executions routes already do.

### S03b — Data detail and absent drift

Maps: REQ-004.

Register a Data declaration/schema and applicable baseline/feature drift windows. Inspect its exact detail page, then omit observations. Assert the actual bound evidence and explicit absence rather than invented telemetry or drift.

Proof owner/tier: Real Card/client journey and browser detail coverage;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Model and Data pages show'` → GREEN. Before any observation, the Model shows `No drift reported` and the telemetry empty state with the `state.run(card_uid="<uid>")` snippet. The Data Schema shows `No drift reported`, `no drift report names this column` and no chart. After the drift window, the `latency` row reads `latency float64 latency-drift · Psi · threshold … Psi <recorded score> · Drift`. `tier` stays `no drift report names this column`, with one per-window chart. Declared shows `none declared · file-backed Parquet`. Relationships show `baseline for Verifier/latency-drift@1.0.0`. Metadata reads `interface Parquet · Snappy rows 100 · spec.stats … sha256 <short> ⧉ artifact data/data.parquet`. Versions and YAML stay on the exact version.
- RED: shared with S03a.
- r1 closure, FIND-4: unit `'a Data Schema shows every check that judged a column, each with its own latest report'` → passed. One column judged by two checks lists `shape-drift · psi · threshold 0.200` (`psi 0.100 · Pass`) and `tail-drift · psi · threshold 0.300` (`psi 0.400 · Fail`), each from its own latest report.
- r1 closure, FIND-9: the `Model and Data pages show` selector → 1 passed. Data's primary action is the `.actions` link `Open in Query ↗` (no Observe button). It opens `/t/<tenant>/query` with the drift SQL (`r.verifier_card_uid IN ($3)`) and the bound Verifier UID. On a copied `latency-baseline@1.1.0` that no Verifier binds, the version switch updates the URL and the action becomes plain `/t/<tenant>/query`. No ingestion or invented table is required.
- r1 closure, FIND-11 (Data metadata): the Metadata aside has no generic rows. The assertion is tightened to end at `artifact data/data.parquet`.

### S04a — Missing or denied source

Maps: REQ-001, REQ-002–004.

Open these pages with restricted source authority, no telemetry and partial/unavailable reads. Assert explicit states, no healthy zero and preservation of independently available sections.

Proof owner/tier: Browser/component tests and visual comparison; existing behavior uses inspection rather than manufactured RED.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (inspection tier, asserted in the journeys above):
- Home with `cards:read` only: inventory stands, actions stand, and Observe shows `WYRD_VALA_403_QUERY_FORBIDDEN` with no vitals.
- Service with `cards:read` only: see S02b.
- Model with `cards:read` only or `bifrost_query:read` only: see S03a.
- No telemetry: Service 2.0.0 shows `REQUESTS — root spans` and `nothing in 6h`; Model shows the explicit empty state; zero-record rows and sources render `—` or are skipped, never a healthy 0.

### S04b — Narrow visual layout

Maps: REQ-001, REQ-002–004.

Compare approved mock and production in both modes at 320/390/768/1000/1440px. Assert action-first Home, readable work regions, contained diagrams/tables and no badge bleed.

Proof owner/tier: Browser/component tests and visual comparison; existing behavior uses inspection rather than manufactured RED.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `checkLayout` in all three journeys loads Home, Service 1.0.0, Model and Data at 320/390/768/1000/1440 in light and dark. It asserts `scrollWidth − innerWidth ≤ 0`; on failure it names the overflowing elements. The Home journey asserts, at 390px, that Requires your action sits above Services, Observe, Cards and Recently registered. Wide tables and graphs scroll inside named regions (`Services table`, `Component graph`, `Records by component`, `Verification bindings`, `Signature`, `Column drift`).
- Captures: run the three selectors with `WYRD_UI_CAPTURE_DIR=<dir>` to get `core-<page>-<mode>-<width>.png`. For the mock, run `mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node build.mjs && … node selfcheck.mjs --shots`. Side-by-side production vs mock: 24 images (Home and Service at all five widths and both modes; Model and Data at 1440, the only mock width for them).
- Found and fixed by comparison:
  - Drift row and Schema table overflowed at 320px; they now stack or scroll.
  - A single drift window drew nothing; it now draws a point.
  - Observe bars stretched; they now take fixed time slots.
  - Data metadata lacked compression, short sha256 and artifact rows.
  - Greeting used the principal UID; it now uses the sidebar name.
- r1 recomparison (FIND-11): `scratchpad/side-r2` holds 24 side-by-side images from fresh mock shots (`selfcheck.mjs --shots` → ok) and candidate captures. The candidate captures come from the three journeys run with `WYRD_UI_CAPTURE_DIR`. Fixed to match the mock:
  - Panel heads and flush tables;
  - the component graph and node sublines;
  - Drift threshold placement;
  - Model and Data metadata composition;
  - the inventory legend in server order;
  - the Download link;
  - Data's `Open in Query ↗` primary action.
- Mock differences and rulings (follow the mock unless the server lacks the data; spec revision 4 over the mock):
  - No header `NEEDS ATTENTION` pill: accepted. REQ-003 says the UI makes no health judgment.
  - No `space` metadata row: accepted. It is not a server field.
  - Model relationships lack `verified by` for a Verifier bound through a Service: accepted. Relationships are server-derived, and the Drift section names the Verifier and its binding.
  - p95 is not threshold-coloured: accepted. The UI never judges.
  - The Model Drift note gives the read horizon (`last 30d`), not the binding cadence: this is the standing implementation-plan ruling, restored in r2. Reading each owner Service for its cadence was an N+1 (FIND-17), and Card summaries carry no binding declarations.
  - No Change Requests panel, `CR` attention rows, `+ New Change Request` action or `Changes` nav item: spec revision 4.
  - No `Charts` tab on Service: TASK-003 owns it.
  - Verification `On failure` reads `—`: the fixture binds no Operator, and the column renders whatever the binding declares.
  - Telemetry correlation lists each component's `wyrd.card_uid`, not one deployment attribute: spans record `subject_card_uid` per component, so each exact component needs its own attribute.
  - Not defects: fixture identities, counts, versions, times, prices, the description line (absent from the fixture `assistant`; shown for 2.0.0), the entry point and the sparkline density.
- Candidate checks (FIND-16). Code candidate is `48f22e263`; later commits change only `changes/`. Each check was run from the worktree root, sequentially, with `CARGO_BUILD_JOBS=8` on every cargo-backed command. Native addons were rebuilt on this candidate (`mise run ts:build && mise run ts:build:testing`, `mise run py:setup` → exit 0) before any journey ran.
  - `mise run fmt` → exit 0, with no diff under `crates/` or `sdks/`.
  - `mise run lints` → exit 0. This is the workspace `--all-features --all-targets` clippy plus `wyrd-server --bin` without features.
  - `mise run codegen:check` → exit 0.
  - `mise run ts:napi:check` → exit 0.
  - `mise run test:principals:integration` → 13 passed. It includes `pg_openapi_contract`, whose path-wide tests (`every_authenticated_path_declares_the_one_wyrd_scheme`, `every_problem_response_declares_its_media_type_and_stable_code`, `unauthenticated_requests_match_each_operation_declared_security`) cover the served `/v1/cards/inventory` operation; no test names it individually.
  - `cargo nextest run --locked -p wyrd-sql --lib -E 'test(/card_uid_in_compiles_to_one_bound_array/)'` → 1 passed.
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::cards::service::pg_tests::the_card_inventory_counts_and_orders_only_readable_versions)'` → 1 passed.
  - Rust journey: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(/principal_roles::the_card_inventory_counts_only_readable_versions/)'"` → 1 passed.
  - Python journey: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_principal_roles.py -k inventory"` → 1 passed.
  - TypeScript journey: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/principal-roles.test.ts -t 'the card inventory counts only readable versions'"` → 1 passed.
  - `src/lib/ui-pages.test.ts` (vitest) → 32 passed.
  - The three page journeys (`Home counts what the server lists`, `a Service page binds one exact release`, `Model and Data pages show`) and `ui-library.integration.test.ts -t 'a Service reads its exact root-span p95'` → each 1 passed. All run with `WYRD_UI_INTEGRATION=1 WYRD_LOG=info` under `with-test-postgres.sh`.
  - `git diff --check change/wyrd-ui-refresh...HEAD` → exit 0.
  - The remaining checks ran on `419aa9024`, which differs from `48f22e263` only in `crates/shared/wyrd-client/src/cards/handle.rs`, a file none of them read:
    - `mise run py:format` → exit 0, with no diff;
    - `mise run py:lints` → exit 0;
    - `mise run py:typecheck` → exit 0;
    - `mise run ts:typecheck` → exit 0;
    - `mise run ts:lints` → exit 0;
    - `mise run ts:format:check` → exit 0;
    - `mise run ui:check` → exit 0.
  - Failures found by these checks and fixed before the candidate:
    - clippy `cloned_ref_to_slice_refs` in the Rust journey;
    - `CardInventory` missing from the Python stub `__all__` (`check_stubs.py`);
    - `card-types.ts` stale against the inventory rustdoc (regenerated);
    - `Cards::inventory` calling the `internal`-gated `request_json`. It failed `wyrd-server --bin` clippy, and now goes through the ungated `client.http.request_json`, as `reads::list` does;
    - unformatted Rust and Python inventory journeys.
- FIND-15: `card_inventory_http` (routes.rs) and every new or changed fallible Rust item carry `# Errors`: `Cards::inventory`, `card_inventory_for`, wyrd-sql `card_inventory`, the PyO3 `inventory` and the napi `inventory`.

## Verification and handoff

Card journeys and UI production browser runner; relevant existing Bifrost Observe/server lane if read support changes.

Owning lanes: `mise run ui:check`.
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
