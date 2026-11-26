# TASK-007 focused remediation verdict

FIX_REQUIRED

One validated blocker remains: FIND-TASK-007-6. FIND-TASK-007-1 through FIND-TASK-007-5 are CLOSED. The new blocker concerns maintenance-target startup validation, not the five remediation fixes. Its full definition is recorded once in findings-validation.md. Remediation: TASK-007-R2-maintenance-retention-validation.md.

## Immutable subject and scope

- Candidate: 14cb5ff8ad93d5b3d40541368c272703b47af96a, detached checkout /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r2.
- Cumulative base: ec991935ae2b116fa841de86e53fb09526eb4f54. Direct git diff ec991935a 14cb5ff8a reviewed.
- Prior candidate: 1e377e7a122854d28e9b36ad6c892b3c89adaeb8. Direct remediation diff inspected with merged predecessor changes distinguished from task fixes.
- Task branch: task/wyrd-ui-refresh/TASK-007. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md. Contract: SPEC-wyrd-ui-refresh revision 4; revision 3 adds REQ-031, revision 4 removes Change Requests.
- Integrated predecessors TASK-001 and TASK-009; prior review TASK-007-r1 and TASK-007-R1-query-state-and-history.md retained as context. This round checks five finding closures, affected paths, newly added S02b physical expiration under ruling be35b4056, and the reported balanced OR, configured view, boot-order and cap fixes. S03b waits for TASK-003 and is excluded by the caller.

The candidate stayed unchanged. Only records under this new review directory were written. No production code or tests were changed; no commit, push or Git identity changes occurred.

## Authority and independent assignments

The maintainer-designated revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md governs, together with that worktree's TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md. Applicable authority also includes root/nested AGENTS.md, approved spec, original task, implementation-plan.md decisions and hard rules, approved design/mock/src, owning architecture sections and agent_docs guides, and .agents/skills/wyrd-ui/SKILL.md. Required behavioral proof was assessed; superseded per-scenario TDD ordering was not a gate.

A fresh ponytail-rev independently reviewed closure, affected UI/mock/state consumers, permission overflow and balanced OR, query counts, invariant coverage and carried-forward proof. Its report is findings-validation.md. A separate fresh domain-rev assessed the materially new physical-expiration lifecycle, shared configured horizon, boot/view/cap, storage and tenancy safeguards in task-review-domain.md. The domain proposal was independently source-validated by ponytail-rev before retention. The calling role orchestrated and assembled these records. Additional system/invariant/repo/maintainer reviewers were omitted because the selected boundaries cover the bounded changes; no separate state machine, cross-tier redesign or deployment recovery mechanism was added.

Navigation: Query load/action → query-host → Node executor → Bifrost/server/Oracle; Workbench → SqlEditor/bind editor/ChartBuilder; Oracle terminal → complete source-set gate → existing Scribe outbox → bounded retained profile → current source authorization; configuration → boot → Forge declaration → PostgreSQL cutoff → existing metadata-only expiration; expiration view projects that same configured horizon. Source and assertion locations are in the two reports.

## Reconciled coverage matrix

| Requirement / existing scenario | Implementation and assertions/execution evidence | Result |
|---|---|---|
| REQ-001 / S05a, S05b | Prior responsive, keyboard and refused/missing-state assertions carried forward; added typed control narrow-width correction remains covered by recorded browser checks. No affected dependency invalidates this evidence. | PASS |
| REQ-006 / S03a / FIND-1 | Workbench explicit typed controls → real browser/BFF/query assertions for numeric, boolean, null and literal numeric-looking string; component empty-number editing assertion. Accepted spec-required selector difference applied. | PASS; CLOSED |
| REQ-006 / S03a / FIND-2 | SQL and bind edit callbacks use existing URL serialization; browser checks address before Run, reloads exact typed values and observes zero runs. | PASS; CLOSED |
| REQ-006 / S03a / FIND-3 | Workbench owns chart configuration across child unmount; browser changes settings then traverses Results/Details/Chart with one total Run. Component proof checks example reset. | PASS; CLOSED |
| REQ-006 / S03a, S05b / FIND-4 | Real browser cancellation journey waits for server admission/running, cancels, observes request removal/no late rows and successful subsequent Run. Original early-abort case retained. | PASS; CLOSED |
| REQ-006 / S03b | Shared analytics/Service population seam requires TASK-003 output. | Excluded by caller; not this verdict's blocker |
| REQ-025 / S01a–b, S02a | Prior actual same-execution capture, distinct nodes/stages, opt-out, metrics and timeout/partial assertions remain unchanged. Wire and language projections remain unchanged by remediation. | PASS, carried forward |
| REQ-026 / S02b recording/read-time visibility | Existing actual-server recording-loss/witness and old-hidden/current-visible journeys; overflow deliberately preserves live query success while declining unsafe history. | PASS |
| REQ-026/031 / new physical S02b | Forge partition_expiry::query_history_expires_after_the_configured_window asserts ten-day view, twelve-day removal, eight/one-day survival and strict file subset after production maintenance; two recorded Forge journeys pass. Shared config propagation follows test overrides. | FAIL only for FIND-6 startup bounds on maintenance target; valid-horizon expiry/view/boot-order proof passes |
| REQ-026 / S02c–f / FIND-5 | Complete distinct-source-set check before recording; 63/64/65 unit boundary assertions and real 65-grant successful query followed by recorded witness and NOT_FOUND for creator/admin. Ordinary history/source/payload/key-ceiling rights proof retained. | PASS; CLOSED |
| REQ-026 / S04a–b | Existing graph interactions, metrics/unknown/coverage/ranking/redaction assertions and recordings unaffected. | PASS, carried forward |
| REQ-030 / connected surfaces | Existing shipped SDK/MCP/wire proof and generated projection evidence remain applicable; no contract changes in fixes. Shared RecordTable/TASK-004 semantics retained. | PASS, carried forward |
| Mandatory mock fidelity | Changed bind/URL/chart paths compared to approved source and accepted differences; explicit typed selector acceptance applied. Prior unaffected mock review retained. | PASS |
| Mandatory query/performance audit | Independently traced production load, BFF, executor and server statements plus regression assertions; detailed audit in findings-validation.md. | PASS |
| Proportionality and applicable invariants | Existing state, recorder and Forge owners reused; balanced OR fixes stack depth without changing authorization leaves. No new durable coordination or generic machinery. Current retention validation misses its maintenance consumer. | FAIL only for FIND-6 |

## Actual query counts

Query is the only task-owned UI route whose implementation is touched. Its normal load issues one table-list and one first-recognized-table describe metadata operation, zero analytical SQL. No recognized table means list only. A request identity adds one profile request and exactly one internal tenant-scoped SYSTEM SELECT, filtered by bound request identity and recorded_at lower bound, newest-first LIMIT 1; request Bloom and daily partition pruning apply. It never reruns source SQL. Independent metadata operations execute concurrently.

Run executes one profiled bounded authored query; malformed forms execute zero. Form completion disables automatic load invalidation. Each uncached schema expansion issues one describe, with duplicate in-flight prevention. Normal shipped example switches reuse traces.spans. SQL/bind/range/limit edits, Results/Chart/Details, sorting/export and graph interactions issue zero reads. Cancel closes the existing stream; status/cancel lifecycle traffic does not rerun SQL. The changed expiration endpoint projection introduces zero analytical reads; its Settings route is unchanged from TASK-009.

No N+1, duplicate/combinable analytical reads, independent serial SQL or missing tenant predicate was found. Example queries bind timestamp bounds and aggregate in SQL. Their approximate percentile remains inexact under the accepted verbatim-example ruling. Authored SQL semantics are preserved; charts do not reaggregate rows. Query-count regression assertions and the new edit-without-run browser assertions are inspected in findings-validation.md. No new hot-path PostgreSQL/Scribe/object-store/Vault waits are introduced by remediation; physical expiry uses sanctioned background Forge waits.

## Verification and limits

The task's R1 evidence records format, ui:check with 133 tests, five focused Query components, five browser journeys, four Oracle profile journeys, two Forge journeys and affected unit checks passing. Assertions and real dependency boundaries were inspected independently. Relevant behavior was verified at b4e773f88; git diff b4e773f88 14cb5ff8a changes only task evidence, preserving applicability.

The supplied current-candidate log /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r2-lints.log ends exit 0: workspace Clippy with all features/targets and shipped wyrd-server binary both pass. Independent git diff --check ec991935a 14cb5ff8a passes.

Independent reruns did not reach assertions. Initial mise state writes were denied; retrying with MISE_STATE_DIR under /tmp reached definitive environment limits: pnpm's StoreIndex database could not open, and the repository Postgres wrapper could not access Docker's socket. These are setup limits, not product findings or failed behavioral tests. No Cargo operation was started; supplied evidence plus inspected assertions are used as authorized. No benchmarks were requested or run.

This is the first focused remediation review, not two unsuccessful remediation rounds. All original findings have converged to closure; the next scope is one configuration-owner correction and target-specific tests for the newly connected maintenance consumer. No specification revision is needed.
