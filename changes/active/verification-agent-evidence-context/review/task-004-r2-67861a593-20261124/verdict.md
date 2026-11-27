# TASK-004-R2 review

**Behavioral verdict: FIX_REQUIRED.** The original partial-table defect is fixed
and all SDKs use the shared operation. Four validated blockers remain: delivery
material is encoded before admission, expensive preparation stays on async
workers, explicit schema conversion can silently truncate scientific values,
and the cancellation fence lacks executable proof.

**TDD: VIOLATED**, separately recorded for the dtype corrections and queue
frame_leading/send_leading work, in addition to prior recorded violations.
Acceptance does not require manufacturing historical RED.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `fc92e09b240376abe909276141663b95d487f7b2`.
- Candidate: `67861a593376a481ff10e64ac16a2ce9000ebdee`.
- Review diff: `git diff fc92e09b2 67861a593`; seven commits, 22 files,
  +1318/-701. Base is an ancestor; no patch correspondence is needed.
- Original cumulative base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Approved working spec revision 11, REQ-006/009; spec blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Approved finalized shared table design blob
  `0044eb6754a7dceb7b3f543c56bc28cde011154b`.
- Reviewed R2 task, including uncommitted implementation evidence, blob
  `ffdb6267fe8d59088c69b3f49faf0d61322dda15`:
  [TASK-004-R2](../task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md).
- Context: original [TASK-004](../../tasks/TASK-004-experiment-recording-sdks.md),
  [prior verdict](../task-004-r1-fc92e09b2-20261124/verdict.md), and its
  source-backed findings/closure evidence.
- Governing authority: root and SDK AGENTS, spec-driven development, maintainer
  and Rust guides, TESTING, Experiment/client-model sections of wyrd-design,
  and Bifrost declared-type, ingestion and native-output sections.

Source and HEAD remained pinned. Existing dirty architecture/packet files were
preserved and excluded from the production diff. The working spec, design and
task evidence were explicitly identified rather than represented as committed
candidate artifacts.

## Independent assignments

The fresh remediation validator `r2_closure_validator` owns prior closure,
ExperimentRun lifecycle, requirement/proof coverage and independent validation
of specialist proposals. Its [findings-validation.md](findings-validation.md)
is the authoritative reconciled findings record and coverage matrix.

Material R2 changes required two focused discovery specialists:

- `r2_owner_review`: canonical queue/Bifrost subdivision, admission, retry,
  failure and cancellation; [owner report](task-review-owners.md).
- `r2_sdk_review`: all SDK boundaries, dtype extraction/consumers, public
  projection and mandatory semantic deletion sweep;
  [SDK report](task-review-sdks.md).

The SDK specialist separately validated and reproduced the validator-discovered
cast regression. The owner specialist separately confirmed the validator's
cancellation evidence gap. The validator independently checked both owner
findings. No reviewer validated its own new finding. Root orchestrated checks,
authored this verdict and the remediation task, and did not act as a reviewer.

Additional SQL, security, server recovery and platform specialists were omitted:
the changes add no durable schema, permission decision, server topology or
platform branch. The selected reviewers cover changed shared-state and
cross-language boundaries; unaffected original evidence carries forward narrowly.
CodeGraph preceded source tracing. All selected reports are present.

## Reconciled acceptance

| Requirement/scenario | Result and evidence |
|---|---|
| R2 item 1; REQ-006/009; FIND-TASK-004-3 | PASS for explicit partial failures. One shared TableCall retains acceptance across source batches and frames. All three SDK publication journeys assert accepted-prefix readback exactly once, refused finished completion and recoverable first refusal. Original FIND-TASK-004-3 is closed. Interruption proof remains separately unresolved under FIND-TASK-004-11. |
| R2 item 2; equivalent supported inputs | Shared path/chunk/null/empty/framework and binding totals PASS. Explicit Python schema conversion REGRESSION: `1.5` under int64 schema persists as `1` and the Run finishes. FIND-TASK-004-10. |
| R2 item 3; authoritative owners and constraints | Canonical routing, subdivision reuse, sealed retry identity, unchanged write_batch and dtype extraction PASS. Preallocation admission and existing blocking-work requirements FAIL under FIND-TASK-004-8/9. Queue green tests do not establish those omitted properties. |
| R2 item 4; mandatory stale-logic sweep | PASS structurally: TS outer delivery loop/collected decoder, Python local dispatch/casting/coalescing, experiment 2 MiB splitter and duplicate interface normalization are removed. Shared methods and necessary IPC/schema helpers have live owners/callers. This does not waive defects inside the new shared owner. |
| Original findings 1,2,4,5,6,7 and unaffected TASK-004 promises | Prior source-backed closures carry forward; changed TableData/schema paths were inspected. No basis to reopen unrelated downloader, mappings, plot files, hardware or repeated-end closures. |

Full source locations, assertions, executions, validation decisions and stable
finding records are in findings-validation.md; this table does not redefine the
approved task or add obligations.

## Verification and limits

Fresh review execution at the pinned source:

- Existing Rust publication and portable journeys: 2/2 passed; nextest
  `f1088da9-9c22-486a-97e5-984a09820f20`.
- Existing Python publication and portable journeys: 2 passed in 11.40s.
- Existing TS publication and portable journeys: 2 passed, 8 unselected;
  9.41s total. These use existing installed native artifacts, not a fresh
  review rebuild; candidate-bound implementation evidence supplements them.
- Exact queue oversize/order, admission-overlap and retry selectors: 3/3
  passed; nextest `6bea6d72-4644-4d77-adf9-474fd7eadd67`.
- Exact shared writer shutdown/admitted-direct-write selector: 1/1 passed;
  nextest `81ffee1f-1966-4f1b-a548-e5b1f5d1e6c9`.
- Moved dtype selector: 7/7 passed; nextest
  `72527deb-5a90-471e-8ee2-a0eccc238fb8`.
- A separate real Python SDK/server reproduction persisted the truncated value
  and finished successfully; exact runner/script are in task-review-sdks.md.
- `git diff --check fc92e09b2 67861a593` passed.

The R2 evidence supplies additional library/interface/DataCard, format, lint,
type, dependency, declaration, wheel and package checks. Review inspected that
evidence and the actual assertions; it did not rerun every gate or broad suite.
No runtime mid-call cancellation proof or memory/scheduling measurement exists.
Structural source evidence establishes the admission and blocking-work violations;
the cancellation finding asserts inadequate proof, not a demonstrated code defect.
Execution coverage is Linux x86_64 only. No benchmark or synthetic load was run.

The approved interfaces → wyrd-types extraction necessarily reaches Arrow through
the existing Skald → interfaces edge. The exact allowlist update reflects that
approved dependency direction; no separate forbidden-tier defect was validated.
The larger dependency footprint remains disclosed, not new remediation scope.

## Convergence and handoff

This is the second unsuccessful full TASK-004 remediation round. R1 incompletely
fixed original partial-failure accounting; R2 closes it and implements the
maintainer's broader approved owner consolidation/deletion. Remaining findings
are incomplete R2 admission/scheduling constraints, a fix-induced schema regression
and an interruption evidence gap. They are not an expansion of product behavior
or grounds to restart the SDK design.

Retained blockers: **FIND-TASK-004-8, 9, 10, 11**. One cohesive correction:
[TASK-004-R3-complete-shared-table-preparation.md](TASK-004-R3-complete-shared-table-preparation.md).
An independent SDK reviewer performed its comprehension pass; broad casting
wording was narrowed to preserving existing conversion/refusal semantics.

Review does not implement, commit, merge, push, deploy or automatically launch
another review.
