# TASK-004A-R1 — FIX_REQUIRED

Both original findings are closed. The committed candidate still omits the
user-requested HTTP fixture socket cleanup; that correction exists only in the
working tree. No remaining Experiment SDK production defect was established.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Prior candidate/base: `08b8c340c4d278359625eecea382fe30f609d76d`.
- Candidate: `19995d10769fa08b1fda4aa027dfb5156f5877e0`.
- Fix/test/evidence commits: `40c8f51db`, `37da297ee`, `19995d107`.
- Cumulative base: `10d1d8e3a8d27650892d54aec05251efc1f4dac0`.
- [Original correction](../../tasks/TASK-004A-standard-sdk-projections.md),
  [R1](../task-004a-08b8c340c-20261123/TASK-004A-R1-preserve-mappings-and-prove-limitations.md),
  [prior verdict](../task-004a-08b8c340c-20261123/verdict.md).

Assigned specification revision 10 requirements remain unchanged by revision
11's unrelated TASK-008 addition. Current approved authority and local R1
evidence were frozen by [fingerprints](authority-fingerprints.json); hashes and
HEAD were checked unchanged. Source review used committed Git objects. The
dirty fixture correction is explicitly excluded from candidate acceptance.
See [subject](subject.md) for navigation and authority disposition.

## Independent coverage and reconciliation

Fresh `task004ar1_closure` owns remediation closure, changed consumers,
requirement coverage, evidence applicability and TDD in
[findings-validation](findings-validation.md). Fresh
`task004ar1_fixture_validation` separately checks the new fixture-lifecycle
proposal using committed source, standard-library mechanics and bounded
execution in [fixture-validation](fixture-validation.md). The orchestrator
did not review or validate its own findings.

No broader specialist was selected: production changes are confined to Python
input normalization; SQL, security, persistent state, shared lifecycle,
TypeScript and generated schemas are unchanged. Prior independent coverage
carries where its source and dependencies remain valid. The new resource
finding received separate validation before retention.

| Existing acceptance / finding | Result | Evidence disposition |
| --- | --- | --- |
| Native Python records and populated limitations / FIND-TASK-004A-2 | PASS; CLOSED | Public get_run traverses the real native/client decoder; populated native limitations, optional producer and aware instant asserted. Exact candidate test copy independently passed 1/1. |
| Supported Mapping inputs / FIND-TASK-004A-1 | PASS; CLOSED | SDK-local normalization covers start labels, layout and set_labels. Actual-server journey assertions preserve readback, invalid-value/unknown-field refusal and no refused output binding; candidate records seven journeys green. |
| Native handle/lifecycle and shared ownership | PASS; carried | Input-only production changes preserve prior context, buffer, publication, runtime and error ownership evidence. |
| TypeScript values/conventions and unaffected exports/consumers | PASS; carried | No TS/shared/schema changes. Prior coverage remains applicable; current record includes 35 Python exports and owning gates. |
| Explicit user-requested fixture cleanup / FIND-TASK-004A-3 | FAIL | Committed fixture stops serving without explicit listener closure. Separate bounded reproduction confirms ResourceWarning; local corrected fixture emits none. |

Retained new finding **FIND-TASK-004A-3 — VIOLATION** is diagnosed in
[findings-validation](findings-validation.md) and separately confirmed in the
focused report. This is omission of an explicit human correction, not a new
product requirement. Python finalization ordinarily closes the socket; no
permanent leak or production resource exhaustion is alleged.

One bounded follow-up:
[TASK-004A-R2](TASK-004A-R2-close-read-fixture.md). Include the existing local
cleanup in the next immutable candidate and retain the native-read assertions.
No SDK redesign or additional production fix is required. Review did not
modify source, commit, push or launch implementation.

## Verification, process and convergence

Behavioral verification: both R1 feature findings **PASS**. Overall task
completion: **FIX_REQUIRED** solely for the committed fixture correction.

TDD: historical **VIOLATED / partially evidenced** remains unchanged. R1 records
credible Mapping RED/GREEN, with the focused-selector historical limitation
identified by the independent reviewer. Populated-limitation proof passes
existing correct code; no fabricated RED or production churn is required.

Fresh review execution: immutable candidate test extracted to a temporary
directory, 1/1 passed; standard-library socket/fixture reproduction; Git
whitespace checks. The installed extension matches the local build output but
has no embedded commit identity; its runtime result corroborates recorded
candidate rebuild evidence. No fresh full journey/build/gate run is claimed.
Recorded seven journeys, 35 exports and owning checks were inspected and
carried with prior evidence. Only Linux x86_64 was exercised; no live provider,
benchmark or other platform run occurred.

This is the first remediation review. Original fixes are complete; the remaining
item is a test-fixture correction already present locally. There is no expanding
SDK scope or second unsuccessful production remediation round.
