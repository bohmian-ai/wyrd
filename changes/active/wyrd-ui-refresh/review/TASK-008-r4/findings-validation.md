# TASK-008 r4 findings validation

Recommended verdict: PASS.

## Immutable subject and scope

Candidate: f20b0970d29abc5dc9581022c6bb23202360ea9c.
Prior candidate: 9a0f807cd1fcfbf22dc6e32ddf69207312c4468e.
Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
Approved contract: changes/active/wyrd-ui-refresh/spec.md, revision 4.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Prior evidence: review/TASK-008-r3/verdict.md, review/TASK-008-r3/findings-validation.md, and review/TASK-008-r2/TASK-008-R2-xhr-onload-reuse.md.

Applied the maintainer-worktree revised wyrd-task-review skill, root and TypeScript SDK rules, spec-driven workflow, maintainer style, testing guidance and the Browser RUM architecture. The task's inherited revision-2 frontmatter does not replace the approved revision-4 contract specified for this review. Reviewed git diff 9a0f807cd f20b0970d, TASK-008 hunks only; unrelated reviewed merge changes are excluded. Prior-candidate ancestry remains intact.

This independent remediation validation covers FIND-TASK-008-2 closure and affected XHR lifecycle, instrumentation ownership, measured-resource consumers and stopped delivery. Navigation: initBrowserRum/install in sdks/wyrd-sdk-ts/wyrd/src/browser.ts; its open/send/abort closures and settle/record consumers; tests/unit/browser-rum.test.ts; and the real Chromium/relay/server fixture in crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-rum.integration.test.ts. CodeGraph was consulted before tracing source. No full-task discovery was restarted.

## Finding closure

FIND-TASK-008-2: CLOSED. The existing INCORRECT finding was valid on the prior candidate; its remaining abort-handler ordering is corrected here under REQ-027/028 and S02a.

At browser.ts:694–703, the SDK saves native abort and wraps it. Before native abort can dispatch any application handler, aborting.get(this) invokes the current request's existing onAbort closure, setting that request's captured aborted flag. When the application's earlier onabort opens the same object, open at :704–705 settles the old request with aborted already true. finish retires its listeners and both ownership entries at :725–741 before recording its resource. Replacement send installs its own fresh false flag and new ownership entries at :720–751. The old flag cannot transfer into the replacement request.

The prior trailing-loadend fix remains: onLoadEnd at :732–735 finishes only at DONE. An old loadend arriving while the replacement request is pending cannot settle or retire that replacement. On its own completion, the replacement records its own outcome/status, URL, method, duration and captured trace context through unchanged settle. This is the existing browser owner with a small WeakMap and native-method wrapper; no framework or duplicate delivery workflow was introduced.

The focused unit at browser-rum.test.ts:230–337 installs the application's abort listener before sending /api/nine. That listener opens/sends /api/ten. It asserts no /api/ten resource after abort and flush, then completes it at 204. Its exact final list requires one /api/nine aborted resource and one /api/ten ok resource; statuses for the final four resources must be 200, 201, null and 204. Thus the assertions distinguish the original misclassification, premature replacement settlement, duplicates and missing real completion.

The real-browser reused-XHR journey installs the actual onabort property handler before send, aborts /api/seven, and opens/sends /api/eight inside that handler. Its exact relayed list requires /api/seven aborted and /api/eight ok, alongside all six earlier resources. The fixture loads the built browser entry and uses the existing authenticated same-origin relay backed by WyrdTestServer and repository Postgres. This supplies the connected browser boundary alongside the finer unit timing assertion.

## Affected behavior and carried-forward proof

Repeated success, ordinary abort followed by success, mid-flight reopen, onloadend reuse and onload reuse remain asserted in the existing unit. The real browser journey retains ordinary abort and onload reuse. open still settles an unfinished prior request as aborted; retirement removes the old abort marker before a new send installs its own. Native abort remains responsible for application event dispatch. No application handler is replaced by the SDK patch.

The stopped-page journey still hides the page and dispatches visibilitychange/pagehide after stop. It now requires ten queued and zero delivered events while stopped, then ten delivered with an empty queue after restart, unique event identities, and exactly one cleared event that never reaches the relay. Central delivery and collection guards remain unchanged. Trace propagation and measured-field construction also remain unchanged and retain the task's recorded passing proof.

FIND-TASK-008-1 and FIND-TASK-008-3 through FIND-TASK-008-8 remain closed. Carry forward the r2/r3 source-backed acceptance rows for tenant/Service attribution and refusal, retry/deduplication, controls/vitals, bounded source-map execution, artifact authorization/lifecycle, actual query counts, accounting, authored Python contracts and Rust documentation. The focused patch changes no owning contract, backend dependency or durable consumer that invalidates that proof. No new material finding or missing coverage was identified within the assigned scope.

## Evidence and verification limits

The task's r3 remediation section records both added regression cases failing against 9a0f807cd and passing with this correction. It records exit 0 for fmt, ts:format, ts:lints, ts:typecheck, ts:test:unit (114), ui:check (161), browser-rum.test.ts (15), SDK build and the real-browser/Postgres integration runner (5). These supplied execution records were inspected against the actual candidate assertions; they are not fresh review executions.

Directly inspected /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r4-lints.log: workspace all-features/all-targets Clippy and server Clippy complete, ending exit 0. git diff --check 9a0f807cd f20b0970d passes. The fresh focused unit attempt reported by the orchestrator stopped before execution because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise. No fresh browser, Docker/Postgres journey or screenshot execution is claimed. The caller expressly permits supplied evidence plus source inspection under these limits.

The patch adds no wait on PostgreSQL, Scribe, object storage or Vault and no endpoint wait in application completion. No benchmark or broad gate was requested. After the earlier incomplete lifecycle corrections, this candidate closes the remaining original ordering defect without expanding expectations. No retained blocker or remediation task remains.
