---
id: TASK-004A-R2
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-007, REQ-009]
original_task: ../../tasks/TASK-004A-standard-sdk-projections.md
review_base: 08b8c340c4d278359625eecea382fe30f609d76d
review_candidate: 19995d10769fa08b1fda4aa027dfb5156f5877e0
findings: [FIND-TASK-004A-3]
---

# Close the native-read test fixture explicitly

The two original remediation findings are closed. The remaining correction is
the user's explicit request to close the local HTTP test server's listening
socket during teardown. Candidate `19995d107` calls only `shutdown()`, which
stops serving but relies on Python finalization for socket closure. The bounded
reproduction emits an unclosed-socket ResourceWarning. This is test cleanup,
not a production leak or a new product requirement.

Use the already-present working-tree correction in
`sdks/wyrd-sdk-python/tests/unit/test_experiment_reads.py::run_server`: manage
`ThreadingHTTPServer` with its context manager and stop serving in `finally`.
Its normal teardown was independently checked without ResourceWarning. Preserve
all native projection assertions, the mapping fix, and unrelated local edits.
Do not add another server fixture, shared helper, dependency, or production change.

## Closure and evidence

1. **The read fixture releases its resources** (FIND-TASK-004A-3; explicit user
   cleanup instruction). The fixture stops serving and explicitly closes the
   listener when its scope exits, including exceptional unwinding. Confirm the
   corrected source is part of the next committed candidate, rather than only
   the working tree. Existing public native limitation assertions remain green:

   ```bash
   mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations
   git diff --check
   ```

   Record the focused result and source revision. Reuse Python formatting/lint
   checks for this file. Standard-library context-manager cleanup can be checked
   directly; no additional product journey or regression framework is required.
   Evidence: recorded in TASK-004A acceptance 1, "Remediation TASK-004A-R2" (strict ResourceWarning run RED on `19995d107`, GREEN after; focused selector 1 passed).
2. **Carry forward closed evidence.** Preserve prior closure of
   FIND-TASK-004A-1/2, the original historical TDD limitation, and the bounded
   verification limits. Do not rerun broad Rust/TypeScript gates, paid tests,
   hardware failure simulation or benchmarks for this fixture-only change.
   Evidence: prior entries preserved in TASK-004A; no other gates rerun.

The current correction needs no redesign. Review does not commit it; Git actions
remain caller-owned. Return a new immutable candidate for focused review when
the correction is included. Review reports and unrelated planning work need not
be swept into that source correction.
