# Gateway invariant review — CLOSE-001 r1

Subject: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001`, base `b857207b5`, candidate `aa3d20f1e16fa4d2d17180d602222824530a9ea3`; inspected `git diff b857207b5...aa3d20f1e`. HEAD matched at entry and after inspection; source was not modified.

Scope: S5 and Gateway resource-admission/capture/batch seams. Authority: approved main-worktree spec revision 6 REQ-018/019 and shared policy foundation; `design/closeout-001-tenant-policy.md` (Approved shared primitives and Gateway changes), `closeout-001-tenant-policy-flow.md` (Existing Gateway accounting remains separate; Critical integration boundaries); candidate `architecture/wyrd-design.md` Gateway quota/pricing/status. Read applicable root, SQL and SDK AGENTS, workflow, testing and maintainer/Rust/error/surface guides. State/task execution records were treated as claims. CodeGraph was used before tracing source.

## Navigation and implementation coverage

- `wyrd-spec/src/gateway/policy.rs::GatewayBudget` adds required target, shared period/decimal and default AllowAndReport. Validation keys duplicates by subject/target/period, retains one active currency and positive Gateway budgets. Python authored exports/stubs and generated TS projections carry these fields. UI draft serialization preserves stored target/action; complete settings UX belongs to CLOSE-003.
- `gateway/ledger.rs::GatewayLedger::admit` filters budgets by tenant/principal/role, narrows candidates against targeted Reject budgets and independent UnknownCostPolicy, reserves applicable exposure, and retries with a strictly smaller plan after an exhausted target. Refusals charge nothing. `Accounted::new` prices actual billable attempts by reservation target, releases undispatched exposure, conservatively keeps unknown Reject reservations and charges report-only budgets only for known attempts. Logical call totals sum attempts once.
- `gateway/usage.rs::GatewayUsage` changes local reservations/spend under one owner lock. Keys include subject, target and period. Existing background publication writes per-server absolute aggregates; no new per-call ledger or foreground accounting wait. The SQL migration/queries preserve TenantConn/RLS and target-aware grouping/conflicts. Existing arithmetic is reused.
- `gateway/invocation.rs::admit_resources` checks standalone new calls and upload/create batch work before charging/dispatch; payload policy adds ObjectStorage. Retrieval/cancellation/file reads/deletion remain available. Capture writes through recorded storage after answering; identical stored bytes create no new physical-write fact. The storage specialist owns recording durability/failure semantics.
- `GatewayAdministration::replace_governance` advances shared tenant-policy revision in the same transaction. Refused price changes do not advance it. Quotas expose targets and null refusal_code for report-only budgets; SDK/UI projections match.

## Behavioral proof inspected

| Requirement / scenario | Assertions inspected | Assessment |
|---|---|---|
| S5 targeted actual attempts/fallback; REQ-018/019 | `pg_invocation_tests.rs:2019` checks warm zero statements, billed failure/fallback totals, exhausted-target removal before dispatch, and known cost after unbounded admission. | Credible implementation/assertions; execution limits below. |
| S5 subject/target variants and nonmatching subjects | `pg_invocation_tests.rs:2145` asserts all nine Tenant/Principal/Role × All/Deployment/Model totals and excludes another principal/role. | Prior coverage gap closed in source. |
| S5 unknown cost and independent UnknownCostPolicy | `pg_invocation_tests.rs:2238` checks absent captured cost, zero known spend for an unknown attempt, only 0.0006 for a priced fallback, and independent Reject filtering with only report-only budgets. `ledger.rs:380–411` is the corresponding owner correction. | Prior source gap closed. No new persisted unknown marker is required. |
| S5 aggregate synchronization | `usage.rs` action/target unit assertions; `pg_gateway_usage::gateway_budget_spend_targets_are_independent`; existing retry/remote-update and reservation tests remain connected to production owner. | Structural/data-boundary coverage credible. |
| S5 actual provider path | `wyrd-testing/tests/gateway/resilience.rs::gateway_budgets_fall_back_and_report_per_target` sends HTTP to a booted server/mock upstream and checks dispatched path, All/target totals and refusal codes. | Required boundary exists; earlier execution claim predates final candidate. |
| S4 Gateway accepted/new work | `pg_invocation_tests.rs:1240` refuses new work without dispatch and lets accepted nested verification/fallback drain; `:1309` checks ingress/storage refusal and accepted captured inventory. Batch test around `:4025–4180` keeps retrieval/cancel while refusing new upload/create. | Assigned entry seam covered; primary owns overall verification producer coverage. |
| Shared lifecycle | `pg_administration_tests.rs:1241–1350` checks persisted revision on save/refused mutation/deletion. | Correct transaction coupling; no independent activation stream. |
| Fixture failure diagnoses | Gateway `test_state` calls `fresh_runtime_handles`; serving starts policy listener; warm waits through policy owner. Lane-wait expiry explicitly warms policy because earlier nested calls skip it. | Source matches pool-exhaustion/cold-cache diagnoses; no weakened assertion found. |

## Proposed finding GW-DOC-1

Classification: **INCORRECT**, mandatory owning-contract documentation correction.

Authority: approved spec REQ-019 explicitly admits unpriced routes under AllowAndReport while preserving independent UnknownCostPolicy. Task S1 requires updated owning architecture definitions; root AGENTS Authority requires contradictions be fixed at their owner.

Location: `architecture/wyrd-design.md:1243–1245`, Gateway pricing and status: “A call with no usable price keeps a null cost, never zero; budget-covered or `reject` work without one is refused before dispatch.” The new paragraph at `:1303–1309` correctly states the narrower Reject-budget/UnknownCostPolicy rule.

Starting condition/trigger: a tenant has only an AllowAndReport spending budget with allow_unpriced and invokes an unpriced model. Approved behavior is admission with unknown cost unless another rejection rule applies. The stale normative sentence says budget-covered unpriced work is refused. Runtime `ledger.rs:542–553` and the unknown-cost test implement the approved behavior.

Consequence: the architecture owner retains incompatible instructions for an explicitly supported changed behavior. This is a documentation defect, not a claim that runtime admission is wrong or that the spec needs revision.

Smallest correction: narrow the stale sentence to work covered by a rejecting budget or UnknownCostPolicy::Reject. Content inspection against REQ-019 and the existing new paragraph closes it; no production change/new runtime test is needed.

## Verification limits and seam for primary coverage

No runtime command was executed by this specialist, per coordinator instruction to coordinate Cargo work and preserve the source. The available main task execution record describes `ad9efe12c` plus then-uncommitted fixes, including failures. Main state later claims the revised stream passed 149/149 but provides no exact final-candidate command/output. The user-described candidate evidence task copy is absent. Assertions establish coverage design, not final execution success. Coordinator/validator must reconcile subsequently supplied proof; missing proof is not itself a runtime defect.

Nested verification Gateway calls skip resource re-admission as accepted work (`invocation.rs:848–850`), while original verification admission checks BifrostIngress. The stale task S4 open item mentioned nested payload capture; the maintainer's later File decision applies specifically to new File publication. The primary reviewer was asked to assess complete ObjectStorage coverage against accepted-work exemptions. This specialist does not infer a new admission boundary or retain an unsupported finding from that observation.

No supported-use Gateway implementation defect was identified within this scope. GW-DOC-1 is pending independent validation. No optional style/refactoring work is proposed.
