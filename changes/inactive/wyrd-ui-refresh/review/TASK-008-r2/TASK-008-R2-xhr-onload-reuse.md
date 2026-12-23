# TASK-008-R2 — Preserve XHR completion when reused from onload

Status: READY

Approved spec revision: 4.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
Prior candidate: fbd2d725663449ade9a33256917d9b1b27e1b25c.
Reviewed candidate: ad9094f56ea2cfffb0b811024c3d7fbbd5580b16.
Finding: FIND-TASK-008-2 only.

## Diagnosed gap

REQ-027 XHR collection and REQ-028 accurate resource exploration, original S02a, require one accurate resource per supported request. The r1 correction handles successive requests and reopen from onloadend, but misses reuse from onload.

At browser.ts:696–737, an application onload callback opens/sends the next request on the same XMLHttpRequest. open settles and removes the first instrumentation listener, and send attaches the second. The first completion subsequently dispatches loadend; the new listener records and retires the second request while it is still OPENED. When that second request actually succeeds, its listener is gone. Independent candidate-source execution records /one as ok/200 and /two as error at readyState 1; actual /two completion at 201 adds nothing.

The unit fake completes with abort/loadend and omits load. The real-browser reuse fixture uses onloadend. Neither asserts this supported event order. This is an incomplete fix of the accepted finding, not a new product requirement.

## Correction boundary

Correct per-request terminal-event ownership in the existing browser.ts XHR instrumentation. A previous request's terminal event must not settle a later request installed by an application callback. Reuse the existing request/listener ownership; preserve application handlers, one resource per request, URL/status/outcome/duration/trace association, and nonblocking network completion.

Preserve already corrected success/abort reuse, mid-flight reopen and onloadend reopen, plus stop/start/clear. Do not introduce an instrumentation framework, queue, cache or durable machinery. Source-map, query, Python and storage owners are outside this correction.

## Observable closure

- FIND-TASK-008-2 / REQ-027/028 / S02a: finish request one successfully and synchronously open/send request two from its application onload callback. After the first request's loadend, request two has no resource result yet. After request two actually completes, exactly one accurate result exists for each request, with the correct URL, outcome/status, measured duration and trace association where configured.
- Extend the focused browser unit case to model load before loadend and exercise this callback ordering. Keep the existing repeated-success, abort/success, mid-flight reopen and onloadend reopen assertions valid.
- Extend the existing real browser → authenticated relay → server journey with the onload reuse case, asserting the same actual request outcomes and no phantom/early event. A disconnected fake alone does not replace this journey.

## Focused verification

Use mise tasks and existing owners: ts:test:unit for browser-rum.test.ts, with an exact focused selector recorded; the ui-rum.integration.test.ts journey via scripts/postgres/with-test-postgres.sh and the existing WYRD_UI_INTEGRATION=1 vitest command; ts:typecheck and affected formatting/lint checks. Run ui:check when its fixture changes. Record exact commands, assertions and results, and setup limits honestly. No historical RED, benchmark, broad gate or repeated unrelated journey aggregate is required.

FIND-TASK-008-1 and 3–8 are closed in r2 and need only affected regression preservation. Return implementation evidence for a focused immutable re-review; this record does not authorize Git publication.
