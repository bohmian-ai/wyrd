# TASK-008 r2 findings validation

Verdict recommendation: FIX_REQUIRED.

## Subject and scope

Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
Prior candidate: fbd2d725663449ade9a33256917d9b1b27e1b25c.
Candidate: ad9094f56ea2cfffb0b811024c3d7fbbd5580b16.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Approved authority: spec.md revision 4.

This is focused remediation review of FIND-TASK-008-1 through FIND-TASK-008-8 and the affected paths in git diff fbd2d7256 ad9094f56. TASK-007 integration hunks are excluded. Reviewed the original task, r1 verdict, validated findings, remediation task, current task evidence and the binding 2026-11-26 TASK-008 r1 dispositions in the CURRENT maintainer-worktree implementation-plan.md. Those dispositions govern the narrowed offload, lifecycle and Python corrections.

Applied the maintainer-worktree revised wyrd-task-review skill; applicable root, Python, TypeScript and documentation rules; approved REQ-027–030 and assigned scenario references; maintainer style and relevant Rust/error guidance; Browser RUM architecture, Bifrost attribution and security authority; testing/workflow references and wyrd-ui guidance. CodeGraph preceded source tracing. No discovery restart, historical RED gate, benchmark, extra durable state or coordination requirement was introduced.

## Closed prior findings

### FIND-TASK-008-1 — CLOSED

The existing delivery owner, browser.ts:516–519, now checks started state before obtaining a batch or sending it. Timer, flush and page lifecycle paths converge here. Stopping clears the timer; later scheduling remains state-guarded; start schedules retained queue/retry state and clear drops it. An already dispatched network request is outside this finding.

browser-rum.test.ts:202–227 asserts hidden visibilitychange and pagehide transmit nothing while stopped, retained view/action delivery once after restart, and clear preventing later delivery. ui-rum.integration.test.ts:612–660 drives real XHR and the actual customer relay, asserting stopped state with six held events and zero delivered, then six delivered once on resume and the cleared action absent. Recorded browser/unit execution supports closure under REQ-027/S02b.

### FIND-TASK-008-3 — CLOSED

service.rs:1148–1160 treats only typed StorageError::ObjectNotFound as an unavailable artifact and preserves other storage failures. error_detail retains the original event and still hides frames from event-only readers. No source copy or persistent resolution cache was added.

The Rust SDK journey an_expired_map_object_leaves_the_error_readable, rum.rs:708–812, first establishes resolved mapping, removes the actual private object while its index stays listed, and reads the retained error through both source and event-only clients. It asserts unavailable status, no frames, preserved original stack and no source text. Replacing the map directory with a file separately asserts the storage outage remains 503. This is the missing-artifact proof required by REQ-028/029/S05a; the recorded Rust journey execution passes.

### FIND-TASK-008-4 — CLOSED under the binding narrowing

source_map.rs:16–41 owns a fixed two-permit process semaphore and spawn_blocking offload. Both upload validation at service.rs:537 and read-time decoding/lookup at service.rs:1164 use it. The permit is held by the blocking closure until work ends, including if its awaiting request is cancelled. No application queue, cache or coordination protocol was added.

map_work_runs_off_the_worker_and_stays_bounded at source_map.rs:298–334 holds two operations, observes the third waiting, checks distinct worker thread identities and a peak of two, then verifies released permits. Recorded focused RUM units and late/mismatched/debug-ID/expiry plus CLI journeys pass. This closes the approved bounded-background execution promise without imposing extra machinery.

### FIND-TASK-008-5 — CLOSED under the binding narrowing

The supported owner is deployment bucket lifecycle, rather than the existing multipart/idempotency sweeper. browser-rum.md:77–90 identifies the private object layout and gives age-based S3, GCS and Azure rules scoped to the tenant's rum prefix, warning against matching the shared tenant prefix. It documents no default expiry and the retained index/usage consequence. The architecture retention bullet names the same owner. Together with FIND-3's actual missing-object journey this meets the binding disposition; no external bucket-lifecycle harness is required.

### FIND-TASK-008-6 — CLOSED

ui-rum.integration.test.ts:227–266 reuses the existing bifrostReadDecisionCount test probe. The probe reaches WyrdTestServer::bifrost_read_decision_count_for_tenant at server.rs:2506, waits for staged audit retention and counts retained bifrost.query.read_decision records; it does not infer execution from HTTP calls or generated SQL strings. Before/after assertions cover empty tenant 0, sessions/errors 1 each, session/error drawers 2, performance 3, performance plus detail 4, and closing drawers back to 1 or 3. Adding a server query changes this count. Existing application/time predicates, tenant-bound execution and independent reads remain unchanged. Recorded real production-BFF browser execution passes.

### FIND-TASK-008-7 — CLOSED under the binding narrowing

The authored Python rum stub defines fixed batch, range, identity, session/error/performance result TypedDicts and all six kind-tagged event variants. Required artifact release is required; nullable and optional fields retain explicit types. Broad Mapping/Any alternatives were removed. Runtime behavior is still owned by the existing native/shared client.

tests/typecheck/rum_contracts.py exercises valid inputs and typed reads, with assert_type for events, mapping status, nullable frames/original location, vital units and nullable p75. Invalid examples pin missing release, unknown event kind, unknown outcome and unsafe nullable-frame indexing. The existing py:typecheck lane includes tests; pyproject.toml makes unused ty suppressions errors, so those expected rejections cannot silently disappear. Recorded py:typecheck and affected lint/journey results pass. No new fixture framework was added.

### FIND-TASK-008-8 — CLOSED

Inspected the changed fallible non-test items in shared-client rum.rs, spec rum.rs, server RUM routes/service and source_map.rs. The formerly missing # Errors sections are present and describe validation, permission, storage/query availability, encoding or internal failure as appropriate. The new offload helper also documents its failure. No runtime rewrite or repository-wide checker was added. Recorded format checks pass and the supplied lint log ends exit 0.

## Retained finding

### FIND-TASK-008-2 — INCORRECT — XHR reuse from onload records the next request before completion

Disposition: CONFIRMED as an incomplete correction of the existing XHR lifecycle finding, with separate focused source and executable validation. No new finding ID or product obligation is introduced.

Authority: REQ-027 XHR collection, REQ-028 accurate resource/performance exploration, original S02a and the accepted FIND-2 correction requiring one accurate resource per reused request.

Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts:696–738, especially open settlement at 697, onLoadEnd at 716–720 and new listener installation at 733–737. Coverage gap: browser-rum.test.ts:246 models completion without a load event; ui-rum.integration.test.ts:620 resumes from onloadend.

Starting conditions and trigger: an application attaches an onload handler to a reusable XMLHttpRequest. On successful completion of its first request, that handler calls open/send for the second request on the same object. This is ordinary supported callback-based XHR use.

Expected: each actual request produces exactly one resource with its own final outcome/status/timing and correlation. The second request must remain pending until its own completion or interruption.

Actual: the patched open first settles and retires the old instrumentation while readyState is DONE. The second send then installs a fresh loadend listener. The first completion subsequently dispatches its loadend event, which invokes that new listener. It records and retires the second request while it is still OPENED with status zero; its later successful completion is no longer observed. This falsely reports a network error and wrong duration/status in the explorer.

Evidence: independent focused validation extracted the exact candidate XHR patch, transpiled it in memory and exercised standard EventTarget dispatch with the browser completion sequence DONE, load, loadend. An application load handler reopened /one as /two. After /one completed with 200 the captured results were /one ok, status 200, readyState 4, followed by /two error, readyState 1. Completing /two with 201 left those results unchanged. The browser completion order was separately checked against the WHATWG response-end-of-body steps and Chromium completion dispatch. This is a source-extracted in-process reproduction, not a real-browser run. A real Chromium attempt was blocked by EPERM in crashpad startup.

The remediation fixes listener accumulation and the reported reopen-from-onloadend ordering, but those assertions do not test reuse from the earlier load callback. The second request now loses its own settlement hook. This is an incomplete fix within the original finding's supported XHR-reuse scope, rather than a demand for broader telemetry machinery.

Smallest correction: keep per-request settlement associated with its actual completion across reentrant application callbacks in the existing XHR instrumentation owner. Prevent an earlier request's trailing completion event from consuming the next request's hook. Preserve application listeners, ordinary reuse, abort-then-success, mid-flight reopen, onloadend reopen, trace propagation and stopped collection. No generic instrumentation framework is required.

Observable closure: a focused unit and the existing real-browser relay journey reuse the same XHR from onload, with distinct successful statuses and a delayed second response. The second resource is absent before its completion and appears once afterwards with its own URL/status/outcome/trace. Retain the existing abort, mid-flight and onloadend coverage. Correction belongs to browser.ts and its existing unit/browser consumers only.

## Evidence, carry-forward coverage and limits

The task's r1 remediation evidence records passing Rust RUM units (5), Rust RUM/CLI journeys (8 plus 1), Python journeys (2), TypeScript journeys (2), real-browser integration cases (5), typechecks and affected static checks. Inspected their changed assertions and actual consumer boundaries. These supplied results support the seven closures; they do not refute the untested onload-reuse case.

Unchanged r1 acceptance evidence remains valid for exact application/Service attribution, tenant/scope refusal without mutation, retry/replay and stored-once events; bounded batching and vital semantics; allowed backend trace correlation and third-party omission; shared charts and platform exclusion; generic event expiry/no default; source and event-reader separation; UI setup/presentation; and Scribe/meter accounting. Their owners and relevant dependencies were not changed by this remediation. No new source-backed issue warrants reopening those areas.

The orchestrator attempted focused browser units and py:typecheck through mise; both stopped before test execution because the trusted-config symlink could not be written under read-only mise state. Full SDK/browser journeys and screenshot rendering were not independently rerun. User-authorized source inspection plus supplied evidence was used; these environment limits are not product findings. The supplied review-TASK-008-r2-lints.log was inspected and ends exit 0; git diff --check passed. No benchmark, broad aggregate, source/test edit, commit, push or Git identity change was performed.

Only FIND-TASK-008-2 remains blocking. This is the first remediation review after r1, so no two-unsuccessful-round convergence escalation applies. The next scope is the single XHR callback ownership boundary above.
