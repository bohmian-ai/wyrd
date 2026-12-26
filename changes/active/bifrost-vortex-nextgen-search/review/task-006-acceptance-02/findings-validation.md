# TASK-006 independent acceptance validation 02

**ACCEPTANCE_READY for cases 1–4 only.** All three prior evidence gaps in this scope are closed. No new finding or contract decision remains.

## Subject and correspondence

Reviewed searc WORKING_TREE at `a90a6e71888a05543da10dd83d91fe22a952835d` under [approved revision 4](../../spec.md). Verified SHA-256 identities below. The untracked manifest hashes C-sorted repository-relative sha256sum records excluding only this review directory.

```text
c276404e07c6423b99259da6f8eb9422b4cedbaf26072a1b76d1ec1ee4c79941  git diff --binary HEAD
e37a017cafa9a899d8fa1ca29395369c26313178e72d68d53c06a6efb16fd162  untracked manifest
696ae0c62dd6db01aa3aca8f120ff6f8781ff0fb90b4dd6b2ac2a55f3902ff76  tasks/TASK-006-file-indexes.md
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
3e1db2c93b756d6a36b90e42cadc4e262a279ae6d2108149b8700f028d1adc2a  plan.md
```

Compared the preserved packet in `/tmp/wyrd-006-acceptance.npEC6Bs0` with the [revised task](../../tasks/TASK-006-file-indexes.md) and plan. Prior task and plan hashes match the [first verdict](../task-006-acceptance-01/verdict.md). The plan updates sequencing and pins. The spec, design pins and Rust baseline are unchanged. The cumulative tracked diff and untracked overlay contain packet Markdown only. Rechecked the prior [behavior](../task-006-acceptance-01/task-review-behavior.md), [domain](../task-006-acceptance-01/task-review-domain.md) and [validation](../task-006-acceptance-01/findings-validation.md) evidence against the owners below. These corrections use the same persistence, visibility and grant boundaries. No additional specialist boundary emerged.

## Closure and proof

Paths start at `crates/vala/vala-bifrost-redux/src`. PASS assesses the proposed observations under [implementation readiness](../../../../spec-driven-development.md#implementation-readiness), [file-local design](../../design/notes.md#file-local-indexes-e3-a3-and-t1) and [Bifrost write editions](../../../../../architecture/bifrost-design.md#vortex-write-editions).

- **Case 1 · PASS · FIND-006-1 closed** (lines 81–95, REQ-002/003/009/013/016). Final log and custom rows bind through vortex/text/mod.rs:147–204. Compare detached bytes with independent labels and E1 exact truth, positions and source offsets across row and block boundaries. The ID count and matching phrase now exclude body decodes, the phrase requires real position reads and the identical forced scan must decode bodies. This exposes a reader that checks every hit against originals. Intact incompatible postings omit a known match, so trusting the negative or returning an error fails exact recovery and coordinate parity. Keep the independent controls in text/acceptance.rs:27–60,108–138.
- **Case 2 · PASS · FIND-006-2 closed** (lines 97–107, REQ-005/009/012/016). The old mutation at text/index.rs:356 reaches in-memory checks in indexed.rs:30–65. The new mutation targets a consumed position in readable bytes of the positive phrase. A bounds-only reader cannot pass by detecting only the separate damaged range. Both errors require release and exclude fallback and partial or empty success. Actual length and frequency reads, changed supplied rarity, unrounded exact parity and unscored filters retain the controls in acceptance.rs:312 onward. Scratch and finalization refusal precede emission. Long-input and dense-list interruption use work.rs:562–690 and REQ-012 limits through exit, with release and successful reuse.
- **Case 3 · PASS carried forward** (lines 109–113, REQ-016/019/022). The scenario and producers are unchanged. tables/traces/projection.rs:97–119,360,664 projects 16-byte owners into spans.rs:71,166. Two hours and last-byte differences require full equality against exact row coordinates. Retain case 4’s real key and range observations and the plan’s positive control for zero metadata body decodes. Bloom pruning cannot establish equality. Absent coverage takes the exact path and damaged required ranges fail.
- **Case 4 · PASS · FIND-006-3 closed** (lines 114–127, REQ-012/016/019/022). tables/traces/input.rs:138–155,210 and projection.rs:607,648 preserve repeated link targets separately from owners and nullable conversation IDs in spans.rs:43,71,88,109. Resolving only the witness file misses the second-hour U sibling. Deriving owners before applying visibility admits the visible W sibling. The exact visible walk over both reopened hours catches both errors, duplicate output and indirect V expansion. Separate midnight conversation equality covers retries and missing IDs. Refusal and cancellation precede growth and require release without partial success.

## Verification limits

The [component lane](../../plan.md#component-lane) requires real inputs, positive probes and grant release on every exit. TASK-001 supplies in-memory controls. TASK-008 integrates file layouts, TASK-009 consumes postings in Oracle and TASK-011 binds retrieval. No registration, catalog read or integration proof is authorized here. All four detached operations are new at this HEAD under [executable acceptance](../../../../spec-driven-development.md#executable-acceptance). TDD is `NOT_APPLICABLE`. No implementation or baseline tests were submitted. No runtime tests or benchmarks ran. Named checks and actual probe results remain due at implementation.
