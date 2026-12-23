# UIPERF-VERIFY focused remediation review

Verdict: FIX_REQUIRED

## Immutable subject and scope

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-verify-r1.
- Candidate: a73ac57124541796a19e4a798a2ed653b3975fe0, detached and unchanged.
- Base: 92a1d81fe7c6b4113941414f2a6420aa9f5dfa29.
- Specification: SPEC-wyrd-ui-refresh revision 6, approved; original task/evidence: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
- Scope: UIPERF-UNOWNED-3, -4, -5, -11, -12, Verify-label part of -16, FIND-UIPERF-UNOWNED-2, and the maintainer verifier_ref ruling. Full list/discovery composition under -16 is excluded.

The direct remediation comparison is git diff 92a1d81fe a73ac5712. It includes merged work not owned by this branch. Ownership was narrowed with git log --no-merges a73ac5712 ^change/wyrd-ui-refresh ^f6d660ef2 and each selected patch. The seven reviewed own commits are 792b9043e87d239c844e5f33f1b9b3559ddb2ace, 898907b00cff6d778137c2a243c97d95aafdcebd, 3b8435b65f091f3a7ef029e373008ee00fd0182b, 175cef55a047a27bff435cbd72c9461fcdc4b8a3, c0656a7c59498685a44e17523b16a191cdfa54e4, 0ce2116deb432eac8afca23f909b811e6ce684d0, and a65c4c49c2021882d57525eac9348fbb1afbc0db. Their changes were read together in the candidate; inherited UNOWNED/change-branch fixes were not reviewed as this task's work.

Authority: current maintainer request; root and affected SQL/Python/TypeScript AGENTS.md; revised task-review skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md; changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md; spec revision 6; implementation-plan.md hard rule 2 and Verifier labels ruling; review/ui-performance-audit/UNOWNED.md; architecture/bifrost-design.md managed verification records; architecture/wyrd-design.md verification inspection surfaces; architecture/wyrd-security-posture.md tenant and read-authority boundaries.

## Independent coverage

The remediation reviewer owned prior closure, UI callers/consumers, assertions, measurements and evidence reconciliation. A separate domain reviewer owned record producers, SQL/Bifrost pruning, indexes, tenant/read authority, contracts and shipped projections. Each retained issue was independently crosschecked; findings-validation.md records the reconciliation. These boundaries need separate domain expertise because inspection spans SQL, retained Bifrost records and SDK/MCP contracts. No separate lifecycle/system/abstraction specialist was selected: no new coordination, storage lifecycle, recovery mechanism or framework was introduced. The remediation reviewer retained proportionality and remaining repository-rule coverage. There is no missing selected report; only the three requested records are written.

Navigation map: execution.ts -> verification.inspect_execution -> VerificationService::inspect/retained -> InputResolver and VerifierExecutionQueue; observe.ts -> reviewSetsSql and execution population -> Oracle-managed verification tables; support.ts/Repository routes -> row reference consumers; ResultPayloadBuilder and ExecutionInput -> Bifrost schemas; wyrd-spec inspection contract -> Rust client, SDKs and MCP. Shared StatementCapture and existing UI/runtime/SDK journeys own the proof.

## Reconciled matrix

| Existing requirement / scenario | Implementation and inspected proof | Result |
|---|---|---|
| UNOWNED-3: set-based 1/50/51 member pages, missing/denied rows, continuation | execution.ts:121-189 asks one input page; InputResolver::members and queue set read avoid per-row inspections. ui-library.test.ts:2951-3064 pins one inspection plus definition and cursor. Runtime group_inspection_reads_members_in_fixed_statements checks membership and equal costs but not exact/nonzero budgets; focused execution evidence absent. | FAIL: FIND-UIPERF-VERIFY-1 |
| UNOWNED-4: one authorized snapshot, requested sections once, cold table identities batched | inspection.rs:858 reuses retained snapshot; UI pins section selections and refusal gating. records batches six FQNs, but still issues standalone SYSTEM lookup every read. No exact snapshot/cold-path count evidence. | FAIL: UNOWNED-4; FIND-UIPERF-VERIFY-1 |
| UNOWNED-5: bounded history/member read, old pins, exact sets/membership and pruning | observe.ts:1742-1835 groups before LIMIT and composes member summaries; mocks preserve old/missing pins. All-time input scan, broad inputs projection and unproved joined pruning remain. | FAIL: UNOWNED-5 |
| UNOWNED-12: latest 30 selected-requirement scores, old windows and both-side pruning | inputs.rs:502 limits result identities before output join and returns narrow DriftPoint, but fetches full output and filters requirements in Rust. Older-scan and joined-output pruning proof absent. | FAIL: UNOWNED-12 |
| UNOWNED-11; Verify labels in -16; FIND-UIPERF-UNOWNED-2 | support.ts, execution population, Repository activity and review-set queries read verifier_ref labels; old UID lookup helper/maps deleted. ui-pages.test.ts:908 pins only Bifrost queries and exact labels; list labels no longer depend on discovery rank. Existing definition Card wave renders graph/spec. | PASS structurally; scoped live evidence remains in FIND-UIPERF-VERIFY-1 |
| Maintainer verifier_ref producer and no migration | ResultPayloadBuilder, direct/queued/admission/scheduled/group/refusal paths use loaded/resolved Card identity; results and execution_inputs schemas carry field; architecture/bifrost-design.md:2380 documents server ownership. No migration/backfill required. | PASS structurally |
| Maintainer verifier_ref contract and shipped projections | Dynamic Bifrost surfaces carry the field and inspection ships HTTP/Rust/Python/TS/MCP, but no owning result/input verifier_ref contract exists in wyrd-spec. | FAIL: maintainer contract ruling |
| Tenant scope, bounds/indexes, permission/audit/durability preservation | New SQL uses TenantConn/RLS; queue lookup uses execution PK, dispatch lookup existing tenant/execution/operator index; table resolution uses tenant/FQN unique index. Trusted-parent authorization, requested sensitive details and existing audit boundaries retained. No regression established. Bifrost history bounds remain failures above. | PASS for inspected invariants; live negative-path evidence incomplete |
| Conventional fix and contract/error/rustdoc rules | Existing service/queue/InputResolver owners reused, typed inspection in wyrd-spec with WyrdError routes and documented fallible methods; no new cache/materialized view/framework. Generated check passes. Missing reference contract remains isolated above. | PASS except retained contract violation |
| Mandatory counts, waves and median-latency table | Task contains only stale UNOWNED evidence and unrelated ea8f60ea1 measurements; no UIPERF-VERIFY section or applicable measurements/dispute. | FAIL: FIND-UIPERF-VERIFY-1 |

PostgreSQL index authorities: crates/wyrd/wyrd-sql/migrations/20260601000029_verifier_runs.sql defines the execution identity and dispatch tenant/run/operator expression index (line 206); 20261016000000_verifier_executions.sql renames run_id to execution_id (line 84). crates/vala/vala-sql/migrations/20260619000001_olap_minimal.sql:25 supplies unique tenant/FQN identity for the bounded six-name set read. No new migration was needed for those accesses. Daily verification partitions and identity Blooms are Bifrost layout mechanisms; they do not prove the retained history scans prunable.

## Evidence and limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-verify-r1-checks.log ends with exit 0 and supports workspace Clippy, UI checks/tests and codegen parity. It does not establish focused Postgres/Bifrost/SDK/MCP journeys or latency measurements. Review did not rerun those: mise exec -- docker info failed permission denied on unix:///home/thorrester/.config/colima/default/docker.sock. Source/assertion inspection and the supplied results were used honestly. No benchmark or synthetic load was run. Only review records were edited; source/tests, commits, pushes and Git configuration were untouched.

Prior label finding FIND-UIPERF-UNOWNED-2 is closed by the new row-owned labels, with no UID-label lookup substituted. The original performance findings have partial conventional fixes but remain incomplete for the validated causes above. This is the first focused UIPERF-VERIFY remediation review, not two failed rounds of this candidate. No measured dispute was supplied. Next bounded work: UIPERF-VERIFY-R1-close-history-and-proof.md, preserving these successful changes and fixing only the retained gaps.
