# CLOSE-001 primary behavior review

## Subject, scope and method

Repository `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001`; candidate/initial and final HEAD `aa3d20f1e16fa4d2d17180d602222824530a9ea3`; base `b857207b502a463b5b922ea3687e615afa54c75b`. Read `git diff b857207b5...aa3d20f1e` directly. Authority is supplied main-worktree SPEC-wyrd-ui-refresh revision 6 and its linked closeout owners; implementation state is claims only.

Read requested main-worktree task-review skill, root and SQL/SDK directory AGENTS, spec-driven workflow, maintainer style, TESTING, Rust/errors/agent-surface guides, applicable product/security authority, and wyrd-ui skill. Consulted CodeGraph first; its path query returned unrelated symbols and omitted the new policy module, so direct reads covered that module. Traced policy/cache/worker/routes, SQL lifecycle and query capability, admission callers, actual SQL/server/TS assertions, changed contract/UI/SDK projections and unchanged transaction/MCP consumers. No candidate/source files changed. No runtime tests, Cargo, formatter or generator executed.

The expected candidate task-evidence copy `changes/active/wyrd-ui-refresh/tasks/CLOSE-001-server-storage-foundations.md` is absent. The supplied main task has detailed execution at ad9efe12c plus then-uncommitted fixes and failed reruns. State describes later remediation merged into this candidate, without complete candidate-bound commands/results. Coordinator has requested newer evidence. This is the first independent acceptance audit, not a remediation review of a prior validated verdict.

Primary owns S1-S4, contract/SDK/UI projections, general repository rules and unassigned seams. Storage-domain owns S6-S9; Gateway-invariant S5; PR/Oracle-system S10-S11 and fifth outbox lane. Delegated rows below require their reports and fresh validation, not another primary opinion.

## Navigation

`wyrd-spec/src/tenant_policy.rs` -> server `components/tenant_policy/routes.rs` -> SQL `tenant_policies.rs` and migration `20261130100000_tenant_policies.sql`. Tenant lifecycle creates policy/schedule rows atomically; protected operator source and tenant source share one effective revision. `TenantPolicies` caches resource rules/snapshot; `PolicyRefresh` measures through `UsageReports`. Gate, Cards declaration, transfer authorization, RUM, Gateway, direct/queued/scheduled/PR verification and hosted File publication consume the decisions. Forced-RLS SQL tests, platform-admin real-server tests and TS usage tests are the actual proof/consumer owners. Retention and Gateway keep existing section writers and advance the same revision.

## Coverage matrix for reconciliation

PASS denotes credible source/assertion coverage of the subclaim, with execution limitations separately retained. UNRESOLVED delegated rows await specialist reconciliation. Existing requirement/scenario references are reused.

| Requirement / scenario | Implementation and assertions inspected | Assessment |
|---|---|---|
| Shared foundation, REQ-018/019/030; S1 | Versioned documents retain TenantPolicyRevision.document; shared Decimal/AccountingPeriod replaces aliases; TS roots and Python authored projections match budget target/action and nullable refusal. `platform_admin_e2e/tenant_policy.rs:107-392` now asserts shared body-size rejection, malformed amounts/no mutation, CAS, protected source preservation; :394-536 covers membership and malformed pricing. TS `usage.test.ts:176-235` now performs typed policy read/write/stale/no-mutation. | FAIL complete versioned-read promise: B1. Earlier S1 assertion gaps are closed in current source; current execution B3. |
| Shared foundation, REQ-018/030/031; S2 | Tenant trigger inserts default policy/schedule in one transaction; protected operator trigger, generated has_budget, WRITE_SQL and live revision/lease predicates preserve lifecycle. `pg_tenant_policies.rs:180,214,309,340,463,553,607,656,760` assert initialization, sources, concurrent winner, expired claims, pricing, member count, deletion. | PASS source/assertion coverage; unchanged prior execution reusable, changed proof B3. |
| Shared foundation, REQ-016/018/030; S3 | `tenant_policy/mod.rs:355-414,578-798`: zero-SQL hits, shared misses, listener/session fencing, bounded pulls/reconcile. `worker.rs:67-136`: only free-slot claims, bounded attempts, bulk publish, failure preserves measurement. Mod units :887-1213 cover decisions/period/LRU/fencing; PG :1241-1518 covers misses/pulls at 1/50, 256 bound, Pending without calculation; worker PG :269,371,435,504,581 covers failure/timeout/batching/concurrency/backlog. Real restart journey `platform_admin_e2e/tenant_policy.rs:550-715` measures budget tenants without incoming requests and follows disable. | PASS source/assertions, current execution B3. No request calculation or lock across usage IO found. Timing constants are structural facts; no demand for slow wall-clock tests. |
| Shared foundation, REQ-012/014/018/030; S4 | Gate native/canonical, Cards after replay, RUM bypass owners, verification direct/queue/scheduler/PR and transfer authorization use shared admission. Publications::path now checks ObjectStorage after stored receipt and before freeze/write, matching current clarification. Existing and new owner assertions cover Reject/report, no refused writes/dispatch, policy administration during exhaustion, accepted completion/File publication/drain. | FAIL supported direct-execution deadline regression B2; changed proof B3. No caller-provided bypass flag found. |
| REQ-018/019; S5 | Gateway-invariant specialist owns actual-attempt target accounting, reporting unknown costs, fallback, reservations/aggregates. Primary confirms SDK fields reach Controls draft/status roundtrip. | UNRESOLVED specialist reconciliation. |
| REQ-014/030; S6 | Storage-domain specialist owns confirmed physical effects, RecordedObjectStore, upload completion, producers, custody, saturation and backend proof. Primary confirms no policy quota in raw recorder. | UNRESOLVED specialist reconciliation. |
| REQ-012-016; S7 | Storage-domain specialist owns corrected unshipped ingress definition, contribution/delivery identity, exclusions, retries and producer accounting. | UNRESOLVED specialist reconciliation. |
| REQ-016/019/030; S8 | Storage-domain specialist owns SQL budgets, native plans, storage-time, monthly pinned prices. TS source now checks absent estimate, priced next month and unknown retained history. | UNRESOLVED specialist reconciliation. |
| REQ-014/030/031; S9 | Storage-domain owns deletion/custody and retention semantics. Primary confirms retention writer advances revision in its tenant transaction and operator source remains separately protected. | UNRESOLVED specialist reconciliation; B1 also affects retention representation. |
| REQ-030; S10 | PR/Oracle-system owns flat writer/registration/consumer and verification independence. Later Observe rewrites explicitly belong to CLOSE-002. | UNRESOLVED specialist reconciliation. |
| REQ-030/disposition; S11 | PR/Oracle-system owns selected sort/pruning/timeout integration and actual assertions. No benchmark required. | UNRESOLVED specialist reconciliation. |
| Applicable repo/generation/UI gates | Server owns behavior; no new Rust/Python usage-read implementation/MCP policy surface, no hardcoded commercial plans, storage reverse dependency or per-call SQL usage ledger. Public errors retain derive-backed family. UI edits preserve stored target/action and display nullable refusal; settings redesign stays CLOSE-003. | FAIL mandatory proof B3. Other broad conclusions need specialist/validator reconciliation. |

## Proposed findings for independent validation

### B1 — INCORRECT: policy document can name a revision that never contained it

**Authority:** spec shared foundation (effective revision/atomic activation); `design/closeout-001-tenant-policy.md` Approved top-level and revision contracts and Operator/tenant composition; task S1/S2.

**Location:** server `components/tenant_policy/routes.rs:102-139` read_policy; :231-244 read_operator_resources. Supporting SQL `tenant_policies.rs:98-102` POLICY_SQL; Gateway service :1421-1431; SQL tenant_conn :105-109 ordinary BEGIN.

**Scenario:** tenant has R1/retention A. Authorized GET reads R1; concurrent authorized retention PUT advances to R2 and commits B before GET reads retention. Expected response is coherent R1/A or R2/B. Actual read_policy commits its policy/Gateway transaction before opening the separate retention transaction, then returns R1/B. Governance/pricing can similarly cross READ COMMITTED statement snapshots; operator GET separately reads revision/resources and retention ceilings without a stable snapshot. No revision retry, lock or common snapshot reconciles this.

**Evidence/consequence:** exact caller/query sequence establishes the interleaving; section writers atomically advance revision with their updates. Existing CAS tests cover writers, not a concurrent document reader. No reproduction executed. The authoritative public policy response misidentifies its version, violating literal clients' version inspection and immutable revision semantics under supported concurrent administration.

**Smallest correction:** existing policy read owner obtains all revision-associated sections coherently, retaining current writers/authorization. Focused real-Postgres forced-interleaving tests for tenant and operator reads should observe old or new coherent state. No new history store, coordinator or public wrapper.

### B2 — REGRESSION: policy cold read escapes direct verification's arrival deadline

**Authority:** task S4 preserves existing entry-owner behavior; AGENTS bounded agent surfaces; supported execute/run_direct contract, MCP descriptor `src/mcp/verification.rs:262-268`, and existing real-server `pg_verification_routes::direct_execution_waits_end_at_the_arrival_deadline` at :1853-1937. This is supported-use regression, not a new product promise.

**Location:** server `components/verification/service.rs:736-743` new state.admit await. Execute :621-641 awaits run_direct without outer timeout; target lookup :688-711 correctly uses timeout_at; generic HTTP edge handoff happens only :758-760. Policy mod :355-375 -> :578-599 -> SQL tenant_policy_entries has no caller deadline.

**Scenario:** valid direct request has a warm Verifier/subject but a cold policy entry (first use/listener reconnect); operator pool/database waits longer than configured verify_timeout. Existing supported fixture sets two seconds. Expected resource-admission wait consumes the same arrival deadline as target/admission/engine work and returns existing execution timeout when it expires. Actual new await sits outside timeout_at(deadline); while pending, engine has not received its deadline. MCP remains pending past it; HTTP is governed by generic edge timeout instead of shorter configured verification deadline. Later policy success only then reaches an already expired engine deadline.

**Evidence/consequence:** diff adds this unbounded await between bounded target resolution and engine. Existing arrival-deadline test stalls process memory, not this new SQL wait. No runtime reproduction executed. Optional policy enforcement regresses the bounded direct journey under normal cold-cache/backpressure and retains reserved staging slots beyond execution budget.

**Smallest correction:** bound this wait at the execution owner using existing arrival deadline and timed-out outcome/error while preserving shared cold-flight behavior. Extend focused real-server deadline proof to stall a cold policy lookup beyond a short deadline, assert timely timeout/no engine dispatch or input/result staging, then recovery. No global timeout layer or new scheduler.

### B3 — EVIDENCE_GAP: available proof does not establish current integration or mandatory UI gate

**Authority:** task Verification owners and commands and S1-S11 runtime proof; task-review Evidence; wyrd-ui Verification explicitly requires `mise run ui:check` for any UI change. Task also requires codegen, tenant isolation, dependency, format and lint checks.

**Location/scenario:** supplied main task Final verification evidence is ad9efe12c plus fixes with failures r01-r04, and r06 final checks not run. State describes later remediation and stopped aa3d20f1e self-check. Candidate task-evidence path is absent. We are accepting aa3d20f1e after material policy/admission/storage/accounting/fixture/outbox changes.

**Expected/missing:** actual assertions need valid candidate/dependency-bound executions and green mandatory gates. Detailed old runs include failures; later accepted-stream descriptions are not full execution proof. In particular task explicitly says UI package unavailable and ui:check not run although UI source/tests changed. TS SDK tests and code inspection do not replace that explicit minimum. Affected fifth-lane and other proof must be reconciled with specialist evidence. Missing record is not itself a production defect.

**Consequence/correction:** correctness of current fixes and mandatory gates is unestablished. Obtain newer evidence, or execute narrow affected owner tests and mandatory gates against immutable candidate with an authorized writable verification copy/external build configuration. Record commands/results, preserve old history, diagnose real failures under existing workflow. Reuse valid unaffected prior proof; no production changes without a demonstrated code defect, no broad redundant suites/frontend redesign.

## Limits and non-findings

No speculative nested verifier-capture finding: governing flow exempts already-admitted captures, while current clarification separately admits each new File publication. A second raw-recorder policy check would conflict with accepted-work draining. Deferred Observe/Usage page rewrites belong to CLOSE-002/003. No optional style changes, rule-count caps, new history or SDK/MCP surface are proposed.

Fresh validation must confirm/revise/reject B1-B3, reconcile all delegated coverage and newer evidence. Primary does not assign stable FIND IDs or final verdict. Final HEAD rechecked as the candidate. Reports only, no candidate edits.
