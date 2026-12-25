# Verification runtime delivery

[Revision 1](../spec.md) preserves caller behavior and the current
checkpoint protocol. Deliver each PR to `verification-engine` from its
current integrated tip under the maintainer's branch instruction. Use
this branch for predecessor checks and combined review. It combines
`spike/platform-console` at `6a024cf58` and `wyrd-vortex` at `293fa6c8a`
in `34f80d56c`, with remote fork pins through `dee7875d7`. Reuse the
[combined source checks](../review.md#combined-source-checks) while the
relevant inputs remain unchanged. Keep each merge usable. Integration
into `main`, confirmation there and packet retirement remain separate.

## Dispatch

Start with 001. Verify the direct path on the integration branch before
dependent rollout. Independent work can be prepared alongside it. Each
row is one proposed PR. The table lists required predecessor merges.

| PR | Result | Requires |
|---|---|---|
| [001](TASK-001-direct-execution.md) | Direct execution and recording in both hosts | — |
| [002](TASK-002-provider-counting.md) | Skald provider estimation | — |
| [003](TASK-003-checkpoint-values.md) | Shared checkpoint conversion | — |
| [004](TASK-004-evaluation-contracts.md) | Block contracts, accounting and pure checks | — |
| [005](TASK-005-drift-judgment.md) | Typed Drift judgment | 004 |
| [006](TASK-006-graph-walk.md) | Isolated graph walk | 004, 005 |
| [007](TASK-007-queued-admission.md) | Acknowledged submission for every origin | 001 |
| [008](TASK-008-claim-state.md) | Live claim state and snapshot drain | 001, 003, 004 |
| [009](TASK-009-scoped-dispatch.md) | Scoped dispatch and lazy Agent binding | 001, 004, 005, 006 |
| [010](TASK-010-session-recovery.md) | Agent session recovery | 008, 009 |
| [011](TASK-011-claim-decisions.md) | Recovery, retry and waiting decisions | 008 |
| [012](TASK-012-claim-operation.md) | One claim through fenced settlement | 006, 007, 010, 011 |
| [013](TASK-013-worker-restart.md) | Supervision and fresh-worker restart | 012 |

- **First assignments.** Pair 001 with 002 if writes are disjoint. 003
  can proceed independently when the workspace files are free. Prefer
  004 once 001 releases the graph and executor imports. Coordinate 003,
  004 and 009 on Cargo manifests, lockfile and Hakari output.
- **Longest chain.** Prioritize 004 → 005 → 006 → 009 → 010 → 012 → 013.
  While 006 moves the graph, disjoint preparation for 009 can proceed.
  Start 009 against the merged evaluator so its Agent tests can use the
  graph and trace source without importing lifecycle.
- **Other work.** 007 can run alongside evaluator work. 008 can run
  alongside Drift scoring. Serialize extensions of the same engine or
  recording contract and edits to shared fixtures. After 008, 011 can
  progress during 010 if the runner and session changes stay separate.
  012 brings the paths together. 013 adds worker supervision and proves
  restart without a second implementation of claim processing.
- Use [delivery scheduling](../../../spec-driven-development.md#delivery-sequence)
  as capacity opens. Recheck actual overlap before assigning work.
  Serialize only the commands contending for a shared Cargo target or
  hosted fixture. All rows, including 002, must land.

## How to verify a slice

Use the observations as checkpoints within the PR. Select [the smallest
covering check](../../../../TESTING.md#which-lane-do-i-run). Reuse valid evidence
and cover related observations in one run. Add only missing proof. Do not create a test for a source move or a second copy of a journey.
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
  In 003 and 004 add only the respective new package to Hakari's `[final-excludes]`
  workspace members. Preserve traversal and all other settings. Regenerate
  with Hakari and run `mise run check:workspace-hack` on affected manifests.
  Use `check:deps` for changed edges and `lint:workspace:governance` for
  new manifests and moved Rust files. For evaluation and history inspect
  `-e normal,build,dev` separately and run the moved tests in isolation.
- **Moved hot paths** — Apply REQ-007 to the changed calls only. Perform
  this check via source/type-level audit (comparing monomorphized calls
  against direct calls to the same concrete implementation for every listed
  cost) and, when reporting enclosing future sizes in bytes, measure
  `std::mem::size_of_val` in `dev:test` on the existing workspace target.
  Do not run `--release` / `--profile release*` builds, benchmarks, or
  throwaway `/tmp` Cargo projects. Account for each PostgreSQL, Scribe,
  object storage and Vault wait against its authorized purpose. No added
  wait, read wave, statement or request. Keep generic work at host calls,
  heavyweight logic concrete and locks outside awaits. Keep shared charges
  with buffers.
- **Every merge** — REQ-010 applies throughout. Update Rust consumers
  and fixtures with each move. Add every operation to both the hosted and
  in-memory implementations with its first consumer. No stubs. Remove
  the old path. No aliases, dual execution, storage changes, new public
  behavior or activation flag.

## Integrated review

After all slices land on `verification-engine`, reconcile the following
evidence once. At final review on `main`, check intervening changes.
Reuse covered results where inputs and execution conditions still match.
Keep these checks with integrated review, without test-only PRs.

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
