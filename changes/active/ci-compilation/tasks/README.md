# Stage 3 delivery

[Draft revision 2](../spec.md) · [Design](../design/notes.md)

Revision 2 awaits approval. The following order applies after approval.

Land [001 registry](TASK-001-registry.md) first. Its real consumer proves
the execution contract. [002 production](TASK-002-production.md) supplies nested capability lint
to [003 reviewed routes](TASK-003-reviewed-routes.md). This isolates the
production feature change before expanding specialized environments.
[004 local parity](TASK-004-local-parity.md) and
[005 preparation](TASK-005-preparation.md) depend only on 001.
004 consumes the current plan including safe broad routes during rollout.
005 owns preparation across invocations. Coordinate edits to select-ci.py,
ci_report.py, mise.toml, TESTING.md and workflow wiring against merged main.
Reconcile overlapping writes before each dependent handoff.
[006 workspace dependencies](TASK-006-workspace-dependencies.md) is technically independent of routing.
Its turn after 001 is delivery order only. Keep its build comparison
separate from routing edits.
Do not run competing builds against the same checkout or target.

## Shared charter

Each task has one acceptance list. Record actual proof there per the
[execution contract](../../../implementation-execution.md#execution-record).
All baselines are open. Pin current main, reuse equivalent evidence, otherwise
run the candidate first except for known defects or unstable SQL logic tests.
Compare failures on that base with the same inputs, runner conditions and
configuration. Only identical failing cases and diagnostics establish parity.
Equal counts do not. Record disposition before handoff. A setup failure proves
no behavior. Justify any fixture changes and preserve trigger, resource
pressure, expected behavior and assertion strength.

Apply [verification scope](../../../../TESTING.md#which-lane-do-i-run).
For 001–005 run `mise run check:ci-selection` when changing the owners
it covers. It exercises selector, family, workflow, reconciliation, disk,
report and case self-tests, never real product journeys. Extend it only for
uncovered orchestration behavior. Use one real execution per changed boundary,
credit equivalent selected CI results and avoid repeating covered tests.
For Rust changes observe the 2,500-line merge-base ratchet and
[Clippy policy](../../../../agent_docs/rust.md) of 25 cognitive complexity,
100 lines and 7 arguments with applicable opt-ins. Run applicable format,
governance and affected-target Clippy checks. No new Rust source is assumed.

For each route switch commands, plan, evidence and guidance together.
Preserve the full path and restore it on missed coverage. Observe actual
invocations and outputs against manifests, module roots and lane contracts,
including prohibited work. Keep selected CI, push and nightly requirements,
standard hosted verification and dist-only RunsOn policy. No local full gate
or benchmark is added. Full qualification belongs to Stage 4. Report any
red required check under [delivery rules](../../../spec-driven-development.md#delivery-sequence).
Parity grants no waiver.

## Integrated proof on main

Change review owns REQ-001, 005, 006 and 007 across all six results.
Reuse landed evidence for unchanged paths. No separate evidence-only PR.

1. Obtain actual post-integration scoped analytics-test and production PR
   runs. Global workflow edits select full CI and cannot substitute. Trace
   both verified merges from detection to successful `ci complete`. Compare
   each against local inspection and execution for the identical base and
   candidate. Distinguish unavailable hosted jobs from local successes.
   Without qualifying PRs, leave acceptance open. Do not invent product edits.
2. For both, reconcile independent expected consumers with plan, actual
   Cargo arguments, resolved features, linked outputs, preparation starts and
   collected and passed cases by target and environment. Inspect individual
   invocations for duplicates separately from retries. Missing or extra work
   invalidates proof even with green job names. Use ci_cases.py records and
   ci_report.py summaries. Check the combined routes after shared edits.
3. Demonstrate fewer builds or starts against comparable prior behavior.
   Reconcile 006’s dispositions with integrated workspace membership.
   Check new and changed members. If shared dependencies, features or
   Hakari settings changed, recheck affected decisions even for unchanged
   members and refresh invalidated combined reuse evidence. Credit all
   equivalent results. Review remaining dependencies, compilation and linking against the last
   required finish. Report all [REQ-007 measures](../spec.md#req-007--demonstrate-scoped-results)
   including unknowns. Claim time savings only for equivalent successful
   coverage with a shorter creation-to-last-finish interval. Leave further
   splits, cache infrastructure and archives outside these tasks. Record
   outstanding authorized fork proof and hand full qualification to Stage 4.
