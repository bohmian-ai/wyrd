# TASK-006A review subject

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-workflow-ui-resume`.
- Base (excluded): `d4750471e86e33d32662802168ccd2a9bf355582`.
- Candidate: `e031fbd110f5b5b4ae8aafcfdaa23ca040825d97`.
- Source comparison: `git diff d4750471e86e33d32662802168ccd2a9bf355582...e031fbd110f5b5b4ae8aafcfdaa23ca040825d97`.
- Approved contract: `changes/active/verification-workflow-ui/spec.md`, revision 9; original task: `tasks/TASK-006A-task-local-input-waits.md`.
- First TASK-006A review, separate from TASK-006 remediation. Review artifacts only; candidate source remains immutable.

## Navigation

`InputWait` / `VerificationExecutionState` in `wyrd-spec` define the wire contract; `ExecutionState` defines recoverable format 6. `Engine::drive` / `waited` publish through `Checkpoints::waits`; server `RunState` retains through its existing fenced writer. `Retained` inspection projects state under current parent authorization. Rust client re-exports, authored Python stubs and generated TypeScript types carry status to existing consumers. UI `executionStates` and `VerificationExecution.svelte` render reported waits. Engine/RunState/format unit owners, seven deferred-evidence server journeys, shipped SDK/MCP journeys and TASK-006 UI journeys supply evidence.

No `.codegraph/` directory exists, so CodeGraph was skipped under root instructions. Implementation execution results are recorded in the candidate task. Review reruns are distinguished in reviewer reports and the verdict.

## Review assignments

- `behavior-rev`: complete assigned requirement coverage, UI, public contracts, SDK/MCP/CLI consumers, assertions and unassigned repository rules.
- `invariant-rev`: engine readiness, snapshots, consumption, writer fencing, recoverable state formats, terminal state and source-based hot-path wait audit.
- `domain-rev`: retained inspection, current parent authorization, tenancy, lifecycle/recovery and public terminal projection.
- A fresh `ponytail-rev` validates these reports, source, proof and coverage before the verdict.

Selected specialists cover the materially affected state/lifecycle and security/persistence boundaries. Primary plus these specialists cover the cross-tier change; separate repo, maintainer and system reviewers would duplicate those assignments. No new orchestration owner, migration, dependency or process topology is proposed. Benchmarks are excluded by current AGENTS/task instructions; historical memory cannot override that exclusion.
