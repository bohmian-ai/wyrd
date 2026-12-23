# TASK-008 r3 verdict

FIX_REQUIRED

## Immutable subject and authority

- Candidate: 9a0f807cd1fcfbf22dc6e32ddf69207312c4468e, detached checkout.
- Prior candidate: ad9094f56ea2cfffb0b811024c3d7fbbd5580b16.
- Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
- Approved contract: changes/active/wyrd-ui-refresh/spec.md, revision 4.
- Prior records: review/TASK-008-r2/, including TASK-008-R2-xhr-onload-reuse.md.

Reviewed git diff ad9094f56 9a0f807cd, TASK-008 hunks only. The prior candidate is an ancestor; no patch-correspondence substitution is necessary. TASK-002 records in the range are excluded. The cumulative task remains context, with unchanged r2 acceptance evidence carried forward. This review checks the sole open FIND-TASK-008-2 and affected regressions, without restarting discovery.

Applied the maintainer-worktree revised wyrd-task-review skill, which supersedes this checkout's copy; root and TypeScript AGENTS.md; changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md; approved REQ-027–030 and the Browser RUM section of architecture/wyrd-design.md. Prior security, storage, query and projection authority/evidence remains applicable to unchanged owners. Current user scope controls proportionality and restricts output to these two review records. No links or attribution are included.

## Independent coverage and navigation

A fresh ponytail-rev independently checked prior finding closure, the SDK patch, affected lifecycle paths, unit assertions, real relay journey assertions, and supplied execution evidence. A separate fresh focused validator independently checked the remaining abort-handler reuse defect before its retention. The orchestrating role assembled this verdict from those results.

The concrete lifecycle boundary is BrowserRum XHR open/send/terminal-listener ownership in sdks/wyrd-sdk-ts/wyrd/src/browser.ts:696–754. Its direct proof consumers are tests/unit/browser-rum.test.ts:230–312 and the UI's src/lib/ui-rum.integration.test.ts:581–672. The existing settle/queue/relay/storage consumers remain unchanged. Separate broad repository, system, security, storage and maintainer specialists were omitted because this small browser lifecycle patch changes none of those ownership boundaries. The focused independent lifecycle check supplies the needed additional expertise; no selected report is missing.

## Reconciled review matrix

| Existing requirements/scenarios | Implementation and proof | Status |
| --- | --- | --- |
| REQ-027/028, S02a, FIND-2 onload reuse | browser.ts separates finish from loadend and gates the latter on DONE. Unit reuse case asserts no early /api/eight resource, then statuses 200/201; real relay reuse journey asserts /api/five and /api/six each succeed once. Task r2-remediation evidence records focused units and five browser journeys passing, and failure against the prior SDK. | PASS for this reported ordering |
| REQ-027/028, S02a, other terminal/reentrant orders | DONE gating preserves ordinary terminal completion and suppresses a prior trailing loadend while the next request is pending. It does not establish ownership of abort outcome before application callbacks can reopen the object. Independently confirmed ordinary onabort reuse still misclassifies the aborted request. Detailed validation and correction are recorded once in findings-validation.md under FIND-TASK-008-2. | FAIL |
| REQ-027, S02b–c; REQ-028, S03a–b | Existing stop/start/clear, queue/retry, identity/vitals and trace-origin/correlation assertions remain. Updated relay case asserts eight held and then eight delivered events, with no cleared event. Supplied unit/browser executions pass; no changed delivery or trace owner invalidates prior proof. | PASS, FIND-1 remains closed |
| REQ-028 S01a–b; REQ-029 S04a–c; REQ-001/028/029 S05a–c; REQ-030 | Carry forward r2 source-backed rows for tenant attribution/refusal/deduplication, private source-map access and unavailable maps, bounded offload, artifact lifecycle, actual Bifrost query counts, usage accounting, precise Python contracts and Rust error documentation. Their source, dependencies and authority are unchanged by the remediation. | PASS, FIND-3 through FIND-8 remain closed |

No new finding ID or product obligation is introduced. The supported application journey still produces inaccurate resource outcomes in one ordinary reuse order, so the task cannot pass on the successful onload test alone.

## Verification and limits

The task's r2 remediation section records exit 0 for fmt, TypeScript format/lint/typecheck, 114 SDK units, ui:check with 161 tests, 15 browser-rum units, SDK build, and five real-browser integration journeys through repository Postgres and the authenticated relay. These are supplied implementation results inspected with their assertions, not fresh review suite executions. Prior unchanged r2 evidence remains valid within the carried-forward rows above.

Directly inspected /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r3-lints.log: workspace all-feature/all-target Clippy and server Clippy complete, with final exit 0. git diff --check ad9094f56 9a0f807cd passes.

A fresh focused attempt, mise exec -- pnpm exec vitest run tests/unit/browser-rum.test.ts -t 'reused XMLHttpRequest', from the SDK package stopped before execution: mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise. No fresh browser, Docker/Postgres journey or screenshot execution is claimed. The remaining defect has independent source/event-order validation; these sandbox limits are not product findings. No benchmark or broad gate was requested or run. This patch adds no PostgreSQL, Scribe, object-store or Vault wait.

## Convergence and next bounded correction

This is the second unsuccessful remediation review. The DONE guard closes the reported onload premature-settlement path; FIND-2 remains an incomplete original lifecycle correction, rather than a fix-induced regression, unrelated original defect or expanded expectation. Seven prior findings stay closed.

Keep the next correction within existing per-request terminal outcome ownership in browser.ts, preserving DONE filtering, application callbacks, accurate success/error/abort/timeout results, trace association and nonblocking delivery. findings-validation.md contains the smallest correction boundary and observable closure scenarios. Under the explicit two-record output restriction, no separate remediation task file was created. No source/test edit, commit, push or Git identity change was performed.
