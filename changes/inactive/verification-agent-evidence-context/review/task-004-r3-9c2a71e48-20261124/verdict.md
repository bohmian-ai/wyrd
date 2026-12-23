# TASK-004-R3 review

**Verdict: FIX_REQUIRED.** Retain **FIND-TASK-004-10** only. The scalar example
is fixed, but supported nested fractional values still truncate and finish, and
valid negative-zero conversion is newly refused. Complete that correction at
the same shared Rust cast owner.

FIND-8 technically conforms to the proposed dynamic accounting boundary. FIND-9
and FIND-11 close for the assigned table flow. This review does not grant the
accounting-boundary approval still marked proposed in the packet.

**TDD: VIOLATED (partial).** Preserve the disclosed FIND-8 body-sizing,
preparation-order and restoration assertions written after production, plus
historical violations. Later passing/mutation checks do not erase that history.
No manufactured historical RED or unrelated production churn is required.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Candidate: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Direct remediation diff: `git diff 67861a593 9c2a71e48`, three commits,
  ten files, +723/-181. No rebase correspondence is needed.
- Original cumulative base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Reviewed untracked R3 task with evidence, blob
  `18d25a8921bfc17ae8d90da64a016a11d8d85281`:
  [TASK-004-R3](../task-004-r2-67861a593-20261124/TASK-004-R3-complete-shared-table-preparation.md).
- Shared table design blob `fc25f53e3ace0ac6422f95af6c01e731bad0d6de`;
  preparation research/proposal blob `fd2ae5f4a48bc8f6adb78c8b6133bf068c0121b2`.
- Context: original TASK-004, R2 verdict/validated findings and prior closure.
  Governing references: root and SDK AGENTS, spec-driven workflow, maintainer
  and Rust guidance, TESTING, Experiment/client sections of wyrd-design and
  applicable Bifrost ownership/resource/public-ingest sections.

HEAD, production source and identified authority artifacts remained unchanged.
Existing dirty architecture/change files were preserved. Review artifacts are
untracked reports and one remediation task; they are not committed authority.

## Independent assignments

Root orchestrated execution and report/task assembly, without acting as a
reviewer or validating its own findings.

- Fresh `r3_closure_primary`: prior FIND-9/10/11 closure, Run lifecycle, casts,
  SDK projections and remaining rules; [report](task-review-closure.md).
- Fresh `r3_queue_specialist`: materially changed shared queue state,
  preparation/sizing, dynamic accounting, four callers, failure restoration and
  semantic deletion sweep; [report](task-review-queue.md).
- Fresh `r3_validator`: independent requirement/proof coverage, reconciliation
  and finding validation; [findings-validation.md](findings-validation.md).
  Validator-origin cast questions received separate primary source checks and
  public execution before retention; no reviewer self-validated a new finding.

Additional SQL/security/server-recovery/platform specialists were omitted because
this diff changes no persisted schema, authorization path, server topology or
platform conditional. Selected reviewers cover the changed shared-state and SDK
seams. CodeGraph preceded source lookup; Arrow behavior was traced in the actual
pinned managed fork, not the unrelated installed Arrow 58 source.

## Reconciled acceptance

The independent validator's matrix and retained finding are canonical; this
summary carries its disposition without redefining the task.

| Existing item | Result |
|---|---|
| R3 item 1; FIND-8 | Technical PASS against stated retained/scratch boundary: shared prepare_frame, frame admission before preparation, selected nested body measure, capacity charge, saturation/restoration and obsolete-path deletion. Accounting approval remains a separate unresolved record, not a code defect or review-granted exception. |
| R3 item 2; FIND-9 | PASS for the Rust/IPC table flow and sender encoding: blocking-pool pulls/decode/cast/stamp/encode, owned buffer handoff, sequential ACK/reporting. |
| R3 item 3; FIND-10 | FAIL: List/Struct fractional leaves bypass the scalar check; signed-zero totalOrder comparison refuses a valid integer conversion. |
| R3 item 4; FIND-11 | PASS: actual future-drop after an accepted prefix, exact readback, refused finished end and Running status; source plus fresh journey and submitted mutation proof. |
| Original seven findings and unchanged task behavior | Carry prior closures forward narrowly. Fresh three-SDK publication/portable journeys remain green; no basis to reopen unrelated original capabilities. |

The inherited background producer still prepares buffered/queued input on its
async task, and refused queued-Arrow frame admission still settles that batch as
loss. Neither changed from the reviewed baseline; independent reviewers found
no supported-use regression or broader assigned promise that makes either a new
blocker here. Do not report whole-queue CPU isolation or universal restoration.

The task/design still call the accounting boundary proposed. The implementor
reports a later maintainer implementation invocation as agreement. Review does
not invent that conversation or convert implementation into approval: identify
the maintainer's disposition before claiming unconditional FIND-8 acceptance.
No renewed allocator design, larger budget or smaller frame is prescribed.

## Execution and limits

[Fresh exact commands and reproduction observations](execution-evidence.md):

- Queue selector PASS 4/4; writer plus scalar-cast selectors PASS 2/2.
- Rust, Python and TypeScript existing focused journeys PASS 2/2 each.
- Public Python reproductions CONFIRM nested changed values/finished Runs and
  valid signed-zero refusal, despite green existing journey cases.
- Python and TS formatting checks/typechecks PASS; TS lint PASS. TS typecheck
  includes its existing native build dependencies and example typechecks.
- Range and working-tree git diff --check PASS.

The implementor's full queue, Rust fmt/lints/dependency and napi evidence is
recorded separately; root did not rerun every broad lane. Python/TS journeys used
existing native artifacts from implementation; Python's new scalar refusal
cases pass through them, and TS typecheck subsequently rebuilds its native
consumers. No peak-memory/throughput measurement, benchmark or non-Linux proof.
No production edits or test weakening occurred during review.

## Convergence and handoff

This is a focused remediation review, not a restarted full TASK-004 audit.
Original partial-table failure and canonical ownership remain fixed. Three of
the four R3 technical corrections close; the remaining work is one shared cast
owner: an incomplete nested fix plus a fix-induced valid-input regression.
There is no reason to restart queue design or expand the task to all Arrow cast
semantics.

Return [TASK-004-R4-preserve-nested-schema-casts.md](TASK-004-R4-preserve-nested-schema-casts.md)
for the bounded FIND-TASK-004-10 correction using existing tests/journeys.
The independent validator completed the new task comprehension pass: PASS.
The review does not implement, commit, merge, push, deploy or approve the proposed
accounting boundary.
