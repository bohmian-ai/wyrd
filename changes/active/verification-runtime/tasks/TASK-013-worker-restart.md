---
id: TASK-013
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-012]
---

# Run the supervised worker and resume it from stored values

[Design](../design/notes.md#acceptance-and-rollout) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Connect [runtime startup](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs)
to the process engine's `run_worker`. Drive 012's operation through the
existing [claim loop](../../../../crates/wyrd/wyrd-server-verification/src/claims.rs),
[renewal](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs) and
[settlement](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1260).
Implement claim, renewal and release in both queue adapters. The host
supervises and owns PostgreSQL time, batching, fences and downstream
dispatch. Vala decides retry, release and settlement. Preserve Operator work.

The in-memory queue must drive real submissions and issue fresh claim
tokens. Reconstruct a worker from stored queue and checkpoint values
alone using the production decoder and worker. Keep the restart proof
with this first complete worker. No alternate loop or new storage format.

## Acceptance

1. **REQ-001, REQ-005, REQ-007, REQ-010** Use the existing [renewal](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L4780)
   and [shutdown](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3278) cases. Loss of
   the token stops new effects and stale commits. Shutdown takes no
   new claims, releases late claims, drains within grace and releases
   abandoned work for reclaim. Observe the same identity afterwards.
   Inspect one supervised engine with no duplicate claim loop. Preserve
   fairness, capacity, metrics and dispatch through the integrated checks.

   Evidence, `625cfd22b` plus the staged 002-012 and this working tree: the
   hosted run below passed 7 of 7 against real PostgreSQL and Scribe.
   `renewal_keeps_a_long_run_and_a_taken_token_cancels_it` covers renewal
   and the taken token.
   `shutdown_stops_claims_drains_bounded_and_restart_recovers_identity`
   covers no new claims, late release and the same identity afterwards. Its
   siblings `shutdown_drains_runs_that_finish_within_the_grace` and
   `shutdown_releases_runs_still_in_flight_after_the_grace` cover both ends
   of the grace. The three `pg_claim_delivery` cases cover capacity and
   delivery through the new worker path.
   At the owner, `a_draining_worker_renews_until_its_claims_end` and
   `a_claim_committed_after_stop_is_released_by_its_worker` prove the same
   lifecycle through `run_worker` over the in-memory queue.
   By inspection, the supervisor spawns the runner only through
   `VerificationEngine::run_worker`; `VerifierRunner::run` is gone. The
   hosted queue delegates to the one shared `ClaimLoop` and `LeaseRenewal`,
   whose fairness, capacity and metrics code is unchanged. Operators keep
   their own work on that loop, also unchanged.
   `an_expired_unreclaimed_lease_cannot_renew_or_settle` proves the in-memory
   queue refuses an expired token before any reclaim.
2. **REQ-001, REQ-003, REQ-004, REQ-007, REQ-010** In the Vala library submit a dependent graph. After a
   settled action with measurable spend, acknowledge
   a nonterminal checkpoint, then discard the engine and all live state.
   Start a fresh worker from stored values and a new claim alone. Compare
   next action, remaining budget and ordered outcome with uninterrupted
   execution. Count actual calls across both engines. A completed action
   must run once. Never pass the new worker a decoded live state.

   Evidence, same tree:
   `a_restart_resumes_a_dependent_graph_from_stored_values_alone` submits
   review, sign-off, publish and announce steps with Agent budget for two.
   The first worker settles `review`, spending one invocation and one tool
   call, and its nonterminal revision is accepted. Its park never commits,
   so its lease is still held when it is aborted, and a weak reference shows
   all its live state dropped. The second engine receives only the queue row
   and the stored `(revision, JSON)` values, which `Claim::run` decodes with
   `vala_verify_history::restore`. It waits out the old lease and claims
   under a new token.
   Calls were `review` once before and `publish` once after, equal to the
   uninterrupted run. Spent invocations and the ordered outcome are equal,
   and `announce` is refused for the same exhausted budget. The comparison
   nulls only step durations and the execution-specific approval ID, which
   is asserted separately against the original execution.

## Checks

- `mise run dev:test -- vala-verify 'test(worker) | test(restart) | test(claim) | test(engine::) | test(state::)'`:
  42 of 42.
- `scripts/postgres/with-test-postgres.sh` with `db:migrate:all:inner` and
  nextest over `pg_claim_delivery` and the four renewal and shutdown cases
  named above: 7 of 7.
- `dev:lint` on `vala-verify` and `wyrd-server-verification`,
  `lint:workspace:governance` against `HEAD`, `check:deps`, `cargo fmt --check`
  and `git diff --check` passed.
- After the review remediation (expired in-memory leases, borrowed late
  release), `dev:test` on `vala-verify` with
  `test(worker) | test(restart) | test(claim) | test(engine::)` passed 32 of
  32; both `dev:lint` runs, `cargo fmt --check` and `cargo check` of the
  hosted test targets passed. The hosted run above predates it.
- Each of the three original worker tests failed alone when its behavior was broken on purpose, since
  restored: recovery ignoring the stored value, renewal stopping at `stop`,
  and a release that commits nothing.

`dev:lint` covers libraries only, so test targets were compiled but not
linted. The journey that crashes and respawns the runner task through
`run_worker`, `crashed_runner_restarts_and_reclaims_without_duplicates`, was
subsequently run and passed (1 passed, 0 failed).

## Enclosing future sizes

REQ-007 diagnostic in `dev:test` (test profile, macOS arm64), using temporary
probes since removed: `size_of_val` on unpolled futures over the in-memory
host, and `size_of` on the hosted future types, whose instances need
PostgreSQL. The two `release` rows predate the borrowed late release and were
not remeasured.

| Future | Bytes |
|---|---:|
| `VerificationEngine::run_worker` over the in-memory host | 976 |
| `MemoryQueue::run_claims` | 576 |
| `MemoryQueue::run_renewals` | 288 |
| `MemoryQueue::release` | 40 |
| `MemoryWorker::process`, one per claim | 6344 |
| `Verification::run_worker`, one per process | 10088 |
| `VerificationEngine::run_worker` over the hosted queue | 10056 |
| `VerifierRunner::run_claims` | 4976 |
| `VerifierRunner::run_renewals` | 4904 |
| `SubmissionQueue::run_claims` | 5008 |
| `SubmissionQueue::run_renewals` | 4936 |
| `SubmissionQueue::release` | 2360 |

The worker adds one cancellation token per start and no allocation, clone or
lock per normal claim; the per-claim futures measured in 012 are unchanged
code and were not remeasured. A late release borrows the claimed row and the
runner, so its handle allocates nothing. Dispatch is static and no lock spans an
await. All waits are the existing background claim, renewal, settlement and
drain waits. Direct verify and submission gain none.
