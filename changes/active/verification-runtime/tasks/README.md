# Verification runtime tasks

[Approved revision 1](../spec.md) preserves caller behavior and today's
checkpoint protocol. Follow [initiative preparation](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
in the separate combined worktree. Record the remediated console and
latest committed Vortex revisions and combined tree. Land actual prerequisites
through their owners. Deliver each slice from current `main`.

Start with 001 and verify it on trunk before rollout. The table lists
only implementation inputs. Independent work can be prepared alongside
001. Confirm merged predecessors before starting their consumers.
Serialize changes to shared interfaces, fixtures, manifests and generated
files. Parallelize only disjoint work in isolated worktrees. Keep one live owner at every step.

| PR | Outcome | Uses |
|---|---|---|
| [001](TASK-001-direct-assert.md) | Run a direct Assert through one engine in both hosts | — |
| [002](TASK-002-provider-counting.md) | Move token estimation to Skald providers | — |
| [003](TASK-003-checkpoint-values.md) | Use one checkpoint decoder for reclaim and inspection | — |
| [004](TASK-004-block-accounting.md) | Share one attempt ledger across the graph and executors | — |
| [005](TASK-005-direct-custody.md) | Reserve and transfer the direct recording once | 001 |
| [006](TASK-006-manual-submission.md) | Hand off a manual submission after its own receipt | 001 |
| [007](TASK-007-scheduled-handoff.md) | Submit schedule and group occurrences through the engine | 006 |
| [008](TASK-008-pull-request-handoff.md) | Preserve pull request reservations through submission | 006 |
| [009](TASK-009-native-judgment.md) | Use the evaluator for native assertions and operators | 004 |
| [010](TASK-010-drift-judgment.md) | Judge Drift without putting Arrow in evaluation | 004 |
| [011](TASK-011-evidence-access.md) | Validate citations against the admitted originals | 004 |
| [012](TASK-012-checkpoint-callbacks.md) | Apply graph transitions without awaiting storage | 004 |
| [013](TASK-013-graph-walk.md) | Run both modes through the isolated graph | 009, 010, 011, 012 |
| [014](TASK-014-agent-binding.md) | Construct the Agent on first use inside Vala | 001, 009, 011 |
| [015](TASK-015-execution-dispatch.md) | Use one scoped dispatcher for direct and queued work | 010, 014 |
| [016](TASK-016-live-state.md) | Keep each claim’s live transitions in Vala | 003, 012 |
| [017](TASK-017-session-recovery.md) | Resume Agent turns from the accepted compaction | 014, 016 |
| [018](TASK-018-snapshot-drain.md) | Coalesce progress behind one acknowledged snapshot | 016 |
| [019](TASK-019-claim-recovery.md) | Choose the starting state for a claimed execution | 016 |
| [020](TASK-020-retry-decision.md) | Classify graph failures and spend retries once | 004 |
| [021](TASK-021-wait-resumption.md) | Resume a parked execution without losing a wake | 016, 020 |
| [022](TASK-022-terminal-replay.md) | Deliver a recorded outcome without judging again | 018, 019 |
| [023](TASK-023-claim-operation.md) | Run the hosted claim through one Vala operation | 006, 013, 015, 017, 021, 022 |
| [024](TASK-024-host-worker.md) | Supervise the Vala worker with the existing host loop | 023 |
| [025](TASK-025-in-memory-restart.md) | Resume queued work with only stored values | 024 |

## How to verify a slice

Aim for 30 minutes including the focused check with a warm build. Ranges
estimate handwritten changes, excluding moves. The graph move (013) and
fresh worker proof (025) carry the most timing uncertainty. Keep the
owner, its first caller and the observation together. If a smaller safe
outcome emerges during delivery, return that scope to planning.

Use [the smallest covering check](../../../../TESTING.md#which-lane-do-i-run).
Each acceptance list describes observations. Reuse equivalent evidence,
including a covering run. Add only the missing observation where it can
fail. Do not create a test for a source move or a second copy of a journey.
Run affected journeys when their behavior changes. No skipped or empty
selections, simulated successful journeys or missing services.

- **Library** — `mise run dev:test -- <package> '<filter>'` on the named
  owner. Use focused formatting and `mise run dev:lint -- <package>`.
  For compile-only consumers use `mise run dev:check -- <package>`.
- **Agent integration** — Select the moved `blocks_agent` cases through
  `mise exec -- cargo nextest run --locked -p <owner> --test integration --no-tests=fail -E '<filter>'`.
  Use the resulting package and module names. A library run misses this binary.
- **Hosted** — `mise run dev:journey -- server_verification '<filter>'`
  with the managed server, PostgreSQL and real Scribe. Use
  `server_registry` for GitHub. Confirm [named tests](../../../../TESTING.md#named-tests)
  in the actual target after moves. Links identify the original owner.
- **Changed dependencies** — Check the affected normal tree against
  REQ-009 with `mise exec -- cargo tree --locked -p <package> -e normal`.
  For 003 and 004 add only the new package to Hakari's `[final-excludes]`
  workspace members. Preserve traversal and all other settings. Regenerate
  with Hakari and run `mise run check:workspace-hack` on affected manifests.
  Use `check:deps` for changed edges and `lint:workspace:governance` for
  new manifests and moved Rust files. For evaluation and history inspect
  `-e normal,build,dev` separately and run the moved tests in isolation.
- **Moved hot paths** — Apply REQ-007 to the changed calls only. Compare
  optimized calls with direct calls to the same concrete implementation
  for every listed cost. Report enclosing future sizes in bytes for
  diagnosis. Account for each PostgreSQL, Scribe, object storage and
  Vault wait against its authorized purpose. No added wait, read wave,
  statement or request. Keep generic work at host calls, heavyweight logic
  concrete and locks outside awaits. Keep shared charges with buffers.
- **Every merge** — REQ-010 applies throughout. Update Rust consumers
  and fixtures with each move. Add every operation to both the hosted and
  in-memory implementations with its first consumer. No stubs. Remove
  the old path. No aliases, dual execution, storage changes, new public behavior or activation flag.

## Integrated review

On merged `main` after all branches land, reconcile the following evidence
once. Reuse covered results where inputs and execution conditions still
match. These checks require the combined result. They create no additional
implementation dependencies or test-only PRs.

**Build isolation (REQ-008, REQ-009).** Verify all four normal trees and
the two isolated test graphs against the spec. With provider, evaluation
and history selected together, warm the build and change only the private
estimator as in `76348562a`. Keep toolchain, profile, features and cache
fixed. Inspect actual Cargo units. Providers must rebuild while both
contract crates, evaluation and history stay fresh. Revert only the
diagnostic edit. Separately capture one ordinary [server build](../../../../mise.toml#L1366-L1380)
compiling the affected units. Add `--timings` locally to the owning
`build:server` invocation only for this run. Report rebuilt units,
feature variants and work waiting on the host. Investigate expensive
generic host code. Cached units give no timing evidence.

**Authority and surfaces (REQ-001, REQ-002, REQ-006, REQ-010).** Follow
both modes through one process engine. Keep enforcement in the host.
Reuse [protected calls](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_artifacts.rs#L1024),
Python `call_tool`, [live source revocation](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_compaction.rs#L2240)
and [receipt replay](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work.rs#L2524).
Verify accepted grants across retry, new grants only on later admissions,
independent principal cancellation, no SYSTEM elevation, asynchronous audit
and zero upstream calls on denial. Check the exact accepted File receipt
on reclaim and reject a different File with the same digest. Preserve tenant, workspace and evidence
isolation. Reuse affected direct, orchestration and durable journeys on
HTTP, [the three SDKs](../../../../TESTING.md#sdks),
[CLI](../../../../crates/wyrd/wyrd-cli/tests/github_journey.rs) and
[MCP](../../../../crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs)
with their managed fixtures and existing error codes.

**Queue and recovery (REQ-003–005, REQ-007).** Use [existing runtime journeys](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs)
for each origin's own receipt, tenant fairness, bounded claims, lease
fencing, group commit retries, wakeups, trace and phase attribution.
Verify committed outcomes alone drive dispatch. Reconcile fresh-engine
recovery with actual hosted checkpoint and terminal replay evidence.
Preserve the existing limitation on hidden newer revisions.

No repository-wide suite, new baseline or verification benchmark in this
change. Comparative build targets remain at initiative closeout.
