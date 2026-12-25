---
id: TASK-003
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-007, REQ-009, REQ-010]
depends_on: []
---

# Use one checkpoint decoder for reclaim and inspection

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Introduce `vala-verify-history` at [the current writer](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L498)
and [accepted state](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L615). Move logical value conversion using
[`ExecutionState`](../../../../crates/wyrd-spec/src/verification/state.rs).
Keep row encoding, authorization and newest-readable lookup in the host.
[Inspection](../../../../crates/wyrd/wyrd-server-verification/src/control/service/inspection.rs#L1316) and recovery share
that decoder. No change to the current storage visibility guarantee.

## Acceptance

1. **REQ-001, REQ-004, REQ-007, REQ-010** Reuse [selection and inspection](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work.rs#L2977)
   with distinguishable cumulative revisions. Compare a writer value
   with the independent `ExecutionState` representation. Matching changes
   in both directions of the new codec must not hide a format break.
   Both readers must use the newest readable identity, order and decision.
   Keep the never-claimed shortcut and the same read count. An empty
   successful read alone yields revision zero. Preserve unavailable and
   incompatible errors separately in the owner tests.

   Evidence, working tree on `625cfd22b`: `terminal_selection_and_inspection_use_run_state`
   compares the newest stored value with the directly serialized
   `ExecutionState`, then checks reclaim, listings and retained status.
   `state_format_changes_preserve_existing_custody` separates incompatible
   from unavailable. 2 passed through `with-test-postgres.sh`, which skips
   only the SPA build that `dev:journey` adds. Both hosts call
   `RunState::accepted`, still one `latest_state` read.
2. **REQ-009** Register history with its Hakari exclusion. Verify the isolated
   package and moved conversion cases without an evaluator or storage
   fixture. Leave wire validation in `wyrd-spec`.

   Evidence, same tree: `dev:test -- vala-verify-history 'all()'` passed 2,
   each direction checked against a hand-written stored value. The
   `normal,build,dev` tree reaches only `wyrd-skald-spec` from Skald and no
   prohibited package. `check:workspace-hack` and `check:deps` passed.
   Open: `lint:workspace:governance` fails on `dev_seed.rs` (2972 lines),
   which this task does not touch. It passes with `WYRD_GOVERNANCE_BASE_REF=HEAD`.
