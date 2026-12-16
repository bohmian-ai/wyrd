# TASK-004A review — FIX_REQUIRED

## Immutable subject and authority

- Base: `10d1d8e3a8d27650892d54aec05251efc1f4dac0`.
- Candidate: `08b8c340c4d278359625eecea382fe30f609d76d`.
- Python commit: `d532aa3b3`; TypeScript commit: `578ee2acd`;
  cleanup/evidence: `08b8c340c`.
- [Correction task](../../tasks/TASK-004A-standard-sdk-projections.md).
- [Original task](../../tasks/TASK-004-experiment-recording-sdks.md).

Approved specification revision 10 and maintainer-directed SDK-convention
correction govern. Pre-existing uncommitted authority/planning alignment was
frozen by SHA256 in [subject](subject.md); it is not uncommitted implementation.
The older committed spec is not substituted for that approved authority.
Source inspection uses the immutable candidate and base-to-candidate diff.
Review did not modify source, tasks, authority, Git identity or commits.

## Independent assignments

- Fresh `task004a_behavior`: all four acceptance entries and mapped
  REQ-001–009, shared-owner/consumer closure, ordinary repository rules,
  documentation, exports, verification and TDD. [Report](task-review-behavior.md).
- Fresh `task004a_python`: native PyO3 DTOs and handle/context/lifetime,
  GIL/runtime/errors, nested values/pages, registration/stubs, conversion
  ownership and supported Python inputs. Includes scoped failure containment.
  [Report](task-review-python.md).
- Fresh `task004a_typescript`: schema/generated/runtime optional/numeric/JSON
  parity, wrappers/native/shared boundary, stable errors and adjacent callers.
  [Report](task-review-typescript.md).
- Fresh `task004a_validation`: independent requirement/proof coverage and every
  proposal, including empty TS findings and specialist sufficiency.
  [Validation](findings-validation.md).

No separate SQL/security/system reviewer: no production SQL, auth, persistent
state, transport or retry owner changed. The two language specialists cover
the affected native/lifetime/value/error boundaries and primary retains
cross-tier conventions. No additional reviewer was added for another vote.
All selected reports are present; no reviewer validated its own finding.

## Reconciled coverage and verdict

| Existing correction acceptance | Result | Reconciliation |
| --- | --- | --- |
| 1. Python reads are native records | FAIL | Native classes, inheritance, nested values, pages and aware times are implemented and most have real readback proof. A populated HardwareLimitation still lacks runtime proof; supported Mapping normalization also regressed. |
| 2. One Python handle preserves managed behavior | FAIL | Native context protocol, shared runtime/lifecycle and conversion-only helper conform. The moved input boundary rejects previously supported non-dict Mapping labels/layouts. No second lifecycle defect is established. |
| 3. TypeScript standard and values | PASS | Existing wrapper/N-API/shared-client architecture, generated optional fields, lossless tagged integers/output counts and JSON-number representation have connected runtime/type proof. No error-code remap is required. |
| 4. Consumers/exports/docs/package parity | PASS | Native Python exports/authored declarations, examples, generated TS declarations/types, package imports and owning checks inspected. Mapping mismatch is retained once rather than duplicated as another finding. |

Behavioral verification: **FIX_REQUIRED** for two validated Python findings.
The rejected facade/dictionary design has been corrected; remaining rejection
is bounded to the findings below. TypeScript has no retained blocker.

Retained findings, diagnosed once in [findings-validation](findings-validation.md):

- **FIND-TASK-004A-1 — REGRESSION:** documented non-dict Mapping inputs lost their
  normalization when the Python facade was removed. A read-only labels mapping
  now fails before start IO; layout has the same source-backed cause.
- **FIND-TASK-004A-2 — EVIDENCE_GAP:** no executed read projects a populated
  HardwareLimitation. Its class registration and empty-list checks are not that
  value-level proof. No broken limitation projection is alleged.

One cohesive correction:
[TASK-004A-R1](TASK-004A-R1-preserve-mappings-and-prove-limitations.md).
No new spec, sampler change, production hook, host load or broad SDK rewrite is
needed. Implementation and further review are not launched by this verdict.

## Error-code decision

**Keep `WYRD_SPEC_400_VALIDATION` for unsafe JavaScript numbers rejected by the
shared JSON snapshot.** Do not map it to experiment422 merely for language
symmetry. This is the existing representation boundary shared with Cards and
JSON publication, before native experiment validation. The spec requires refusal
before enqueue, not a uniform experiment code for every serialization failure.

The Python comparison is not equivalent: `{count: 2**60}` contains an exact
in-range Python integer and the traced Python converter accepts it. An integer
beyond i64 is a different refusal. Tagged experiment int64/domain validation
continues using its existing native error path. A broader error-normalization
policy is outside this task.

## Process and verification limits

TDD compliance is **VIOLATED / partially evidenced**, separately from behavior.
Original TASK-004 already records combined implementation after an initial RED.
Current missing-export/static/JSON-fixture failures establish some correction
REDs, not a separate failing-first cycle for every DTO/context change. The added
TS journey bounds assertions are explicitly post-fix regression tests. Preserve
those facts; no retroactive RED, reverting correct code or production churn is
requested as remediation.

One coordinated no-build Python reproduction ran against the installed native
extension and reproduced the Mapping failure before IO. No server/provider call,
fresh journey suite, build or migration ran in review. Other current execution
results come from the committed candidate-bound task record, checked against
assertions/selectors; available original feature logs were distinguished from
the revised API runs. Git checks are in [git-verification](git-verification.md).

Only Linux x86_64 was exercised. Existing portability evidence/maintainer limits
are carried forward honestly; no new platform or benchmark obligation is added.
Benchmarks remain waived. TypeScript's final fixture-construction cleanup was
source-checked as preserving the numerical payload, rather than claimed as a
newly rerun test. No unrelated repeated-end cache, extra cancellation-subclass
test or migration of other SDK APIs is required.

This is the first formal TASK-004A review. No remediation convergence escalation
applies. The overall correction remains unaccepted until focused closure.
