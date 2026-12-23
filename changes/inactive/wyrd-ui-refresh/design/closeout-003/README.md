# CLOSE-003 design completeness

Status: finalized by maintainer agreement on 2026-12-01 and instruction to
complete the SQL/specification reconciliation for planning. No production
implementation, native SQL/plan result or predecessor acceptance is created here.

## Outcome and boundaries

Reconcile the remaining original TASK-001–010 and remediation implementations:
retain correct code/tests, apply approved simplifications, remove replaced
machinery, integrate assigned outstanding work and verify the combined result.
Exactly three closeouts remain the sequence. CLOSE-003 owns Cards, Home,
Settings/Usage/Gateway/administration, RUM, supporting analytics collections,
Query/platform final reconciliation and whole-change verification. Observe,
Verify and PR page reconciliation stays CLOSE-002. Experiment remains deferred
to verdict-response-mapping. No frozen-worktree cleanup, new product workflow,
benchmark campaign or fourth verification task.

## Owning contracts

| Area | Agreed implementation and source of truth |
|---|---|
| Cards | [Per-kind owners](../closeout-001-sql/cards/README.md): shared exact/version/related reads; Service Overview is declaration-only with investigation links; Charts has four removable starters and saved customization. Model/Data remove duplicate telemetry/drift readers. Repository retains reach/readiness and selected policy. |
| Home | [Page owner](../closeout-001-sql/home/overview.md): ten failed executions, twelve observed Services with batched trends, inventory and two personal starter charts; approved selection table/API, saved-empty semantics and fixed budgets. |
| Usage/Gateway | [Usage](../closeout-001-sql/usage/overview.md) and [Overview](../closeout-001-sql/gateway/overview.md), [Deployments](../closeout-001-sql/gateway/deployments.md), [Controls](../closeout-001-sql/gateway/controls.md), [Pricing](../closeout-001-sql/gateway/pricing.md): implement approved flat SQL, typed projections, independent loading and bounds against the delivered foundation. |
| Administration | [Consumer contract](administration.md) and [SQL owner](../closeout-001-sql/settings/administration.md): searchable Role pages/exact selection, complete account permissions beside paged provenance, compact Settings counts, batched directory enrichment and assigned redacted issuer/Operator/platform lists. |
| Analytics collections | [Consumer contract](analytics.md) and [SQL owner](../closeout-001-sql/analytics/collections.md): revision/reference continuation, exact visibility before LIMIT and global hidden-entry count; existing machine surfaces, no new UI screen. |
| RUM | [Performance/Sessions/Errors owners](../closeout-001-sql/rum/README.md): implement approved SQL, ingestion-time filters, paging, independent loading and HTTP/TypeScript UI read scope; preserve browser/relay/setup/maps producers. |
| Query/platform | Existing REQ-006/020–026 and original owner tasks retain workbench/profile/cancellation, registered subsystem trace selection and protected platform-plane behavior. Reconcile/prove the integrated result rather than redesign it. |

The two new SQL owners reconcile statements already supplied in historical
CLOSE-13 J5–J9, CLOSE-14 Y1–Y3 and CLOSE-3. They correct incomplete projections,
visibility and read estimates under later maintainer approvals. Old drafts,
audit solutions and old per-task status/read tables are evidence, not competing
contracts. No settled page decision needs another approval; private factoring,
helper names and equivalent bind composition remain implementation-owned.

## Predecessor inputs and execution boundary

[CLOSE-001 execution state](../../closeout-001-state.md) owns its actual progress;
it currently records maintainer acceptance of candidate e3563a285. Consume its
reviewed integrated policy/accounting/pricing/storage projections, flat PR source
and retained Oracle/Bifrost fixes, not a different worktree's partial state.
Its open integration notes explicitly assign stale Settings `object_content`
consumers and Gateway Settings UI to CLOSE-003. Do not reopen its design or
change its worktrees.

CLOSE-002 supplies the shared execution-source calculation and accepted-result
selection, Metrics SQL/calculations, SQL-owned chart-time behavior and reconciled
Observe/Verify/PR/shared UI adapters. Its [latest inspected r2 verdict](../../review/CLOSE-002-r2/verdict.md)
is FIX_REQUIRED for range-only metric-key invalidation; this design does not
claim a PASS or take ownership of that correction. Planning can proceed now;
execution follows the approved sequential dependency and consumes the accepted
CLOSE-002 output/evidence when delivered. No new task or design decision is
needed merely because predecessor remediation is in progress.

## Observable success and handoff

The [specification revision 8](../../spec.md) records the existing approvals:
REQ-002–004 for Home/Cards, REQ-028 for RUM scope, REQ-035 for the administration/
analytics completions, with existing Usage/Gateway/Query/platform obligations.
All identified material decisions are settled; there are no open product or
contract questions in this design.

Reuse existing journeys, StatementCapture at two sizes, native EXPLAIN fixtures
and browser owners. Prove source population, exact identity/pins, viewer/tenant
and content denial, filter/cursor/range invalidation, local source failure,
page budgets and hover preload reuse. Native-unverified compositions remain
execution work; output LIMIT alone is not evidence of pruning. Count full shared
layout/control/authorization work and dependency waves separately from data
ceilings. Do not rebuild tests for unchanged owner guarantees.

CLOSE-003 includes final integrated verification of the three closeouts and
remaining original-task outcomes, generated contracts/authority updates, existing
format/lint/UI checks and the approved integrated gate once, plus the actual
light/dark and narrow/wide walkthrough. Record concrete evidence in its task's
acceptance scenarios; no extra ledger/handoff file. The maintainer initiates
review and Git actions. [The proposed CLOSE-003 task](../../tasks/CLOSE-003-cards-settings-integrated-closeout.md)
now carries this finalized design into acceptance scenarios. Neither artifact
initiates implementation or implies the integrated result passes.

Documentation validation: the independent comprehension pass found no remaining
material ambiguity after aligning the spec's exact/family Service execution
clauses. Relative file links, Markdown fences and diff whitespace checks pass.
No native SQL, browser or implementation test result is claimed.
