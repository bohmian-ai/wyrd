---
id: TASK-011
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-008]
---

# Restore a claim and decide whether it can continue

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Move the [runner’s decision loop](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L514)
to Vala for both normal and refused claims. Restore 008's state, honor
recorded terminal decisions before expiry or exhaustion, and preserve
the original remaining deadline. Move [failure classification](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1976),
attempt limits and [park and recheck](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L594)
together. The runner applies the returned decision after the required
flush. Leave target resolution inside the claim transaction, authorized
reads and [SQL conversion](../../../../crates/wyrd/wyrd-server-verification/src/engines.rs#L17)
in the host. Pass claim facts into Vala without SQL rows. The current
conclusion path still delivers the selected outcome.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** At the Vala boundary observe no recovery read on first
   claim. On reclaim, restore the decoded value or start fresh on
   successful empty read. Unavailable and incompatible reads defer
   with their distinct reasons and no graph effect or terminal write.
   A stale change follows the existing retry path.

   Evidence, `625cfd22b` plus the staged 002-010 and this working tree:
   `only_a_reclaim_reads_the_state_it_restores`,
   `an_unrecoverable_state_defers_with_its_reason` and
   `a_stale_change_retries_the_claim` passed in `vala-verify::claim::tests`
   over an in-memory `ClaimHost`. The required filter passed 29 of 29. The
   adapted host `state::tests` passed 5 of 5, including that no ending outruns
   its required revision.
2. **REQ-004, REQ-005, REQ-010** Use the [target load case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1827)
   for actual elapsed loading and handoff against the original deadline.
   Retain refused-target errors and prior decisions. Missing SYSTEM
   errors without a substitute identity, state write or judgment.
   Confirm recorded decisions precede expiry and exhaustion.

   Evidence, same tree: `target_loading_spends_the_claimed_deadline` passed.
   `the_original_deadline_ends_a_stalled_engine`,
   `a_recorded_decision_precedes_refusal_exhaustion_and_expiry` and
   `a_missing_principal_or_identity_errors_unrecorded` passed at the owner.
3. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use focused owner cases on the actual classifier.
   The same retryable failure below and at the limit must respectively
   retry and terminate with its reason. A capacity refusal defers without
   consuming a retry. Preserve typed waits, invalid input and timeout
   without inventing a verdict. Reuse the runtime's committed retry
   and deferral assertions at integration. No second error table.

   Evidence, same tree:
   `a_retryable_failure_terminates_only_at_the_attempt_limit`,
   `each_engine_failure_keeps_its_kind_and_reason` and
   `an_unpublished_input_defers_only_within_its_bound` passed on the one
   classifier. The first also proves the engine defers unlanded traces only
   below that same limit, which the host no longer computes. The host's
   classifier is deleted. The runtime's own retry and
   deferral journeys compile against the moved types and were not rerun.
4. **REQ-001, REQ-004, REQ-006, REQ-007, REQ-010** Use [approvals](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs) and
   [deferred evidence](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_deferred_evidence.rs#L257). Accept a decision
   while independent work runs. The recheck resumes that exact occurrence
   without another wake. Supply the missing evidence to its waiting slot
   and observe one continuation of the same execution. Keep the bounded
   deadline and source authorization on resume.

   Evidence, same tree: 15 of 15 journeys passed: the 12 `pg_approvals`
   cases, the target load case and two `pg_deferred_evidence` cases.
   `a_decision_made_while_independent_work_runs_resumes_at_once` is new. It
   approves while a held Python step keeps the execution running, then sees
   the same occurrence finish on one attempt inside 45 seconds, under the
   one-minute recheck.
   `task_input_waits_are_reported_while_an_independent_step_runs` publishes
   into a running execution, which its recheck then continues. Both need
   `target/debug/wyrd-server`, the Python worker, built first; a missing
   binary fails them.

## Enclosing future sizes

REQ-007 diagnostic: `size_of_val` on unpolled futures over the in-memory
host, and `size_of` on the hosted future types, in `dev:test` (test profile,
macOS arm64), using temporary probes since removed. No earlier baseline was
measured.

| Future | Bytes |
|---|---:|
| `Claim::decide` over the in-memory host | 1944 |
| `Claim::decide` over `HostedClaim` | 12112 |
| `HostedClaim::newest_revision` | 10544 |
| `HostedClaim::execute`, whose engine is boxed | 176 |
| `HostedClaim::decisions` | 3728 |
| `VerifierRunner::execute` | 12736 |
| `runner::conclude` | 1624 |
| `runner::flush` | 520 |

These run once per background claim. The recovery read, engine run and
approval recheck are the waits the runner already made; none is added. Direct
verify changes only by one duration subtraction in `tightened`.
