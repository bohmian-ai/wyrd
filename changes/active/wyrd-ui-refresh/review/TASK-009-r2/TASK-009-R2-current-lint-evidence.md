---
id: TASK-009-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
requirements: [REQ-031]
parent_task: TASK-009
remediates: [FIND-TASK-009-4]
---

# Current lint evidence

## Subject and outcome

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md.
Cumulative base: 64c0668ab3d5f215ec086f8eb940bf74267aafa6.
Reviewed candidate: 5f8170c4dba8e63f3587c77d89b9ef8c6ca9c03d.
Prior candidate: e3fb240b8c18d4b3b57ec0656d9abf701f8060d0.
Remediation implementation: 43f043c8cc3c4392947d2856689ecea7377d7f98.

Establish the mandatory lint result for the expiration fixes. The three original
implementation findings are closed; this task supplies missing current proof.
The canonical finding is FIND-TASK-009-4 in findings-validation.md.

## Diagnosed gap and correction boundary

The original task records passing lints at 766ac1f47, before the remediation
changed eight Rust source/test files. Its added closure evidence records focused
behavioral results but no current lint result. Root AGENTS.md, the revised
implementation-execution verification rules and the first remediation require
applicable format/lint proof; passing behavior tests cannot establish Clippy.

Reuse the existing mise lints task and the existing task acceptance evidence.
Supply an already-executed passing result tied to identical relevant source and
build inputs, or run the lane in a writable authorized build environment. Record
the candidate or input correspondence, exact command and result. The review's
read-only warm-cache lock prevented Clippy from starting; this is an execution
limit, not a source defect or failed lint assertion.

No production change is requested. If the actual lint run finds a violation,
correct it at its existing owner without changing approved behavior, and rerun
the affected proof. Preserve tenant separation, database-owned cutoffs,
destructive-effect fencing, uncertain-outcome recovery and quiet-table cleanup.
Do not add runtime scaffolding, tests, benchmarks or historical RED evidence.

## Observable closure and verification

R2-S01 maps to FIND-TASK-009-4 and the mandatory repository lint gate supporting
REQ-031. With the reviewed expiration source inputs, execute mise run lints with
CARGO_BUILD_JOBS=8 and an authorized writable Cargo target. Both task commands
must finish successfully:

    cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
    cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings

Record exit 0 for the complete lane against the reviewed inputs. Do not describe
the existing cache-permission failure as a product failure or a passing check.
This is static verification; no new behavioral test tier is required.

Carry forward the review-time passing fmt:check, check:tenant-isolation and
check:storage:drift results while their relevant inputs remain unchanged. Carry
forward the supplied focused behavioral, UI, codegen and unaffected dependency
proof under the same rule. If lint corrections change relevant behavior or
inputs, rerun only the focused checks they invalidate. No aggregate gate or full
journey suite is requested for this evidence-only correction.
