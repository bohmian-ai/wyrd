# TASK-008 r3 findings validation

Recommended verdict: FIX_REQUIRED.

## Subject and focused coverage

Candidate: 9a0f807cd1fcfbf22dc6e32ddf69207312c4468e.
Prior candidate: ad9094f56ea2cfffb0b811024c3d7fbbd5580b16.
Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
Approved contract: changes/active/wyrd-ui-refresh/spec.md revision 4.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Prior validated records: review/TASK-008-r2/.
Remediation: review/TASK-008-r2/TASK-008-R2-xhr-onload-reuse.md.

Applied the maintainer-worktree revised task-review skill. Read the repository rules, TypeScript SDK directory rules, spec-driven workflow, maintainer style, testing guidance and Browser RUM architecture. Review covers only FIND-TASK-008-2, the TASK-008 remediation hunks and affected XHR resource collection. The navigation is browser.ts initBrowserRum/install, its per-send listener closures and settle/record consumer, browser-rum.test.ts reuse case, and ui-rum.integration.test.ts real-browser relay reuse case. No broader discovery was restarted.

## Closure and affected regression analysis

The original onload-reuse reproducer is corrected. At browser.ts:725–729 an earlier request's trailing loadend cannot consume the newly sent asynchronous request's hook while it is OPENED, HEADERS_RECEIVED or LOADING. The open hook at :697–704 still settles and retires the prior request before native open replaces its status. If a nested request completes synchronously before the earlier loadend, its own completion retires its hook; the earlier loadend has no remaining hook to consume. Repeated opens and reopen-before-send retain the existing retirement mechanism.

The browser-rum.test.ts reuse case now dispatches load/error/abort before loadend. Its new assertions require no /api/eight resource after /api/seven's trailing loadend, then exactly one result for each with statuses 200 and 201. The real browser relay journey adds /api/five to /api/six reuse from onload and asserts exactly one successful resource for each plus the held/delivered event counts. These assertions address the r2 reproducer through both existing test tiers.

The DONE guard is valid for an unmodified request's own success, network-error, abort and timeout loadend. The WHATWG XMLHttpRequest Standard, response end-of-body and request-error steps, enters DONE before dispatching the terminal event and loadend. Abort resets to UNSENT after its request-error event dispatch returns. Thus ordinary abort is not lost merely because abort eventually resets readyState. Error and timeout retain the existing status-zero error projection. Reuse from load/error/timeout or loadend is protected against the old loadend consuming the next request. However, DONE alone does not establish which terminal event the earlier request is dispatching, and the abort flag still depends on application listener order. The remaining concrete case is retained below.

No changes to settle's URL, method, duration or captured trace association were made. The task records passing trace-propagation and stopped-collection cases. FIND-TASK-008-1 and FIND-TASK-008-3 through FIND-TASK-008-8 remain closed: their delivery, source-map CPU/storage, query, Python-contract and Rust-documentation owners are unchanged by this diff. Prior source-backed acceptance evidence remains applicable to those requirements and to the unchanged tenant/Service attribution, deduplication, sampling/vitals, authorization, retention and accounting paths. No affected dependency or authority change justifies reopening them.

## Retained finding

### FIND-TASK-008-2 — INCORRECT — Reuse from an earlier application abort handler records the aborted request as an error

Disposition: CONFIRMED, independently checked by a separate focused source validator. This is an incomplete correction of the existing per-request XHR lifecycle finding. No new finding ID or product requirement is introduced.

Authority: approved REQ-027 XHR collection, REQ-028 retained measured resource fields and performance exploration, original S02a, and the accepted FIND-2 correction requiring one accurate resource per reused request. The requested r3 scope explicitly includes abort and reentrant reuse order.

Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts:697–698, :714–721 and :738–743. The abort flag is set only by onAbort, but open can invoke finish before that listener executes. The current focused tests cover an ordinary abort followed by later reuse, not reuse from an application abort handler registered before send.

Starting conditions and trigger: an application installs an onabort handler on a reusable XMLHttpRequest before sending its first request. That handler calls open/send on the same object to start the next request. The application aborts the first in-flight request. This is ordinary callback-based supported XHR use; it needs no synthetic event or unusual input.

Expected: the first request produces exactly one aborted resource, and the second remains pending until its own completion, then produces exactly one resource with its own correct outcome and measured fields.

Actual: native abort enters DONE with status zero and dispatches abort. The application's earlier handler runs before the SDK listener added during send. Its call to patched open invokes the old listening closure. Because readyState is DONE, :739 leaves aborted false. finish retires the old listeners and :720 classifies the request as error. The removed old SDK abort listener never corrects that captured flag. The new DONE guard protects the second request from the old loadend, but it cannot correct the already queued first resource. A successful replacement request can therefore appear beside a falsely reported network error for the intentionally cancelled request.

Evidence: exact candidate source, the native request-error/abort event sequence and standard listener registration order establish the path. A separate fresh focused validation independently traced the same application-handler-before-SDK-listener sequence, retirement and incorrect outcome. No real-browser execution of this additional case is claimed. Existing passing unit and journey assertions do not exercise that order and therefore do not refute it.

Consequence: intentional cancellation followed by immediate reuse is reported as a network error in the resource timeline/performance data. This violates the already accepted accurate aborted outcome, rather than merely omitting optional instrumentation detail.

Smallest bounded correction: complete terminal-event ownership in the existing browser.ts XHR instrumentation so application-handler registration order cannot erase or transfer a request's aborted outcome. Reuse the existing request/listener owner. Preserve application handlers, one accurate resource per request, the corrected onload/loadend reuse, ordinary abort/success, mid-flight reopen, trace association, stop/start/clear and nonblocking network completion. No framework, queue, cache, backend change or expanded telemetry contract is required.

Observable closure: extend the existing focused unit with an application abort handler installed before send that reopens/sends request two. After aborting request one, assert exactly one aborted result for request one and no result for request two. Complete request two successfully and assert exactly one correct successful result with its distinct status. Preserve the existing onload, onloadend, ordinary abort and mid-flight reopen assertions. Exercise that same ordinary handler ordering in the existing real-browser authenticated-relay journey; retain exact resource/outcome counts and stopped-collection assertions. Group equivalent callback-order cases rather than adding exhaustive scaffolding. Use the existing focused browser unit selector and UI RUM integration runner documented in the task, followed by affected TypeScript checks and ui:check. This correction and closure scope is recorded here because the caller restricts this review to the two named reports.

## Evidence and limits

The task's r2 remediation evidence records passing affected checks: fmt, ts:format, ts:lints, ts:typecheck, ts:test:unit (114), ui:check (161), browser-rum.test.ts (15), and the rebuilt real-browser/Postgres UI RUM integration suite (5). It also records that the added onload unit and journey fail against the prior SDK and pass with the correction. These are supplied execution results inspected against the actual assertions, not fresh review executions.

The orchestrator's fresh focused unit attempt stopped before execution because mise could not create its trusted-config symlink beneath read-only /home/thorrester/.local/state/mise. No fresh Docker/Postgres/browser execution is claimed. The caller authorizes relying on supplied evidence and source under this limit. The external review-TASK-008-r3-lints.log was directly inspected: workspace all-features/all-targets clippy and server clippy completed, ending exit 0. The orchestrator reports git diff --check ad9094f56 9a0f807cd passed and prior-candidate ancestry is intact.

Only FIND-TASK-008-2 remains blocking. This is the second unsuccessful remediation review: the remaining issue is an incomplete original lifecycle fix, not a fix-induced new owner failure or expanding expectation. The next scope remains the existing per-request terminal outcome/ownership boundary and its focused proof. No additional broad discovery is warranted.
