# TASK-008 r4 verdict

PASS

## Immutable subject and scope

- Candidate: f20b0970d29abc5dc9581022c6bb23202360ea9c, detached checkout.
- Prior candidate: 9a0f807cd1fcfbf22dc6e32ddf69207312c4468e.
- Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
- Approved contract: changes/active/wyrd-ui-refresh/spec.md, revision 4.
- Prior records: review/TASK-008-r3/ and review/TASK-008-r2/TASK-008-R2-xhr-onload-reuse.md.

Reviewed git diff 9a0f807cd f20b0970d, TASK-008 hunks only. The prior candidate remains an ancestor; no patch-correspondence substitution is needed. Already-reviewed merge changes, including vala-sql, are outside this review. The cumulative task and prior validated records supply unchanged acceptance evidence. The inherited task frontmatter revision does not supersede the approved revision 4 specified by the maintainer.

Applied the revised wyrd-task-review skill from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md, root and TypeScript SDK AGENTS.md, changes/spec-driven-development.md, agent_docs/maintainer-style.md, TESTING.md, approved REQ-027–030 and the Browser RUM section of architecture/wyrd-design.md. Unchanged security, storage, query and projection authority remains covered by prior validated records. This is a focused closure and regression review at the conventional UI standard, without renewed task discovery.

## Independent coverage and navigation

One fresh independent remediation validator checked FIND-TASK-008-2 closure, changed source and assertions, affected XHR lifecycle paths, and proof strength. Its result is findings-validation.md; this verdict reconciles that result with prior acceptance evidence. No new blocking proposal required another source validator.

The concrete boundary is initBrowserRum's XHR instrumentation in sdks/wyrd-sdk-ts/wyrd/src/browser.ts: open/send/abort, per-request terminal closures and retirement, then the existing resource settlement and queue. Direct proof consumers are sdks/wyrd-sdk-ts/wyrd/tests/unit/browser-rum.test.ts and crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-rum.integration.test.ts, whose browser fixture sends through the authenticated relay. The independent validator owns lifecycle, consumer, invariant and evidence coverage for this bounded remediation. Separate invariant, repository, maintainer, system and domain specialists were omitted because the small wrapper changes no durable, security, tenancy or cross-tier ownership boundary, introduces no substantial abstraction, and can be fully checked within this focused assignment. No selected report is missing.

## Reconciled review matrix

| Existing requirements/scenarios | Implementation and assertions/execution evidence | Status |
| --- | --- | --- |
| REQ-027/028, S02a, FIND-TASK-008-2: earlier application abort handler reopens/sends | The abort wrapper marks the active request's existing onAbort closure before native dispatch. Reopen finishes that request as aborted and removes its maps/listeners before replacement send installs fresh ownership. The unit asserts /api/nine aborted with null status, no early /api/ten result, then exactly one /api/ten success at 204. The real browser journey installs onabort before send and asserts /api/seven aborted and /api/eight successful once each. Task r3-remediation evidence records both regressions failing against the prior SDK and passing after the fix. | PASS, FIND-2 closed |
| REQ-027/028, S02a: onload/loadend reuse, ordinary abort and mid-flight reopen | Existing open settlement and DONE-only loadend handling are preserved. The independent trace confirms cleanup cannot transfer the old abort mark to the replacement request. The expanded unit retains earlier exact outcome assertions and 200/201 onload-reuse statuses; the real browser journey retains its earlier six resource outcomes. Recorded focused units and five browser journeys pass. | PASS |
| REQ-027, S02b–c; REQ-028, S03a–b | Stop/start/clear, bounded delivery, trace propagation, identity and vitals owners remain unchanged. The updated real-browser reuse journey requires exactly ten held events while stopped, zero delivered, then ten delivered after restart and one cleared event. Existing unit and main journey assertions remain; supplied affected executions pass. | PASS, FIND-1 remains closed |
| REQ-028, S01a–b; REQ-029, S04a–c; REQ-001/028/029, S05a–c; REQ-030 | Carry forward r2/r3 source-backed evidence for scoped attribution/refusal/deduplication, private source-map access and missing artifacts, bounded CPU offload, artifact lifecycle, actual Bifrost query counts, usage accounting, authored Python contracts and Rust error documentation. The remediation changes none of those owners or relevant contracts. | PASS, FIND-3 through FIND-8 remain closed |

No validated blocker remains. Detailed FIND-2 disposition and affected lifecycle reasoning are recorded once in findings-validation.md. No remediation task or specification revision is needed.

## Verification and limits

Inspected the task's r3-remediation evidence and actual changed assertions. It records exit 0 for fmt, ts:format, ts:lints, ts:typecheck, ts:test:unit (114), ui:check (161), browser-rum.test.ts (15), SDK build, and the existing repository-Postgres real-browser authenticated-relay integration command (five journeys). The focused reused-XHR selector and relay runner remain those documented in the task. These are supplied implementation results, not fresh review executions. Prior unchanged acceptance evidence remains valid within the carried-forward rows.

Directly inspected /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r4-lints.log: workspace all-feature/all-target Clippy and server Clippy finish successfully; final line is exit 0. git diff --check 9a0f807cd f20b0970d passes.

A fresh attempt from the SDK package, mise exec -- pnpm exec vitest run tests/unit/browser-rum.test.ts -t 'reused XMLHttpRequest', stopped before execution because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise. The initial mise-wrapped CodeGraph attempt encountered the same setup limit; the independent validator used the available CodeGraph MCP entry before reading source. No fresh browser, Docker/Postgres journey or screenshot execution is claimed. The maintainer explicitly permits reliance on supplied evidence and source under sandbox limits.

The wrapper adds no wait on PostgreSQL, Scribe, object storage or Vault, no endpoint await, and no durable machinery. No benchmark or broad aggregate was requested or run.

## Prior closure and convergence

The earlier unsuccessful rounds narrowed the original lifecycle defect from terminal-listener reuse to onload ordering and then the early application abort handler. This correction closes that remaining original path at the existing owner, preserves the previous corrections, and introduces no independently identified material regression. FIND-1 and FIND-3 through FIND-8 stay closed; expectations have not expanded.

Final identity checks preserve the candidate. Only the two requested r4 review records were written. No source/test edit, commit, push or Git identity change was performed.
