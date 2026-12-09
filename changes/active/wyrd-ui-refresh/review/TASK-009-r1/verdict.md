# TASK-009 review verdict

FIX_REQUIRED

## Immutable subject and authority

- Base: `0fcf7c6daae6c28d482b2894379af68d754213e8`.
- Candidate: `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`, detached review checkout.
- Cumulative range: `git diff 0fcf7c6da e3fb240b8`.
- Approved contract: `changes/active/wyrd-ui-refresh/spec.md`, revision 4, REQ-031.
- Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md`.
- First review; no prior closure or convergence assessment and no integrated predecessors.

Authority applied: current review instructions; root and applicable nested AGENTS.md;
the maintainer-designated revised wyrd-task-review skill, TESTING.md,
changes/implementation-execution.md and changes/spec-driven-development.md in the
wyrd-ui-refresh worktree; packet implementation-plan.md including Orchestrator
decisions and Maintainer hard rules; architecture/README.md, Bifrost Forge
fencing/retention/cleanup, wyrd-design Coordination clock and security posture;
agent_docs guides and the local wyrd-ui skill. Required behavioral proof governs;
historical per-scenario TDD order is not a gate.

## Independent boundary assignments

- Primary behavior review: requirements, scenarios, typed contracts, HTTP,
  authorization/audit, CLI, generated projections and remaining repository rules.
  Record: `task-review-behavior.md`.
- Domain review: SQL tenancy/persistence, Forge selection, claim/fence,
  concurrency, custody, recovery and reclamation. Record: `task-review-domain.md`.
- UI review: Settings/BFF, approved visual reference, browser assertions and
  independent per-load/per-interaction query audit. Record: `task-review-ui.md`.
- Fresh validation independently checked coverage and every proposal against
  source, callers and dependencies. Record: `findings-validation.md`.

Separate invariant/system reviews would duplicate the domain boundary; separate
repo/maintainer reviews are unnecessary because the primary covers rules and owner
reuse, with domain/UI covering their concrete seams. Validation found no missing
material expertise or coverage. No validator-originated finding requires another
independent check.

## Reconciled acceptance matrix

All rows map to REQ-031 and applicable repository invariants. Test paths below
are relative to their owning crate; supplied execution results remain current
as described under verification limits.

| Scenario | Implementation and assertions/evidence | Status |
|---|---|---|
| S01a | Server expiration handlers and tenant policy SQL; wyrd-testing server/expiration.rs compares durable policy including timestamp after restart and unchanged published files. vala-sql pg_table_expiration.rs checks persistence/RLS. | PASS |
| S01b | Declaration validation, permission/audit owner, HTTP handlers, CLI and Settings actions; actual HTTP/CLI/browser assertions check stable refusals and unchanged policy, tenant isolation and audit decisions. Generic minimum/default/deployment tests cover this owner; consumer bindings belong to TASK-004/006/007/008. | PASS |
| S02a | forge/expiration.rs and partition layout resolution; redux forge/partition_expiry.rs asserts exact daily/hourly/spec/dimension survivors, tenant isolation and metadata-only deletion. Host-time destructive eligibility violates the coordination clock invariant: FIND-TASK-009-2. | FAIL |
| S02b | Worker expiration dispatch and existing snapshot/object cleanup; redux integration asserts custody and reader-window retention/reclamation under one leader, plus pre-dispatch policy revalidation. Lost-fence publication and post-removal turnover remain incorrect: FIND-TASK-009-1 and FIND-TASK-009-3. | FAIL |
| S03a | wyrd-testing Forge partition_expiry.rs drives real HTTP policy and production maintenance while an admitted append is held; query completes, another tenant is unchanged, released append ACKs and reads back, denial is audited. UI/CLI journeys use the same actual durable policy owner. This normal-operation proof does not close S02b failure paths. | PASS |
| S03b | Durable operator discovery, maintenance schedule and declaration resolver; redux integration proves turnover before removal and late promotion. It misses turnover after removal with protected old snapshots; membership is lost. Host-time cutoff also violates authority: FIND-TASK-009-3 and FIND-TASK-009-2. | FAIL |

## Mock and query audit

The mock has no expiration page. The explicit maintainer ruling substitutes the
Secrets list pattern with policy/effective horizon and inline set/clear. Source
comparison and all four supplied light/dark, 1280/390 screenshots support the UI
report; no unruled difference was found.

The added expiration route issues one policy inventory SELECT per load. Successful
set/clear plus native reload issues a registration SELECT, one mutation and one
inventory SELECT: three policy data statements. Tenant binding and transaction
control are separately counted in task-review-ui.md. The touched Settings shell
adds navigation only and no Bifrost read. No OLAP query, N+1, duplicate/combinable
read, missing tenant predicate, application aggregate or serial independent read
was found. Event-time pruning and aggregate exactness do not apply to the policy
inventory. A real browser regression pins one inventory request and no query
request for navigation/direct load; interaction counts were independently traced.

## Validated findings and correction

`findings-validation.md` contains the complete retained findings and independent
confirmation: FIND-TASK-009-1, FIND-TASK-009-2 and FIND-TASK-009-3. These are
implementation defects under settled authority, not setup failures or requests
for new product behavior. Remediation is
`TASK-009-R1-expiration-authority-and-recovery.md` in this directory.

## Verification limits and integrity

Supplied focused execution and format/lint/codegen/boundary/UI results at
`766ac1f47` remain applicable: its diff to the candidate changes only task evidence
Markdown. Actual assertions were inspected; mutation claims were not rerun.
The independent Rust attempt reached Cargo after relocating mise state to /tmp,
then failed on the supplied warm cache's read-only build lock; no test ran.
UI runtime probes were limited by mise trust-state permissions. These limits
are not product findings. The three findings are independently source-proven.

The cumulative diff passes `git diff --check`. No benchmark was requested or run.
No production/test source, task evidence or Git identity was changed; only review
records were written. No commit or push was performed. Final checks confirmed
HEAD remains the candidate, the tracked worktree diff is empty, and all six
untracked files are the reports/remediation in this review directory. The records
contain no hyperlinks or attribution.
