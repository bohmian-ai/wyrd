---
id: TASK-004
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: []
---

# Give the running graph one provider-free block contract

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Create `vala-verify-eval` at the existing [block boundary](../../../../crates/vala/vala-verify/src/blocks.rs#L240).
Move `ActionExecutor`, `CheckExecutor`, call and output values, errors
(including `EngineError` and `ExecError`) and the [attempt and drain accounting](../../../../crates/vala/vala-verify/src/blocks/tools.rs#L135)
with their inherent operations. Convert [Checkpoints](../../../../crates/vala/vala-verify/src/blocks.rs#L435)
to synchronous memory operations in the graph, [queued state](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1059)
and fixtures together. Keep explicit flushes in place.

Switch the current walk and its executors to the same types. Move
[assertions, operators and JSON paths](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L70)
and [citation rules](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L870) behind
that boundary with their callers, including [transforms](../../../../crates/vala/vala-verify/src/blocks/transform.rs#L31).
Graph, code and Agent must borrow the same [original evidence](../../../../crates/wyrd/wyrd-server-verification/src/hosted/evidence.rs).
Leave provider conversions, Skald tools and media outside evaluation.
The walk stays in lifecycle until Drift no longer requires Arrow there.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** Reuse the graph interruption and
   [held persistence](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1499)
   cases. Refused begin dispatches nothing. Settlement releases dependents
   while storage is held. Independent work continues. A deferred retry keeps
   prior tool spend, and retained work keeps its attempt. Preserve the
   [fanout charge](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L5872)
   through cancellation and drain. Direct calls need no checkpoint store.

   Evidence, working tree on `625cfd22b`: `a_refused_begin_dispatches_nothing`
   is new. `transitions_complete_while_persistence_is_held` begins and settles
   in memory while Scribe holds the revision, and only `persisted()` waits.
   Existing graph cases cover recovery, independent work, deferred tool spend
   and the fanout charge, and `no_step_verifier_judges_inputs_and_traces` has
   no store. `state::` passed 13. Five `pg_durable_verifier_work` journeys passed.
2. **REQ-001, REQ-006, REQ-007** Move existing assertion, operator and
   [citation cases](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L2388).
   Check actual values and reasons for matches, failures and missing
   selections. Distinguish an accepted quote, rejected location and
   transient read error. Reuse [metadata coverage](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_artifacts.rs#L739)
   only if resolution changes.

   Evidence, same tree: `dev:test -- vala-verify-eval 'all()'` passed 34.
   `comparisons_report_their_actual_value_and_reason` and
   `citations_are_accepted_rejected_or_unreadable` are new. `pg_hosted_artifacts`
   and `pg_hosted_files` passed 29, metadata resolution included.
3. **REQ-009, REQ-010** Register evaluation with its Hakari exclusion.
   Run moved cases in isolation. Compile hosted blocks and [GitHub extraction](../../../../crates/wyrd/wyrd-server-github/src/extraction.rs#L21)
   against the same typed errors. Check that provider media and tool
   registries stay out of the isolated graph.

   Evidence, same tree: the `normal,build,dev` tree reaches only
   `wyrd-skald-spec` from Skald and no prohibited package.
   `check:workspace-hack`, `check:deps`, all-target Clippy on the five touched
   packages and `lint:workspace:governance` (base `HEAD`) passed.
   Provider media is `EvidenceMedia` in `vala-verify`.
   Open, outside this task: 21 cases use Agent-check fields `wyrd-spec` rejects
   (`citation_precision`, `allow_uncited_inconclusive`) or `gpt-test` images,
   and `hosted_authority_grant_and_external_source_revocation` exceeds its
   fixed token budgets.
