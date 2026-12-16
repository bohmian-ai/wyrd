# TASK-004-R4 review

**Verdict: FIX_REQUIRED.** Retain **FIND-TASK-004-10** for dictionary-source
numeric conversion. The reported List/Struct fractional refusal, exact/null
casts, signed-zero acceptance and accepted-prefix fencing now pass. A dictionary
encoded 1.5 under an explicit plain Int64 schema still records 1 and finishes.

This is the remaining route through the same existing shared cast owner, not
new Dictionary destination support or a request to reopen memory preparation.

**Current R4 TDD: PASS at scenario level**, with the reported unreached Struct
and Python-zero assertions disclosed. Representative scalar-zero and nested-list
RED evidence precedes their corresponding production corrections; every related
assertion need not fail separately. Historical earlier-round TDD violations
remain VIOLATED and are not erased by this result. The incorrect first Python
fixture failure is not counted as behavioral RED.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Base: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`.
- Candidate: `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`.
- Review diff: `git diff 9c2a71e48 f8dc335e9`, two commits, two files,
  +212/-42. Base is an ancestor; no rebase correspondence needed.
- Original cumulative base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Approved working spec revision 11 REQ-006/009, blob
  `c32116cb83a0008711dc545a780f0b9f182dbfdb`.
- Untracked R4 task/evidence blob `5be70360b5ef5141af60f742eb1adbcfaa3b0a89`:
  [TASK-004-R4](../task-004-r3-9c2a71e48-20261124/TASK-004-R4-preserve-nested-schema-casts.md).
- Context: original TASK-004 and the R3 verdict/validated FIND-10; root/Python
  AGENTS, spec-driven workflow, maintainer/Rust guidance, TESTING and the
  governing Experiment/client/Bifrost type and publication sections.

Source and HEAD stayed pinned. Existing dirty architecture/change files and
previous review records were preserved. Untracked task evidence is identified
by content hash rather than represented as committed candidate material.

## Independent review and coverage

Root orchestrated executions and assembled artifacts; it did not discover or
validate its own findings.

- Fresh `r4_closure_review` reviewed closure, changed source/consumer paths,
  assertions, reported risks, applicable repository rules and requirement scope:
  [task-review-closure.md](task-review-closure.md).
- Fresh `r4_validator` independently established assigned requirement/proof
  coverage, traced the remaining route and reconciled the primary's findings:
  [findings-validation.md](findings-validation.md).

Both independently traced the dictionary-source route; the primary authored a
public reproduction and root executed it. No new finding is self-validated.
Additional queue, SQL/security, server-topology or platform specialists were
omitted: this is a two-file cast/test diff with no changed allocation owner,
persisted schema, authorization, transport or deployment boundary. The selected
reviewers cover the affected conversion/SDK/lifecycle seams. CodeGraph preceded
source lookup, and Arrow semantics were checked in the pinned managed fork.

The independent validator's requirement matrix and finding record are canonical.
Summary of existing acceptance:

| Assigned requirement/scenario | Result |
|---|---|
| R4 item 1, FIND-10; REQ-006 nested fractional refusal | PASS for List/Struct examples; FAIL for the disclosed dictionary-source route accepted under an explicit supported plain target. |
| R4 item 2, FIND-10; legitimate conversion preservation | PASS for exact/null nested results and -0.0→integer zero, with shared test and real Python readback. |
| REQ-009 partial-call preservation | PASS: existing extended Python journey checks accepted nested prefix once, refused end and running status. Rust publication journey remains green. |
| Shared owner/deletion | PASS structurally: shared cast_column/truncates holds the policy; no Python/TS validator copy or old top-level-only check remains. This does not excuse the skipped dictionary-source conversion. |
| Other original and R3 closures | Carry prior source-backed evidence forward. No changed queue, budget, runtime, cancellation, downloader, mapping, hardware or plot behavior warrants reopening. |

## Remaining correction

FIND-TASK-004-10 is narrowed to the supported dictionary-source bypass.
`log_table_ipc` selects the explicit plain target before registration, so the
absence of a Dictionary wire type does not exclude this input conversion.
Arrow converts the source; the new checker skips its changed child shape. Public
Run publication and Bifrost readback prove scientific value alteration followed
by successful completion. See the validated record for exact source locations,
authority, expected/actual behavior and correction boundary.

The implementation report accurately disclosed this behavior, but describing it
as out of scope does not remove an existing supported-use preservation promise.
No new public type, blanket lossless-cast guarantee or Arrow-fork modification
is needed to correct it.

Return [TASK-004-R5-preserve-dictionary-source-casts.md](TASK-004-R5-preserve-dictionary-source-casts.md)
for the bounded shared-owner correction, reusing the same cast test and
publication/partial-call cases. Independent task comprehension: PASS. No historical RED repair or production rollback.

## Verification and limits

[Exact fresh commands and observations](execution-evidence.md):

- Shared cast selector PASS 1/1, nextest
  `772b39aa-04f9-44a4-994a-c6b2291495b2`.
- Python publication journey PASS 1 in 11.82 s.
- Rust publication journey PASS 1, nextest
  `f341f979-d691-4f74-a628-ec1fc7b8872f`.
- Public dictionary reproduction: baseline safe PyArrow cast refuses; candidate
  Bifrost readback is value 1 and Run status finished. Defect confirmed.
- Python format check/lint/stub check/typecheck and range diff check PASS.

The implementor's broader experiments-unit, Rust fmt/lints/clippy results are
submitted evidence, not represented as freshly rerun. Python used the existing
implementation-built native wheel; the new list/struct/zero assertions pass
through it. No manifest/generated contract/TS schema API changed, so no new
codegen or TS option is required. No benchmark, broad aggregate, peak-memory
measurement or non-Linux run was performed. No production source was edited.

## Convergence

The prior nested and signed-zero corrections are complete. The surviving
finding is an incomplete source-encoding branch of the same cast owner, not a
fix-induced regression in the cases just repaired and not an expanding review
of unrelated features. Correct that branch and preserve the passing cases;
retain the prior accepted evidence elsewhere. Review does not implement,
commit, push, merge, deploy or restart the memory design.
