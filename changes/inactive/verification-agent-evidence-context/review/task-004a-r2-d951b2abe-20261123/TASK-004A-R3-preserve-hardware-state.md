---
id: TASK-004A-R3
kind: remediation
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
original_task: TASK-004
correction_task: TASK-004A
review_base: cebcf868973965e9d22880b7dfc973dd32711fcb
review_candidate: d951b2abe590bd1cb81a956d6ac4d2b21c669fe3
findings: [FIND-TASK-004A-4]
---

# Preserve hardware metadata through bounded queue pressure

A scientist enabling hardware recording must be able to inspect that state and
its limitations after ordinary recording pressure subsides. The shared sampler
currently forgets whether the writer accepted a state update. A temporarily full
queue can leave a finished Run reporting hardware disabled despite retained
hardware measurements, or omit an actual discovered limitation.

Approved revision 11 leaves this task's revision 10 REQ-008 unchanged. Reuse the
[original task](../../tasks/TASK-004-experiment-recording-sdks.md),
[SDK correction](../../tasks/TASK-004A-standard-sdk-projections.md), and
[validated diagnosis](findings-validation.md#find-task-004a-4--confirmed-incorrect-hardware-state-can-be-lost-under-queue-pressure).
Review the cumulative immutable source with `git diff cebcf8689 d951b2abe`.
Prior R2 base is `19995d10769fa08b1fda4aa027dfb5156f5877e0`.

## Diagnosed gap and correction boundary

FIND-TASK-004A-4 violates REQ-008's inspectable enabled state and exposed
limitations, also required by architecture/wyrd-design.md's Experiment section.
Sampler::run sends its initial enabled state once. Later/final samples send state
only on discovering a new limitation; limitations are deduplicated locally before
writer admission. Writer::queue_hardware catches capacity rejection without
reporting acceptance. A normal synchronous metric burst filling the bounded queue,
with recording acknowledgement temporarily delayed, can therefore discard the
only state update. Later healthy samples and ordinary end do not repair it.
The server reads state from the recorded Run revision, not hardware sample rows.
Exact locations and source-backed evidence are retained once in findings-validation.md.

Correct the existing shared Sampler/Writer admission boundary in
`crates/shared/wyrd-client/src/experiments/{hardware,mod}.rs`. Keep metadata pending
until local acceptance and retry when room becomes available, including completion
when necessary. Preserve a bounded queue, nonfatal optional sampling, explicit
user recording/delivery errors, stop-before-drain ordering and honest terminal
completeness. All three SDKs must continue consuming this shared owner.

This is a metadata-retention correction, not a promise to retain every optional
sample under pressure. Reuse existing writer/sampler and mock-transport seams.
Do not add SDK retry controllers, an unbounded queue, another sampler, schema or
endpoint, synthetic host load, or unrelated publication/lifecycle changes. Helpers,
signatures, control flow and fixtures remain implementer-owned.

## Observable closure

1. **Initial enabled state recovers** (FIND-TASK-004A-4, REQ-008). Deterministically
   fill the actual bounded writer while its request acknowledgement is delayed;
   arrange initial sampler state admission during that pressure. Free capacity
   and permit later/final sampling without any newly discovered limitation.
   Assert the subsequent accepted/delivered recording includes enabled metadata,
   original user records survive, and the bound is respected.
2. **A discovered limitation recovers** (same finding/requirement). Refuse a newly
   discovered limitation state under the same pressure, then recover without a
   different limitation appearing. Assert the original limitation survives in
   delivered state. Exercise completion with pending metadata so end cannot
   silently discard it. Preserve nonfatal sampling and explicit tracking failures.
3. **The scientist reads the recovered state** (same finding, existing TASK-004
   scenario 5 and REQ-008/009). Extend the existing focused Rust SDK journey to
   establish recovered metadata through the real SDK/server/Postgres/Bifrost
   read path. Use deterministic local dependency controls for pressure and the
   narrow owner-level test for unavailable-measurement generation; no real host
   failure, production test hook or load generation is required. Confirm readable
   enabled state and truthful terminal recording after recovery. Retain existing
   ordinary hardware observation and public limitation-projection assertions.

Use existing inline `experiments::hardware::tests` / `experiments::tests` for the
queue/state seam, with the real recording transport boundary where appropriate:

```bash
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(/experiments/)'
```

The journey owner is `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs`.
Use its existing `test:rust-sdk:journey` setup and repository Postgres wrapper,
selecting only the affected journey. Confirm actual task/target/test names before
execution, and record an exact nextest selector for each named test. Record a
credible missing-behavior RED before the correction and GREEN afterwards.

Run owning Rust format/lint checks and checks affected by the actual diff. No
broad journey suites, native rebuilds for unchanged bindings, benchmarks, paid
providers or extra platform runs are required for this bounded correction.
Preserve FIND-TASK-004A-1/2/3 closure and historical TDD limitations. Return evidence
for a new immutable candidate; do not commit, push or launch review automatically.
