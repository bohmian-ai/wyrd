# TASK-006A domain review

## Immutable subject and scope

- Base: `d4750471e86e33d32662802168ccd2a9bf355582`.
- Candidate: `e031fbd110f5b5b4ae8aafcfdaa23ca040825d97`; HEAD remained this commit during inspection.
- Approved contract: `changes/active/verification-workflow-ui/spec.md`, revision 9, principally REQ-022, REQ-014 and AC-015.
- Original task: `tasks/TASK-006A-task-local-input-waits.md`, acceptance entries 3–4.
- Boundary: retained execution inspection, trusted-parent authorization, tenant binding, lifecycle precedence, terminal wait suppression and reads after queue cleanup. Engine scheduling, RunState mutation and format recovery are assigned to the invariant reviewer; public/UI projections are assigned to the primary reviewer.

Read root contributor instructions, `changes/spec-driven-development.md`, `changes/implementation-execution.md`, `agent_docs/{index,rust,maintainer-style}.md`, `TESTING.md`, `crates/wyrd/wyrd-sql/AGENTS.md`, and relevant verification and retained-read sections of `architecture/wyrd-design.md` (including lines 1729–1750, 2143–2154 and 2366–2379) and the security posture's security principles/trust boundaries. No `.codegraph/` directory exists, so source tracing used direct searches and reads. This report changes no reviewed source.

## Source and consumer audit

`VerificationControl::get_execution` (`service.rs:274–305`) still awaits the authorized `retained` read before constructing the public response. Its only new behavior at this boundary copies `retained.input_waits()` into status. The queue projection initializes an empty vector (`wyrd-sql/src/queries/verifier_executions.rs:3409`); it does not store deferred input names in SQL or create a competing durable owner.

`retained` (`service/inspection.rs:530–630`) still opens `registry_tenant_conn(caller.data_tenant_id)`, reads the queue through `&mut TenantConn`, obtains records for that same tenant, and derives exact scopes from registered queue Cards, accepted identity, or trusted direct-result identity. `Permission::executions_read(parent)` is checked before anything returns. Missing/unprovable parents and denied readers receive the existing not-found refusal. A shared Verifier grant cannot substitute for the Repository parent. The new field creates no additional authorization path or definition read.

`records` (`service.rs:1175–1210`) still uses tenant-qualified SYSTEM read authority limited to the six execution tables, carrying the accepted caller/delegation context when serving a caller. `RunState::accepted` (`verification/state.rs:628–640`) propagates unavailable/decode errors instead of returning an empty wait snapshot. `InputResolver::latest_state` reads the latest query-visible checkpoint rather than synthesizing progress. Required retained-read failures remain explicit. No exception or best-effort fallback was added by this change.

`Retained::input_waits` (`inspection.rs:322–331`) uses `open`, which delegates to the existing `execution_status` (`238–264`, `291–320`). Thus a running queue row remains running even when waits exist; a terminal queue status suppresses stale waits immediately, including cancellation and supersession that bypass engine completion. A retained failure likewise supplies its terminal status. Completion still respects the preexisting queue transaction boundary; selected results without a queue row read completed. Reusing `open` for approvals preserves their established pending/expired lifecycle. There is no new IO, lock, database statement, permission decision, or recovery mechanism in this projection.

## Behavioral assertions and evidence assessment

No blocking finding was identified in this boundary. The following are source-backed coverage conclusions, not an independent rerun claim:

| Contract/scenario | Assertions and production path | Assessment |
|---|---|---|
| REQ-022 / task 3: running peer, publication versus consumption, completion | `pg_deferred_evidence.rs::task_input_waits_are_reported_while_an_independent_step_runs` holds real hosted sandbox admission, observes only `measure` invoked, exact `[ci-review{ci}, green{ci}]`, `running` with no parked summary/result, and unchanged waits after publication. Releasing admission yields the same execution completed with a passed result and omitted waits. | Adequate journey assertions. |
| REQ-022 / task 3: retained read after cleanup | That same journey deletes exactly one completed queue row, commits, and reads `completed` with no waits through HTTP. This exercises the accepted-identity path in `retained`, rather than a queue-only fixture. | Adequate journey assertions. |
| REQ-022 / task 3: cancellation and supersession | `cancelling_a_waiting_execution_ends_its_input_waits` first observes waits, cancels through HTTP, and observes none at `cancelled`. `parked_executions_end_by_supersession_and_deadline` observes waits, advances the PR head, observes `pull_request_superseded` and no waits, then publishes to the old head and confirms it stays cancelled. | Adequate journey assertions; terminal queue precedence is real production behavior. |
| REQ-022 / task 3: deadline and partial consumption | `parked_executions_end_by_supersession_and_deadline` observes terminal timeout without a result/waits. `a_resumed_execution_keeps_its_admission_deadline` observes `[green{ci}, linted{lint}]`, consumes only CI to leave `[linted{lint}]`, then observes no waits at timeout and checks elapsed SQL coordination time against original admission. | Adequate journey assertions. |
| REQ-022 / task 3: restart | `a_waiting_execution_finishes_after_a_restart` stops the actual runtime, publishes evidence while stopped, reads unchanged parked waits, restarts runtime and observes the same execution pass with no waits and unchanged charged attempt/version. This is current-format runtime recovery; the invariant reviewer owns older-format decoder coverage. | Adequate current-format recovery assertions. |
| REQ-022 / task 3: access loss | `lost_repository_access_fences_a_parked_execution` observes waits, delivers a GitHub installation-deleted webhook, observes `repository_access_lost` and no waits, then verifies later evidence refuses and execution stays cancelled. | Adequate journey assertions. |
| REQ-014/022 / task 4: parent scope without definition grant | Rust `deferred_evidence.rs:339–370`, Python `test_deferred_evidence.py:142–161` and TS `deferred-evidence.test.ts:136–149` create principals scoped only to Repository `web`, read exact waits, and contrast a shared-Verifier-only reader receiving `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`. The real client/server paths use the unchanged trusted-parent owner above. | Adequate shipped-client negative/positive assertions. |
| REQ-022: tenant isolation and unavailable retained reads | Existing `pg_verification_routes.rs::verification_state_is_tenant_isolated` source asserts another tenant's administrator cannot inspect the execution. The changed projection runs only after that same unchanged tenant-bound/authorized owner succeeds. Required read errors propagate before projection; none are converted to an empty list. | Structural preservation established; this unrelated existing journey was not rerun or claimed as candidate execution evidence. |

The candidate's task acceptance entry 3 records the exact managed-Postgres nextest selector and seven passing server journeys, including the above lifecycle journeys plus `evidence_published_while_its_consumer_runs_reaches_it`. Entry 4 records passing Rust (3), Python (2), TypeScript (2), and MCP (2) focused journeys. I inspected actual assertions and repository dependency boundaries; these are credible candidate-recorded execution results, rather than inferring success from test names. No fresh lifecycle journey was executed by this specialist, to avoid duplicating the recorded focused runs and overlapping shared Cargo work. Root/primary review owns any fresh reruns and final evidence reconciliation.

## Findings and limits

Proposed blockers: **none**. No independent acceptance verdict is issued here; the fresh validator must reconcile this boundary with primary/invariant coverage.

TDD is `NOT_APPLICABLE — maintainer waiver` as explicitly recorded in the approved task/spec. Behavioral proof is assessed separately above.

Skipped: independent reruns of lifecycle, cross-tenant and SDK journeys; relied on candidate-recorded focused execution evidence plus source/assertion inspection. Risk retained from the approved contract: stop old workers before format-6 writers start; no rolling compatibility is provided.
