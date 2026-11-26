# TASK-005 review verdict

FIX_REQUIRED

## Immutable subject

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-005-r1.
- Base: 48fe50d431d1e78d5e7087601c461951716e9538.
- Candidate: 6799e991c91c12fe5e509debd7c5b9ce0f671e55, detached.
- Task branch: task/wyrd-ui-refresh/TASK-005.
- Reviewed range: direct git diff 48fe50d43 6799e991c, including the merged
  change-branch authority. No integrated predecessor implementation or prior
  task review applies.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md.
- Applicable specification: SPEC-wyrd-ui-refresh revision 4, approved;
  REQ-001, REQ-017, REQ-018, REQ-019 and REQ-030 within this task's scope.

HEAD and tracked source remained unchanged throughout review. Only records in
this review directory were written. The original task's older revision field
and per-scenario RED wording do not override the expressly supplied revision 4
and revised workflow. Change Requests and TASK-009 expiration are excluded.

## Authority and independent assignments

Applied root and applicable nested AGENTS.md; the approved spec; the task;
implementation-plan.md, including Orchestrator decisions, midpoint rulings and
Maintainer hard rules; agent_docs/index.md and relevant Rust, errors,
agent-surfaces and maintainer-style guidance; owning Gateway, capture/outbox,
pricing, protected catalog and security sections in architecture/; and the
local wyrd-ui skill with its approved mock precedence.

The revised task-review skill, TESTING.md, changes/implementation-execution.md
and changes/spec-driven-development.md were read from the maintainer-specified
/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh worktree and
supersede this checkout's older workflow mechanics. Review assesses required
behavior and proof, not historical test-writing order. No benchmark is required.

| Assignment | Boundary and report |
|---|---|
| behavior-rev | Full assigned-requirement and scenario coverage, cross-surface contracts, proof, general repository rules and maintenance; task-review-behavior.md |
| domain-rev | Metadata, pricing/pinned budgets, tenant/persistent-data boundaries, recording lifecycle/recovery and foreground waits; task-review-domain.md |
| UI specialist | Approved mock source, production UI states/interactions, Secrets integration and independent Bifrost query accounting; task-review-ui.md |
| ponytail-rev | Fresh independent coverage and source validation of every proposal, specialist sufficiency and consolidated findings; findings-validation.md |

Separate invariant/system reviewers were unnecessary because the domain scope
explicitly covers the affected shared lifecycle, failure and recovery seams.
Separate repository/maintainer reviewers were unnecessary because the primary
retains general rule, projection, owner and abstraction coverage. The three
discovery reports and independent validation are complete. The orchestrating
role reconciled their results rather than acting as a discovery reviewer or
validating its own findings.

Navigation: invocation and existing accounting produce CallFacts; capture and
the existing process outbox deliver gateway.calls; recorder owns local tenant
health. Background catalogs feed PriceBook and snapshot-held enforcement prices;
ledger preserves dual valuation. GatewayAdministration::status supplies the
typed HTTP/client/SDK/CLI/MCP view. The Gateway BFF consumes public owners and
Bifrost queries, then four tab components render them; Secrets retains its
credential lifecycle. CodeGraph preceded indexed-source tracing, with direct
inspection for omitted source.

## Reconciled acceptance matrix

Assertions, execution provenance and exact source locations are detailed in
the validation and boundary reports. PASS rows establish their cited behavior,
not overall acceptance. FIND-TASK-005-7 separately qualifies missing required
execution records without erasing the useful reported batch passes.

| Existing requirement/scenario | Implementation and actual assertion evidence | Result |
|---|---|---|
| REQ-017 / S01a | Invocation/capture/outbox metadata-only path; actual capture-disabled success and 429 rows in Rust status journey; server capture-slot assertion | PASS |
| REQ-017 / S01b | Provider actual-content timing and payload/stream/cancellation assertions exist; warm unhealthy policy 503 skips refusal recording | FAIL: FIND-TASK-005-1 |
| REQ-017 / S01c | Generic stage rejection and recorder counters tested separately; no connected successful-call/loss-health assertion; UI recording view absent | FAIL: FIND-TASK-005-2, FIND-TASK-005-5 |
| REQ-017 / S02a-S02b | Bounded attempts, real retry/fallback logical-call assertions, provider usage normalization and pricing subset/tier tests | PASS |
| REQ-019 / S03a-S03c | Real pricing journey checks future analytics, pinned budgets, historical provenance, policy update, override and last-good behavior; background catalog/snapshot owners inspected | PASS behavior; SQL gate fails under FIND-TASK-005-6 |
| REQ-019 / S03d | Real journey admits unbudgeted unpriced work and refuses budget-covered unpriceable work | PASS |
| REQ-018 / S04a | Real production-BFF saves/readback/reader denial and section preservation asserted; recording freshness investigation missing | FAIL: FIND-TASK-005-2 |
| REQ-018 / S04b | Enforcement status and all shipped projections inspected; quota assertions exist; budget fields discarded and deployment states misrepresented in UI | FAIL: FIND-TASK-005-3, FIND-TASK-005-4 |
| REQ-001/018 / S05a | Real credential context round trip; existing Secrets owner; no duplicate credential store/readback | PASS |
| REQ-001 / S05b | Approved mock source comparison and recorded light/dark desktop/phone captures with overflow assertion; deployment unavailable/cooldown state incorrect | FAIL: FIND-TASK-005-4 |
| REQ-030 / connected contracts and repository gates | Typed server/client/SDK/CLI/MCP/HTTP status and owning architecture updated; SQL skip, required execution records and rustdoc remain incomplete | FAIL: FIND-TASK-005-6, FIND-TASK-005-7, FIND-TASK-005-8 |
| Mandatory query audit / S04a | Load, BFF/executor and server authorization traced independently; SQL and query-count assertions inspected | PASS |

## Query and mock audit outcome

| Page load | Actual Bifrost queries | Other Gateway REST reads |
|---|---:|---:|
| Overview | 2 concurrently | 1 |
| Controls | 1 | 7 |
| Deployments | 0 | 4 |
| Pricing | 0 | 3 |
| Secrets | 0 | Existing owner reads plus one deployment read |

Overview range/deployment navigation repeats its two queries. A successful
Controls save invalidates its load, repeating one Bifrost query and seven REST
reads; action governance reads/writes add no Bifrost query. Successful Pricing
saves add no Bifrost query. Draft edits, failed client validation and detail
open/close within an already loaded tab add none. Normal document reload uses
the tab's load counts. The final full interaction accounting is in
task-review-ui.md and was independently checked in findings-validation.md.

Base scans have bound started_at ranges, optional bound deployment, and the
authenticated session's tenant catalog. Independent reads run concurrently.
Counts, decimal cost/token aggregates and exact percentile_cont are in SQL;
the UI assembles returned groups and formats values. Overview's two scans
preserve different logical-call versus unnested-usage cardinalities. No N+1,
concrete duplicate/combinable-read defect, missing pruning, inexact aggregate
or missing query-count regression test was retained.

All 15 midpoint mock rulings and the explicitly accepted 280px select cap were
honored. No additional mock-only deviation was established. Missing explicit
spec behavior and incorrect deployment facts remain findings despite visual
similarity. The count(*) FILTER workaround is accepted; its underlying Bifrost
pushdown defect is excluded.

## Validated findings and remediation

Eight blocking findings are retained once with complete diagnoses and exact
locations in findings-validation.md:

- FIND-TASK-005-1: unhealthy policy refusal metadata omission.
- FIND-TASK-005-2: absent recording freshness/loss investigation UI.
- FIND-TASK-005-3: absent budget remaining/reset/refusal presentation.
- FIND-TASK-005-4: misleading unavailable/cooldown deployment presentation.
- FIND-TASK-005-5: connected saturation/loss-health proof gap.
- FIND-TASK-005-6: SQL integration test's silent-success setup guard.
- FIND-TASK-005-7: missing required exact-focused and scoped-check records.
- FIND-TASK-005-8: two mandatory Rust item documentation omissions.

One cohesive remediation is TASK-005-R1-gateway-recording-and-status.md.
Evidence gaps may close with valid existing evidence or focused assertions;
they do not demand production changes. No new contract, authority decision,
benchmark or broad integrated journey suite is needed. There are no prior
closures or unsuccessful remediation rounds to assess.

## Verification and limits

The task's recorded b7a41d7be execution carries forward: its diff to this
candidate changes only plan/task records, with production and tests identical.
Actual assertions were inspected independently. This establishes the passing
portions above, while missing assertions and required records remain gaps.

Review git diff --check for base-to-candidate passed. No independent Cargo,
Postgres journey or browser screenshot execution is claimed. Docker socket
access was denied. A focused UI vitest attempt failed during pnpm dependency
setup with ERR_SQLITE_ERROR before tests ran. These are environment limits,
not product findings. Source remained immutable and no commit, push, git
configuration or production/test edit was performed.

The defects and evidence gaps are within settled approved behavior and have
independent source validation. They require FIX_REQUIRED rather than a spec
revision or an access-based BLOCKED verdict.
