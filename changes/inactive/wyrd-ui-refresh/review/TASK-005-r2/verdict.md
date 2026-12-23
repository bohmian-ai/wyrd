# TASK-005 focused re-review verdict

PASS

## Immutable subject

- Candidate: 1f3f1493d3cf551cfcd7af343a696514837634cd, detached.
- Cumulative base: 6f13dfc333fef02caa3157d30239e40314bf4974, computed with git merge-base against change/wyrd-ui-refresh.
- Latest predecessor merge: 750700ab52873cce983829abc3a34c1f05d25647, whose first parent is 57ad7c07a3f225dfead4f5caf1a711dc3d0060b1.
- Prior reviewed candidate: 6799e991c91c12fe5e509debd7c5b9ce0f671e55.
- Task branch: task/wyrd-ui-refresh/TASK-005.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md.
- Specification: SPEC-wyrd-ui-refresh revision 4, approved.

Reviewed the prior-candidate remediation range and cumulative task diff directly. Scope is closure of FIND-TASK-005-1 through FIND-TASK-005-8 and affected paths. Integrated TASK-001 and TASK-009 remain predecessor context. REQ-031 assigns the expiration mechanism and panel to TASK-009; gateway.calls is not among its initial tables. Both Settings entries survive integration. Change Requests remain excluded. Older task revision and RED-order prose do not override revision 4 or the revised workflow.

## Authority and independent coverage

Applied AGENTS.md and applicable directory rules, the spec, original task, implementation-plan.md including Orchestrator decisions and Maintainer hard rules, owning Gateway recording/pricing/status and Bifrost query/security authority, agent_docs guidance and the local wyrd-ui skill. The maintainer-specified revised task-review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the wyrd-ui-refresh worktree supersede older workflow mechanics. Acceptance assesses behavioral proof, not historical per-scenario TDD order.

One fresh ponytail-rev independently checked all prior closures, affected source/callers/assertions, evidence correspondence, mock fidelity, actual query counts and retained coverage. Its report is findings-validation.md. The calling role established identities and authority and reconciled that report into this verdict; it did not validate its own findings.

Additional discovery and specialists were unnecessary for this bounded remediation: prior behavior, domain and UI reports supply source-backed unchanged coverage, and the fresh validator explicitly traced invocation/outbox/tenant loss health, catalog SQL, status consumers, BFF/components and query authorization. No new blocker or material ownership redesign required another independent source check. General repository rules, public projections and unchanged failure paths remain covered by carried-forward evidence, with affected seams rechecked.

Navigation: GatewayInvocation produces refusal/call facts, capture stages them through the existing outbox, GatewayRecorder supplies tenant health through GatewayAdministration::status, and the Gateway BFF projects status into Overview, Controls and Deployments. Existing catalog/snapshot/ledger owners retain pricing and budget behavior; Secrets retains credential lifecycle.

## Reconciled acceptance matrix

Exact source/assertion locations and execution correspondence are in findings-validation.md. Unchanged rows reuse the prior validated coverage where dependencies and authority remain applicable.

| Requirement / existing scenarios | Implementation and behavioral proof | Result |
|---|---|---|
| REQ-017 / S01a | Existing metadata-only capture/outbox path; Rust, Python and TypeScript status journeys preserve capture-disabled recording without payload reservation. | PASS |
| REQ-017 / S01b | Warm unhealthy-policy 503 now stages a refusal from the cached snapshot; focused Postgres test asserts zero dispatch, refused/failed/code/zero attempts/no payload, then recovery. Existing payload/stream/cancellation proof remains valid. | PASS |
| REQ-017 / S01c | Public Rust journey holds actual outbox occupancy until a successful call completes; public status reports shed loss and time only to its tenant. Overview exposes recording freshness/loss and unknown state. | PASS |
| REQ-017 / S02a-S02b | Unchanged bounded attempts, provider usage normalization, logical-call retry/fallback and subset/tier pricing assertions retain prior proof. | PASS |
| REQ-019 / S03a-S03c | Existing background catalog, pinned budget valuation and immutable provenance journeys retain proof; SQL persistence test now always enters PgFixture. | PASS |
| REQ-019 / S03d | Existing real journey distinguishes unbudgeted unpriced execution from budget-covered refusal. | PASS |
| REQ-018 / S04a | Production BFF journey retains reads, independent saves, permission refusal and no mutation; recording card matches live status. | PASS |
| REQ-018 / S04b | Stored budget facts match enforcement before/after draft edits; unknowns remain unknown. Partial deployment reads and active-key cooldown are honest. Public status projections retain prior coverage. | PASS |
| REQ-001/018 / S05a | Existing Secrets lifecycle/context round trip remains intact with no duplicate credential owner or secret readback. | PASS |
| REQ-001 / S05b | Affected source matches mock and accepted deviations; recorded light/dark desktop/phone production comparisons and overflow assertions remain applicable. | PASS |
| REQ-030 / connected delivery and gates | Exact-focused execution records, generated-contract and tenant-boundary checks supplied; SQL false-success guard removed; both default methods documented; exact-candidate Clippy passes. | PASS |
| Mandatory query audit / S04a | Independent load/action/handler trace confirms bounded, tenant/time-pruned SQL, concurrent independent reads, exact aggregates and query-count regression assertions. | PASS |

## Query and mock reconciliation

| Page load | Actual Bifrost SQL requests | Gateway REST reads |
|---|---:|---:|
| Overview | 2 concurrently | 2 |
| Controls | 1 | 7 |
| Deployments | 0 | 4 |
| Pricing | 0 | 3 |
| Secrets | 0 | Existing owner reads plus one deployment read |

Overview range/deployment navigation repeats two queries. Successful enhanced Controls saves invalidate one-query loads; successful Pricing saves add no Bifrost query. Draft edits, client validation refusal, and detail open/close within loaded tabs add none. Actions contain no Bifrost query; document reloads use the destination route count. Full interaction accounting is in findings-validation.md.

The authenticated session and verified caller supply tenant context. Both Overview scans bind started_at bounds and optional deployment; Controls binds this month's interval. Counts, exact DECIMAL costs/token sums and percentile_cont remain in SQL. The two Overview statements preserve logical-call versus unnested-usage cardinalities. No N+1, duplicate/combinable-read defect, missing pruning, inexact aggregate, serial independent read or missing query-count regression test remains.

The Limits card follows the mock without extra consumption/remaining/reset columns. The Call recording card, budget facts row, and Status unknown pill/cooldown copy are accepted differences. Other prior accepted differences remain bounded by their rulings; no new unsupported difference was established.

## Closure and verification limits

All eight stable findings are CLOSED in findings-validation.md. No finding remains and no remediation task is required. This first remediation re-review establishes closure; no unsuccessful-round convergence assessment applies.

The task supplies exact-focused runtime, SQL, SDK and browser execution records. Gateway runtime, outbox, SQL-test and Rust status-journey inputs are unchanged between the final remediation proof commit 57ad7c07a and this candidate. The post-merge record renews Gateway browser, ui:check, format, codegen, tenant-isolation and lint checks. These results remain credible for the inspected assertions; no broad journey rerun or benchmark is required.

The supplied exact-candidate lint log ends exit 0 after workspace all-features/all-targets and server-binary Clippy. Independent cumulative git diff --check passes. Local focused UI execution stopped before tests because mise could not write its trusted-config symlink outside the writable sandbox. No independent Cargo, Postgres, browser rerun or fresh image inspection is claimed. This setup limit is not a product finding; candidate-equivalent recorded executions and independent source/assertion checks provide sufficient behavioral proof.

HEAD and tracked source remained unchanged. Only review records under changes/active/wyrd-ui-refresh/review/TASK-005-r2/ were written. No commit, push or Git configuration change was performed.
