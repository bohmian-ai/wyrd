# TASK-008 r2 verdict

FIX_REQUIRED

## Immutable subject and scope

- Candidate: ad9094f56ea2cfffb0b811024c3d7fbbd5580b16, detached review checkout.
- Prior candidate: fbd2d725663449ade9a33256917d9b1b27e1b25c.
- Original base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
- Review range: git diff fbd2d7256 ad9094f56, TASK-008 hunks only. Integrated TASK-007 changes are excluded. Ancestry remains intact; no patch-correspondence substitution is needed.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
- Approved contract: changes/active/wyrd-ui-refresh/spec.md revision 4.
- Prior records: review/TASK-008-r1/, including TASK-008-R1-rum-behavior-and-proof.md.

This is a focused remediation review of FIND-TASK-008-1 through FIND-TASK-008-8 and affected paths, not renewed discovery. Binding dispositions are the 2026-11-26 TASK-008 r1 dispositions in the current implementation-plan.md in /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh. In particular, bounded spawn_blocking with a small fixed limit closes FIND-4; bucket lifecycle configuration plus missing-artifact proof can close FIND-5; precise authored TypedDicts checked by py:typecheck close FIND-7. No queue, cache, benchmark, policy service or additional product promise is required.

Applied the maintainer-worktree revised wyrd-task-review skill, repository and relevant nested AGENTS.md, spec-driven development, maintainer style, testing guidance, Browser RUM architecture, Bifrost ownership and security authority. The wyrd-ui conventions and prior no-mock ruling remain applicable; unchanged visual evidence is carried forward.

## Independent coverage

One fresh ponytail-rev checked all eight prior findings, the remediation diff, affected producers/consumers and proof. This assignment covers browser lifecycle, source-map storage and bounded CPU execution, Python projections, Rust documentation and actual query execution evidence. Separate broad domain, invariant, system, repository and maintainer discovery reviews were omitted because no materially new ownership or protocol requires them and the prior validated coverage remains applicable.

The unresolved XHR callback ordering received a separate fresh focused source validation. It confirmed the same incomplete FIND-TASK-008-2 correction using the candidate instrumentation and the browser completion event order. Its result is reconciled in findings-validation.md. No proposed new finding or missing selected review remains. The calling role assembled this verdict from independent validation.

## Reconciled review matrix

| Existing requirements/scenarios | Implementation and assertions/execution evidence | Status |
| --- | --- | --- |
| REQ-028 S01a–b | Unchanged application/credential attribution, ingest claims, receipts and Scribe path. Carry forward r1 real Rust/Python/TypeScript journeys for tenancy, refusal, retry and stored-once evidence; relevant owners are unchanged. | PASS |
| REQ-027 S02a; REQ-028 resource accuracy | browser.ts:696–737 retires per-send listeners and handles onloadend reopen, but onload reopen allows the previous loadend to settle the next request. Existing units and relay case omit that event order. Separate candidate-source reproduction confirms premature error and missing real completion. | FAIL, FIND-TASK-008-2 |
| REQ-027 S02b | browser.ts:516 guards delivery centrally. browser-rum.test.ts:202 checks hidden/pagehide pause, retained queue, restart once and clear; ui-rum.integration.test.ts:612 checks actual relay delivery after restart and no cleared event. Recorded unit/browser executions passed. | PASS, FIND-TASK-008-1 closed |
| REQ-027 S02c; REQ-028 S03a–b | Carry forward unchanged queue/retry/identity/vital, allowed trace propagation, authorized correlation and shared chart proofs from r1. XHR listener changes affect the S02a row above. | PASS |
| REQ-029 S04a–c | source_map.rs:16–41 uses two process-wide permits and spawn_blocking; service.rs:537 and :1164 route upload decode and read resolution through it. Owner test at source_map.rs:298 asserts off-worker execution and peak two. Recorded matching/mismatched/late/debug-ID/CLI journeys remain green. No queue/cache was introduced. | PASS, FIND-TASK-008-4 closed |
| REQ-001/028/029 S05a | service.rs:1148–1160 treats only typed ObjectNotFound as unavailable and preserves other storage failures. Rust rum.rs:708 removes the indexed object's actual storage content and asserts preserved error/original stack, unavailable mapping and no frames for both readers, plus genuine outage 503. browser-rum.md:77–90 identifies deployment lifecycle and tenant rum-only prefixes for S3/GCS/Azure. | PASS, FIND-TASK-008-3 and 5 closed |
| REQ-001/028/029 S05b; maintainer actual-query rule | ui-rum.integration.test.ts:382–480 asserts actual execution deltas through retained READ_DECISION audit probe: empty 0; sessions/errors 1; corresponding drawers 2; performance 3; performance/detail 4; close restores 1 or 3. Production query paths, pruning, SQL aggregation and concurrency are unchanged. Prior presentation/setup proof remains valid. | PASS, FIND-TASK-008-6 closed |
| REQ-001/028/029 S05c | Unchanged Scribe, event deduplication, usage projection and inventory accounting. Carry forward prior accepted exact ObjectContent and composed OtherManaged proof; generic event expiry owner remains unchanged. | PASS |
| REQ-030 Python contracts | Authored rum/__init__.pyi supplies precise fixed DTOs, tagged events, required release and nullable outputs; tests/typecheck/rum_contracts.py checks valid typed use and rejection of missing release, invalid kind/outcome and unchecked nullable frames. py:typecheck includes these tests and rejects unused ignores; successful execution is recorded in remediation evidence. | PASS, FIND-TASK-008-7 closed |
| REQ-030; mandatory Rust error documentation | Changed fallible RUM items in shared client, spec, routes, service and source-map owner have actual # Errors documentation. Recorded formatting passed; supplied r2 workspace/server lint log ends exit 0. | PASS, FIND-TASK-008-8 closed |

## Remaining correction and convergence

FIND-TASK-008-2 is the sole retained blocker, fully recorded in findings-validation.md. It is an incomplete original fix for supported XHR reuse, not an expanded expectation or unrelated defect. Seven findings close under the binding dispositions. This is the first remediation review after r1; the next bounded scope is per-request XHR settlement and its focused proof.

Remediation: TASK-008-R2-xhr-onload-reuse.md in this directory. No spec revision or broader discovery is needed.

## Verification and limits

Inspected assertions and execution records in the task's r1 remediation section: RUM owner units 5 passed, Rust/CLI journeys 8 + 1, Python journeys 2, TypeScript journeys 2 and real UI/browser journeys 5, with recorded static checks including py:typecheck. These are supplied implementation evidence, not fresh suite executions by this review. The external /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r2-lints.log was directly inspected and ends exit 0. git diff --check fbd2d7256 ad9094f56 passed.

Fresh browser unit and py:typecheck attempts stopped before execution because mise could not create its trusted-config symlink under read-only home state. A separate focused validation redirected tool state to /tmp, but Chromium launch failed with crashpad setsockopt EPERM. No full browser, Docker/Postgres journey or screenshot rerun is claimed. The successful focused XHR reproduction transpiled the candidate's extracted instrumentation in memory and used EventTarget with the browser's DONE, load, loadend completion order; this proves the identified listener defect without claiming real-browser journey execution.

The remediation adds only the sanctioned semaphore admission wait before CPU offload. Existing permission/index/Postgres, Scribe and private object waits retain their owners; no new Vault, foreground usage or audit-persistence wait is introduced. No benchmark was requested or run.

Final identity/status checks preserve the candidate. Only r2 review records were written; no source/test modification, commit, push or Git identity change occurred.
