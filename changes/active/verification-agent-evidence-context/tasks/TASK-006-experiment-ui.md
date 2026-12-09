---
id: TASK-006
kind: implementation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 23
requirements: [REQ-017]
depends_on: [TASK-004, TASK-005, TASK-005A]
---

# Render the Experiment workspace using the prepared data baseline

A scientist opens an Experiment, compares real Runs and inspects the selected
Run's metrics, parameters, artifacts, plots, hardware and lineage using the
approved visual reference. TASK-005A merges `thorrester/wyrd-ui-react`, completes all agreed Experiment
remediation and supplies the integrated React host, schemas, writers, readers
and SDK projections. TASK-004/005 remain the recording and inspection
inputs; this task consumes their prepared outputs rather than repairing backend
contracts or rebuilding ingestion.

Contract: [approved revision 23](../spec.md), REQ-017, and the
[agreed replacement design](../design/tasks-006-008-proposal.md#task-006-experiment-ui).
This replaces earlier remediation proposals, SQL budgets and compulsory
query-scale/scan-audit work. TASK-005A supplies aligned reference contracts;
Lineage shows exact registered Cards without removed role/context controls.

## Flow and owners

Use the [visual mock](../design/mock/README.md) and existing
[preview mechanics](../design/artifact-preview-mechanics.md). Apply wyrd-ui and
local UI guidance at implementation using the React skill/guidance delivered by TASK-005A. Implement
in the merged React Router `app/` host and React `packages/ui` owners, reusing
loaders/actions, chart/listing controls and authenticated query/preview owners.
The Svelte mock defines approved presentation/interaction only; do not bring
back a second Svelte production host. TASK-005A owns the named branch merge and
all shared remediation; this task consumes that finished baseline.

| Page | Existing data source and delivered behavior |
|---|---|
| Runs | Latest recorded `experiments.runs` metadata, parameters and metric summaries; select and compare exact Runs. |
| Metrics | Selected Run/name history from `experiments.metrics`; chart real points and compare trials. |
| Parameters | Recorded typed values from `experiments.parameters`; compare values without editing them. |
| Artifacts | `experiments.artifacts`; list file/table references for the selected Run, using `storage.objects` and existing storage readers for file metadata/bytes. |
| Plots | Reuse file inventory and lazy image previews; open the selected file in Artifacts. |
| Hardware | `experiments.hardware` Run/name samples and Run enabled/limitation metadata; show actual points and gaps under the simplified schema. |
| Lineage | Exact registered Card references from `experiments.run_cards`, Run provenance and existing verification evidence. |

Short table names use `bifrost.experiments`. Native table entries resolve their
recorded Bifrost table reference and query actual contents for the exact Run;
they are not downloadable files. Files continue through existing upload and
reader paths. Registry reads resolve Card definitions/versions, never substitute
for analytical values or object facts. Keep existing resource/tenant permissions.
Do not route browser previews through an Agent workspace or add tool mirrors.

Load selected tabs and bounded pages using existing query, pagination, URL-state
and refresh patterns. Reuse loaded Run identity and sufficient data across tabs;
direct links load missing dependencies. Preserve recorded values, existing
continuation semantics, cancellation and protection against stale selections.
Use ordinary reads and refresh with accepted visibility limitations. No new
session architecture, cache, PostgreSQL Experiment logic, Oracle completeness
proof, SQL-count target or performance project belongs to this task.

## Acceptance scenarios and implementation evidence

Append actual assertion locations, focused commands/results and limitations to
these entries. Reuse unchanged predecessor proof; no separate RED/GREEN ledger.

1. **Browse and compare recorded Runs** (REQ-017). Record two distinct trials
   through the real public SDK on TASK-005A's baseline. Open the actual UI host,
   select by pointer/Enter/Space and compare them; comparison controls and links
   retain their own actions. Navigate all seven pages and assert identities,
   parameter/metric/hardware values, provenance and registered Cards match the
   actual recorded data. Active Run updates appear through existing refresh;
   no fabricated points or new completeness status. Tier 1 SDK → server →
   browser journey plus focused interaction/chart component tests.
2. **Inspect actual files and tables** (REQ-017). From those Runs, list artifacts,
   search/page and select a file or plot, preview and download its real original.
   Query a native table through its recorded table reference for the selected
   Run, including an empty output. Exercise the existing image/PDF/table/text/
   JSON viewers and unsupported/over-limit results. HTML stays isolated from
   the authenticated host with restrictive script/network access and Source
   toggle; supported media loads lazily without autoplay. Tier 1 real publication
   and reader → host journey plus focused viewer/isolation tests. Detailed
   reader/resource behavior remains TASK-005's proof.
3. **Keep loading bounded and navigation correct** (REQ-017). Use real multipage
   Run/file/sample data, including tied sort values and matches beyond page one.
   Navigate existing controls, change filters/sort and use direct links/reload/
   Back/Forward. Assert exact returned identities, correct continuation and
   bounded pages; sorting/filtering occurs at the existing owner. Hidden tabs
   and unselected files do not eagerly acquire content, sufficient loaded data
   is reused, and delayed obsolete responses cannot replace the current choice.
   Tier 1 host/BFF journey and controlled component response tests. No mandatory
   small/large-scale SQL capture matrix, scan audit, benchmark or numeric budget.
4. **Preserve denied access and tenant separation** (REQ-017; security authority).
   Use existing scoped principals and a second tenant against the real host and
   backend. Unauthorized listings/content/table queries fail through their
   current owner without exposing another tenant's values or bytes. Tier 1
   authenticated host/API journey; no new Experiment authorization scheme.

## Verification owners and runners

Use the React component tests and production host/BFF integration lifecycle
merged by TASK-005A under `crates/wyrd/wyrd-server/wyrd-ui`: host routes/loaders
and composition in `app/`, reusable views/components in `packages/ui`.
Extend the retained real host/browser fixtures and add the Experiment journey
there; do not require the outgoing Svelte test files to be retained. Existing
incoming integration examples include `app/lib/board.integration.test.ts` and
`app/lib/server/auth/production-auth.integration.test.ts`; their headers and the
merged UI testing guide identify actual managed setup and selectors.

`mise run ui:check` owns merged React types and unit/component tests. Real-server
integration uses `WYRD_UI_INTEGRATION=1` and the existing built SDK/BFF,
repository-managed Postgres and identity/browser lifecycle where needed. Record
exact focused selectors for the actual Experiment tests after they exist;
no new test names or a replacement harness are prescribed. TASK-005A's baseline
merge proof is reused; this task proves its new Experiment pages consume the
remediated outputs through the merged host.

Run `codegen:check` if generated view contracts/examples change; backend/SDK
checks only for changed owners. No mock restart, paid provider run, unrelated
UI redesign, separate ingestion implementation or query-performance task.
