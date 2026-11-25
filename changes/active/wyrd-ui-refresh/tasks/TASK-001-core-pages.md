---
id: TASK-001
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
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

| Page | Before (Bifrost queries + Card reads) | After |
|---|---|---|
| Home | 5 + up to 20 `cards.get_by_uid` Verifier names | 3 (Observe 1h with GROUPING SETS; one verification read for actions and Service verdicts; one Service activity read) + inventory + Services list + one Verifier listing |
| Service | 10 + up to 20 `cards.get_by_uid` | 5 (one GROUPING SETS verification read; four concurrent telemetry reads: spans, logs, calls/cost, tokens) + one Verifier listing only for unbound names |
| Model | 5 | 2 (drift JOIN with both `ended_at` ranges; one UNION ALL telemetry read) + one Verifier listing only when drift names an unrelated Verifier |
| Data | 1 | 1 |

All results are bounded with `LIMIT` or by grouping; independent reads run in `Promise.all`; no per-row reads (names come from one listing and fall back to per-UID reads only past a truncated listing).

### S01c — New Change Request

Maps: REQ-002.

With the existing repository workflow configured, invoke New Change Request from Home. Assert it opens that real workflow in the current tenant.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Home counts what the server lists'` → GREEN. `+ New Change Request` navigates to `/t/test-tenant-1/repositories` and renders Repositories. RED: shared with S01a.

### S02a — Exact Service navigation

Maps: REQ-003.

Register multiple exact Service releases with different direct components. Select each and follow component, Versions and YAML links; assert exact declaration identity throughout.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service page binds one exact release'` → GREEN, 1 passed. Release 1.0.0 graph shows `agent` and `model` nodes. Their hrefs are exact `kind/name/version/uid`. Versions lists 2.0.0 and YAML shows `version: "1.0.0"`. Release 2.0.0 (declared in-test with only the Model component, a description and `entry_point: POST /answer`) shows one node, its description and entry point, and `wyrd.card_uid=` for its own UID and the Model's.
- RED: RED ran the same selector with the detail route (`cards/detail/+page.server.ts`, `+page.svelte`) and `src/lib/cards-host.ts` checked out from task base `e262ec5d7`, then restored: `expected +0 to be 2` (no Component graph).

### S02b — Service evidence and changes

Maps: REQ-003.

Add real verification, telemetry and repository changes to those Services/components. Open the overview and follow evidence/Change Request links. Assert each component shows its own evidence, current permissions and declared-versus-observed meaning.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service page binds one exact release'` → GREEN. Agent node `✕ 0%`; Model `no results`. Signals `REQUESTS 1 root spans … ERRORS 50.0%`, with Open in Query binding the Service UID. The By component rows are agent `1 100.0%`, model `no records carry this card_uid` and no component `1 0.0%`. The Verification row shows the recorded rate and `Agent component · agent`. Telemetry correlation shows `receiving`, or `nothing in 6h` for 2.0.0. Change Requests says `No Change Request names this Service` and opens Repositories. Needs attention opens Verify filtered to subject and workload.
- Permissions: a `cards:read`-only key keeps the graph, Needs attention and Verification rate; Signals and By component show the refusal and never `0.0%` or `REQUESTS 0`.
- RED: shared with S02a.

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

### S03b — Data detail and absent drift

Maps: REQ-004.

Register a Data declaration/schema and applicable baseline/feature drift windows. Inspect its exact detail page, then omit observations. Assert the actual bound evidence and explicit absence rather than invented telemetry or drift.

Proof owner/tier: Real Card/client journey and browser detail coverage;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Model and Data pages show'` → GREEN. Before any observation, the Model shows `No drift reported` and the telemetry empty state with the `state.run(card_uid="<uid>")` snippet. The Data Schema shows `No drift reported`, `no drift report names this column` and no chart. After the drift window, the `latency` row reads `latency float64 latency-drift · Psi · threshold … Psi <recorded score> · Drift`. `tier` stays `no drift report names this column`, with one per-window chart. Declared shows `none declared · file-backed Parquet`. Relationships show `baseline for Verifier/latency-drift@1.0.0`. Metadata reads `interface Parquet · Snappy rows 100 · spec.stats … sha256 <short> ⧉ artifact data/data.parquet`. Versions and YAML stay on the exact version.
- RED: shared with S03a.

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
- Deviations (spec or security over mock):
  - No header `NEEDS ATTENTION` pill (REQ-003: the UI makes no health judgment).
  - Change Requests are an explicit empty state (no server association of Change Requests to Services exists).
  - No artifact `Download` (no download route for Card artifacts in the UI host).
  - No `space` metadata (not a server field).
  - Model relationships lack `verified by` for a Verifier bound through a Service (relationships are server-derived; the drift Verifier is named in the Drift section instead).
  - p95 is not threshold-coloured (the UI never judges).
  - The Drift note says `last 30d` rather than the binding cadence.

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
