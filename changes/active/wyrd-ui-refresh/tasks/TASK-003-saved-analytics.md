---
id: TASK-003
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030]
start_after: []
review_after: [TASK-001]
---

# Reusable saved analytics, Service charts and Observe dashboards

## Outcome and scope

An engineer saves a query/chart, attaches it to a Service or dashboard, shares it
explicitly and reopens it with stable revisions and their own data authority.
Own the entire analytics contract/persistence/execution/client/UI journey, including
Service Charts and Observe Dashboards. Supply Overview-copy and Query-save APIs to
TASK-002/TASK-007; do not create separate foundation or frontend tasks.

## Existing owners and connected flow

Reuse wyrd-spec contracts, wyrd-sql TenantConn/RLS, authorization/audit, common
Oracle logical-plan restrictions, ChartInputSchema and WyrdView. Existing charts
render but do not persist or resolve revisions; extend these owners rather than
add a second chart/layout engine. Build tenant-owned SavedQuery/SavedChart/Dashboard
resources with immutable revisions, reference/sharing rules and typed execution.
TASK-001 supplies the Service exact-selection host; TASK-003 supplies optional
ServiceSpec.charts, family placements, structured scan population, and minimal
existing Query handoff support so Service Open in Query actually preserves scope.
TASK-007 subsequently owns the full Query route. Consumer inputs are real Cards,
SQL/binds and authorized source tables; outputs are saved definitions and actual
viewer-scoped charts. Publish interface shapes to the orchestrator early, not as
an extra task. See `design/observe-rum-dashboards.md` and decision 1.

## Ownership and dependencies

Own new analytics server/SQL/client modules and projections, ServiceSpec chart
contract, shared definition/execution loaders, chart save/picker/editor, Service
Charts and Observe dashboard routes. TASK-001 owns Card overview; TASK-002 owns
Overview save action; TASK-007 owns Query workbench save actions. Coordinate
Oracle planning entry points, public permission catalogs, route registries,
SDK export/codegen roots, migrations and architecture sections before overlap.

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

### S01a — Save one query

Maps: REQ-007.

Through the real server client, save/list/get one query and reopen it after a server lifecycle transition. Assert tenant-qualified persistence without results/secrets.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Structural validation

Maps: REQ-007.

Save valid and invalid definitions without executing their SQL. Assert structural validation and no query execution or result persistence.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01c — Inline chart

Maps: REQ-007.

Save/reopen a chart with an inline shared query definition and preview it against an authorized source. Assert the shared query/column/unit semantics.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01d — Referenced chart

Maps: REQ-007.

Save a chart referencing an exact persisted query revision through each shipped machine surface. Reopen it and assert real reference resolution and tenant isolation.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01e — Dashboard persistence

Maps: REQ-007.

Save/list/get a dashboard containing the real chart and reopen after a server lifecycle transition. Assert its layout/definition and pinned references persist.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01f — Preview schema drift

Maps: REQ-007.

Change the authorized source schema so the saved chart mapping no longer fits. Preview and assert an explicit schema problem without deleting its definition.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Concurrent edit

Maps: REQ-008, REQ-009.

Have two clients save from one base revision. Assert one new immutable revision and a stale-editor conflict with draft retention.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Pinned update and copy

Maps: REQ-008, REQ-009.

Place one chart twice, edit its library revision and update only one placement. Assert the other remains pinned and Save as copy creates an independent resource.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02c — Private dependencies

Maps: REQ-008, REQ-009.

Share a dashboard referencing private query/chart dependencies. Assert no implicit publication; share explicitly or create an authorized shared copy.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02d — Viewer authorization

Maps: REQ-008, REQ-009.

Open the definition as a viewer without source rights, then revoke definition/source grants. Assert current independent checks and refusal rather than author-credential execution.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02e — Archive and creator lifetime

Maps: REQ-008, REQ-009.

Archive a referenced asset and deactivate/delete its creator. Assert no new placements, preserved authorized references and no silent deletion/publication.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02f — Asset recovery

Maps: REQ-008, REQ-009.

Recover orphan maintenance/access with tenant asset-management authority. Assert no new source telemetry rights.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Service family placement

Maps: REQ-010.

After TASK-001 integrates, save a workspace chart as a family editor and repeat with version-only authority. Assert family-edit refusal for the latter and current selected-version/reference read authority.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Declared and recorded charts

Maps: REQ-010.

Register optional ServiceSpec.charts and actual metrics; render built-in, observed and declared charts through the shared renderer. Edit the declaration through a new-version flow without mutating its old version.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03c — Scoped scans

Maps: REQ-010.

Run charts across data from multiple Service versions/components, including CTEs/joins. Assert exact selected population intersected with viewer authority and refuse unsupported-source attachment.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03d — Query handoff

Maps: REQ-010.

Open a scoped Service chart in the existing Query page using this task’s minimal handoff support. Assert the structured population/bindings stay visible and enforced without changing source permissions.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Dashboard layout

Maps: REQ-011.

Create/rearrange/resize/save/reopen/duplicate a dashboard containing saved charts. Assert persisted pinned placements; reject more than 24 panels and non-read-only content.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Typed common variables

Maps: REQ-011.

Execute with range/bucket/Service/environment and declared scalar variables. Assert shared range, typed bindings, viewer-authorized choices and no shared-definition mutation from selections.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04c — Bounded scheduling

Maps: REQ-011.

Execute enough real panel reads and identical queries to exercise scheduling. Assert at most four concurrent reads, request-local dedup and no cross-authority result cache reuse.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04d — Failure and cancellation

Maps: REQ-011.

Change range during execution and fail/deny another panel. Assert obsolete reads cancel and independent working panels remain useful.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05a — Consumer and visual closure

Maps: REQ-001, REQ-007–011.

Render real persisted definitions through shared components, exercising shipped clients and the Service family association after TASK-001. Compare corrected Service editor layout in both modes/target widths; return real copy/save/execution contracts for TASK-002/TASK-007/TASK-008 without claiming unseen layouts approved.

Proof owner/tier: Production browser journeys, client projections and matched mock comparison; no new unapproved RUM/dashboard visual design is claimed.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Analytics SQL/server owners, real client journeys on shipped Rust/Python/TypeScript/MCP/CLI surfaces, and production UI browser runner.

Owning lanes: `mise run ui:check`, `mise run test:sql`, `mise run test:bifrost:journey:oracle`, `mise run codegen:check`, `mise run check:tenant-isolation`.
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
