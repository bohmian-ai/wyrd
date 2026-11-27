# TASK-006A engine and state invariant review

## Subject and boundary

- Base: `d4750471e86e33d32662802168ccd2a9bf355582`.
- Candidate: `e031fbd110f5b5b4ae8aafcfdaa23ca040825d97`.
- Contract: approved `SPEC-verification-workflow-ui`, revision 9, REQ-022 and AC-015; original `tasks/TASK-006A-task-local-input-waits.md`.
- Authority read: root `AGENTS.md`, `changes/spec-driven-development.md`, `agent_docs/{index,rust,maintainer-style}.md`, `TESTING.md`, `architecture/wyrd-design.md` deferred-input section and queued execution/checkpoint/recovery section (lines 1722–1755 and 2235–2305). No nested `AGENTS.md` exists in this boundary. No `.codegraph/` directory exists.
- Reviewed `git diff <base>...<candidate>` directly. Candidate HEAD and reviewed production paths remained unchanged during source inspection.

This independent specialist covers readiness reporting, exact consumer identity, checkpoint failure/fencing, consumption, terminal selection, recoverable-state decoding and additional hot-path waits. Public inspection authorization and terminal projection belong to the domain reviewer; UI and client projections belong to the primary reviewer.

## Source-backed coverage

| Existing promise | Implementation and executable assertions inspected | Assessment |
|---|---|---|
| REQ-022 / acceptance 1: exact direct pre-dispatch consumers; attached requirements belong to their step; include dependency-blocked direct readers; exclude indirect readers and unused slots | `vala-verify/src/blocks/engine.rs:1076–1117` reuses the same `waited(node)` used by dispatch gating at line 1181. `Step::input_slots` and `Requirement::input_slots` in `wyrd-spec/src/card/verifier/validate.rs:235,253` enumerate direct references, including attached checks. `requirement_owners` at line 151 rejects repeated IDs across steps and requirements. `blocks/engine/tests.rs:4923` asserts the ordered complete snapshot `[behind{ci}, checked{ci}, green{ci}, read-ci{ci,later}]` and exactly one invocation, `independent`. | PASS |
| REQ-022 / acceptance 1: snapshot retention, unchanged snapshot suppression, stale writer refusal | `Checkpoints::waits` is synchronous and fallible; engine adapter at `engine.rs:742` maps refusal to the existing `EngineError::Checkpoint`. Server `RunState::waits` at `verification/state.rs:1117` uses the existing `change` owner (line 921), which checks writer currency before mutating. Snapshot equality suppresses dirty revisions. `input_waits_follow_the_snapshot_consumption_and_decision` at line 1558 asserts one accepted revision after repeating a snapshot and no mutation after lease loss. | PASS |
| REQ-022 / acceptances 2–3: report while peers run; publication does not refresh the running drive; consumption clears all matching entries | The complete snapshot is emitted before dispatch, once per drive. This remains current because `waiting` and `evidence` are immutable for that drive, and every node reading a missing slot remains pending under the existing gate. `Runner::deferred` at `verification/runner.rs:894` consumes accepted evidence during preparation, before engine restoration/run, and invokes `RunState::accept_evidence` at line 947. That owner removes the slot from every entry and drops empty entries at `state.rs:815–829`. State unit assertions prove partial pruning and one subsequent revision. Real-server `pg_deferred_evidence.rs:459` polls exact waits with `running`, no parked summary/result and only `measure` invoked; publication leaves those waits; releasing the held peer completes the same execution with no waits and expected consumer invocations. | PASS |
| REQ-022 / acceptance 3: recovery, original deadline, terminal clearing and queue cleanup | `RunState::decide` at `state.rs:754–773` clears waits under the same lock as first terminal selection/failure. The unchanged restore/drive pipeline always recomputes waits. Inspected server journey assertions at `pg_deferred_evidence.rs:594,705,992,1294,1323` cover supersession/deadline, stopped runtime/restart, partial consumption plus original deadline, HTTP cancellation and repository access loss. The running-peer journey also deletes the queue row and checks retained completed status with no waits. Domain review separately owns inspection filtering when termination bypasses live state. | PASS |
| REQ-022 / acceptance 4: format 6 and earlier formats | `wyrd-spec/src/verification/state.rs:37–45,87–94,306–317` adds default-empty stored waits and bumps current format to 6 while retaining the existing 3-through-current decode range. `only_the_current_format_decodes` at line 356 checks formats 3–5 decode to `ExecutionState::fresh()`, format 6 round-trips a nonempty snapshot and newer formats refuse. Restored wait data is not a scheduling input: `with_checkpoints` restores invocation/control state; every drive recomputes from current missing evidence. | PASS |

## Failure, scope and performance audit

No new SQL statement, synchronous Scribe wait, object-storage wait or Vault wait is added or moved. Engine reporting calls a synchronous memory transition; the existing short mutex remains held only for in-memory comparison/replacement. The existing `Writer::changed` schedules the same background flush. Its reservation, encoding, Scribe submission and acknowledgement remain off scheduler progress; the parked/terminal custody waits are unchanged. The wait snapshot adds bounded task/slot copying to the existing retained snapshot, not another persistence owner or readiness evaluator.

On checkpoint refusal the drive returns the existing checkpoint error before dispatching anything; resumed scheduling follows existing retry/recovery behavior. An identical snapshot cannot bypass stale-writer refusal because `change` checks writer currency before invoking the comparison. Successful publication alone never calls the pruning owner; runner consumption does. Scheduler gating, fanout expansion, work-capacity ownership, queue identity and original deadline are unchanged by this diff.

The coordinated upgrade limitation is both approved and disclosed: format-5 workers cannot read format 6. No rolling compatibility, dual writer, migration, endpoint, new dependency or scheduling mode was introduced. Benchmarks were not requested; root `AGENTS.md` explicitly excludes adding them as an inherited review gate. Source-based added/moved-wait audit is complete.

## Evidence limits and result

The task's candidate-bound evidence records the exact three focused unit commands and seven focused real-server journeys as passing. Assertions and dependency boundaries were independently inspected. Root reran the following exact commands sequentially at unchanged candidate HEAD and reported these passing outputs; no Cargo command was duplicated by this specialist:

- `mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::engine::tests::input_waits_report_only_direct_consumers_before_dispatch)'`: 1 passed, 89 skipped; run `90af2409-adbd-4b9e-8ac2-e9afcf54d107`.
- `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::state::tests::input_waits_follow_the_snapshot_consumption_and_decision)'`: 1 passed, 679 skipped; run `46e462af-817d-4cb8-aa2f-414ed33bea38`.
- `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=verification::state::tests::only_the_current_format_decodes)'`: 1 passed, 813 skipped; run `e761db2d-916f-408c-8299-b74172c0975d`.

The restart journey uses current-format state, not an injected format-5 retained record. Older-state support is established compositionally by executable decoder equality to fresh current state, the shared restoration/drive path, the snapshot engine test and the real-server restart journey. There is no alternate old-format scheduler branch or reconstruction of historical waits. This is sufficient for the bounded format extension and does not claim a separate old-binary deployment rehearsal.

No proposed blocking findings. TDD is `NOT_APPLICABLE — maintainer waiver`, separate from behavioral verification.

Skipped full journey suites, benchmarks and deployment rehearsal. Required operational risk remains the approved coordinated upgrade; stop old workers before format-6 writers start.
