---
id: TASK-005B
kind: implementation
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [WF-1, STORE-2, AC-3, AC-4, DATA-1, READ-1, READ-2, READ-3, PERF-2, AC-P]
depends_on: [TASK-005A]
---

# Run each eligible binding once across scheduler restart

Use the two real versioned bindings accepted in 005A. Preserve the
[binding activation contract](../../../../../architecture/wyrd-design.md#binding-activation)
in `crates/wyrd/wyrd-server-verification/src/`. Keep the existing schedule
and group owners. No new declaration format, provider work or browser route.

## Acceptance

1. **Inspect effective activation (WF-1, AC-3).** As an authorized caller,
   open a version with many bindings. Select each through the real binding
   read (`control/service.rs`, `VerificationControl::get_binding`). Compare
   Verifier, activation and effective settings with the registered values.
   A denied caller cannot read them. Omission stays explicit-only. Keep
   Repository-only pull request eligibility and 005A’s validation proof.
2. **Cross an occurrence and restart (WF-1, STORE-2, AC-4).** Drive
   `scheduler.rs`, `VerificationScheduler::pass`, across schedule windows and
   zones with repeated ticks and restart. Compare actual executions by exact
   version, binding and occurrence. Each due binding runs once, siblings
   outside their windows and omitted activations never run automatically.
   An aggregate count can hide a duplicate and a missed sibling.
3. **Close a group (WF-1, DATA-1, AC-4).** Drive `groups.rs`, `GroupPoller`,
   with acknowledged evidence inside and beyond the quiet period. Confirm
   no execution before the extended deadline and one handoff without replay.
   Follow the execution to the retained result and preserve its binding identity.

Extend the `server_verification` journeys
`pg_verification_runtime::schedulers_create_one_run_per_occurrence_across_ticks_and_restart`
and `pg_verification_groups::pending_groups_debounce_and_stop_after_handoff`
where coverage is missing. Use the [focused proof rules](../../acceptance.md#proof-applied-to-each-task-entry)
for changed reads and waits (READ-1–3, PERF-2, AC-P). Keep PostgreSQL
coordination time and Bifrost evidence separate. Supply a working scheduled
binding to 005C–D.
