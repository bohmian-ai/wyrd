# TASK-004 R9/R10 review — FIX_REQUIRED

Behavioral acceptance: **FIX_REQUIRED**. Retain only
**[FIND-TASK-004-29](findings-validation.md#find-task-004-29--incorrect--confirmed)**.
The paired sparse-buffer diagnostic reproduces an unapproved refusal-category
difference. R9's previous defects close, and R10's approved exception decisions
are accepted under revision 15. No further specification approval is needed.

Remediation: **[TASK-004-R11-preserve-utf8-capacity-refusal-order.md](TASK-004-R11-preserve-utf8-capacity-refusal-order.md)**.
Review returns this task to the caller; implementation, merge, push and packet
commits were not initiated.

## Immutable subject

| Repository | R9 range | R10 range |
|---|---|---|
| Wyrd | `52035787219b038aea899e50a580380d25db75a9..d4c7634754ad8850e7798c74f851a38a0a3fd080` | `d4c7634754ad8850e7798c74f851a38a0a3fd080..ff137838838bdc2a80622c41654a5f32ae859d48` |
| Arrow fork | `53ec40ef76b8f674732363ae0c6455c36d2cf3ce..95cf6fc8b5008433fc973e120b235d70b3466fa3` | `95cf6fc8b5008433fc973e120b235d70b3466fa3..ba5f9c27d4dccaf7e8fbcf88f023d06077ce3d9a` |

Wyrd pins Arrow `2cbf7f09cd9702dc5261420d5aa67e202d4031f5`.
The difference from that pin to `ba5f9c2` is solely comparator/corpus code,
so the reference run exercises the production kernels. The local C++ 24.0.0
reference is `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
Candidates, affected working source and approved authority remained unchanged.

## Authority and scope

- [Approved spec revision 15](../../spec.md), REQ-006 and REQ-009, Git blob
  `fb62d3ee64fe40572bd29cb33fcd73fc5cd09389`. The supplied working packet is
  intentionally uncommitted and accepted as review authority.
- [Original task](../../tasks/TASK-004-experiment-recording-sdks.md),
  [R9](../task-004-cpp-cast-audit-a534a77ab-20261124/TASK-004-R9-close-cpp-cast-audit-findings.md),
  [R10](../task-004-r9-full-cast-audit-95cf6fc-20261125/TASK-004-R10-close-full-cast-audit-findings.md),
  and their prior review/audit records.
- Root/nested AGENTS, spec-driven workflow, maintainer/Rust/error guides,
  TESTING, Experiment publication and Bifrost declared-schema/tracking owners.

This is bounded remediation review: prior finding closure and R9/R10 affected
paths, consumers, assertion strength and exceptions. It does not restart the
operation-wide audit, expand Bifrost types or change approved product scope.
Direct remediation diffs and cumulative source were available to all reviewers.

## Independent assignments and coverage

- **Locke, primary behavior review:** requirements, prior closure, Wyrd
  integration, manifest coherence, SDK consumers/journeys, repository rules and
  unchanged publication/failure boundaries. [Report](task-review-behavior.md).
- **Turing, scalar/temporal specialist:** decimal safety/arithmetic, numeric
  bounds, parsing, local-time formatting, allocation behavior, relevant
  exceptions and legacy compatibility. [Report](task-review-scalar.md).
- **Carver, recursive/comparator specialist:** field context, extension
  registration, containers, dictionaries, nullability, capacity/error ordering
  and comparison exactness. [Report](task-review-recursive.md).
- **Arendt, fresh independent validator:** all selected reports, every proposed
  finding, coverage/proof reconciliation and applicability of specialists.
  [Validation](findings-validation.md).

These specialists cover the two materially different kernel boundaries. No
separate SQL/security/deployment/lifecycle reviewer was selected because the
diff adds no such owner or contract; affected delivery and failure consumers
remain primary-owned. No selected reviewer/report is missing. The orchestrator
ran requested commands and packaged results, without discovering or validating
its own findings.

The **single reconciled coverage matrix** is incorporated from
[findings-validation.md](findings-validation.md#reconciled-coverage-matrix).
It maps existing requirements/scenarios to implementation and executed
assertions, with PASS/FAIL rows. Its only FAIL is R10's capacity/refusal-order
seam. The canonical retained finding is recorded once in that validation file;
the rejected REE proposal creates no remediation requirement.

## Verification and prior closure

[Execution evidence](execution-evidence.md) records commands, identities and raw
log paths. Independent reruns passed the reference corpus (55,007 executions,
137 separately approved differences, zero unapproved corpus mismatches), fork
429 unit + 15 doc tests, exact shared SAFE selector, exact decimal and empty-zone
selectors, all three focused SDK publication journeys, dependency checks and
workspace-hack. The additional paired diagnostic has **one unapproved mismatch
in two executions**, despite the full corpus passing.

R9 FIND-14 and FIND-16–28 close under the approved revision-15 contract;
FIND-20 closes through the approved non-nullable-child exception and correct
Invalid mapping. R10 A1–A13 diagnosed behavior and approved exceptions close
as mapped in validation, apart from the new mixed-invalid capacity-order path.
Earlier unaffected closures are carried forward with their authority-qualified
dispositions; this review does not claim to rerun every original TASK-004 test.

**TDD compliance: VIOLATED, partial historical.** Existing R3/R5/R6/R7 and R9
disclosures remain. R10's actual grouped RED logs corroborate test-first fixes;
the initial decimal crash masks later exponent cases, so separate historical
overflow RED is not independently established. Present GREEN and diagnostic
failures do not repair or recreate historical TDD. This does not add a demand
for production churn or retrospective RED.

## Limits and convergence

Only Linux x86_64 ran. No release execution, new independent native rebuild,
benchmark, broad integrated gate, direct Scalar::CastTo API comparison or native
zero-chunk-container conformance is claimed. Existing physical-layout and FFI
import limits remain explicit. The named approved exception categories are
precisely checked; none authorizes the retained error-order difference.

The remaining defect is an incomplete/fix-induced evaluation-order correction
at the existing R10 owner, not an expanding expectation or a new product
decision. R11 needs that correction, a permanent paired regression and affected
integration proof. It does not require another operation-wide audit. All
reports and the approved packet remain uncommitted; unrelated dirty work was
preserved.

One independent document-comprehension pass (Bohr) explained R11's outcome,
invariants and proofs without code or author context. Its sole gap was the
linked-only SDK journey commands/assertions; R11 now names and explains those
three existing focused journeys inline. This was a document correction, not
another behavioral review or approval gate.
