# TASK-003 verdict: FIX_REQUIRED

Behavioral acceptance: **FIX_REQUIRED**. TDD compliance: **VIOLATED**.

The scientist's ordinary start/record/end/resume/read journeys work under the existing assertions. Independent review found settled-contract defects in search, recording admission, exact identity, split-batch delivery, and the approved Rust interface, plus bounded public-contract and test-registration corrections. Passing current tests does not cover these counterexamples.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-agent-evidence-context-task-003`.
- Base: `9ab076082308055da7bba61f51460350adfdb175`.
- Candidate: `c1119d57e2fa4e722e08f0fe4c9d801157722bba`, branch `task/verification-agent-evidence-context/TASK-003`.
- Actual review range: `git diff 9ab076082...c1119d57e`; merge base equals the stated base.
- Contract: [approved spec revision 6](../../spec.md), REQ-001–005, REQ-007, REQ-009 and applicable public/read/schema appendices.
- Original task: [TASK-003](../../tasks/TASK-003-experiment-tracking-core.md), including candidate-bound evidence C1–C9 and gate claims. The explicit maintainer review request establishes the subject despite stale `status: proposed` task metadata.
- Governing rules: root AGENTS; nested SQL, docs, Python and TypeScript AGENTS; `changes/spec-driven-development.md`; `TESTING.md`; `agent_docs/{rust,errors,maintainer-style,agent-surfaces}.md`; architecture Experiment, Bifrost tracking-history, and security authorization/tenant/audit sections.

HEAD remained the candidate and tracked source remained unchanged through review. Only this new review directory was written. No CodeGraph index exists. No prior task-review verdict or remediation round was carried forward; convergence assessment is not applicable to this first review.

## Independent assignments

| Reviewer | Boundary and report |
|---|---|
| `behavior-rev` | Full assigned requirements/scenarios, search/query semantics, general implementation/assertion coverage, repository rules not otherwise assigned: [primary report](task-review-behavior.md) |
| `invariant-rev` | Bounded writer admission, periodic delivery, retry identity, Drop/end/drain and recovery: [invariant report](task-review-invariant.md) |
| `domain-rev` | Production SQL/TenantConn/RLS, exact references, storage/schema ownership, security/audit and Scribe durability handoff: [domain report](task-review-domain.md) |
| `repo-rev` | HTTP/MCP/CLI, Rust exports, mechanical SDK projections, docs/generated contracts and structural rules: [repository report](task-review-repo.md) |
| Fresh `ponytail-rev` | Independently checked every proposal, authority, affected consumers, proof strength and complete coverage: [validated ledger](findings-validation.md) |

All selected reports are present. A separate system reviewer was omitted because invariant covers lifecycle recovery and domain covers shared outbox failure propagation. A separate maintainer reviewer was omitted because primary/repository cover owner reuse and structure; no substantial new abstraction requires another boundary assignment. The validator checked these omissions. The orchestrator coordinated execution and artifacts without acting as discovery reviewer or self-validating findings.

## Reconciled acceptance matrix

The validator's source-backed matrix is reconciled here against existing requirement/scenario references. Findings are defined once in the validated ledger; this verdict references them.

| Requirement / original scenario | Implementation and assertion/execution evidence | Result |
|---|---|---|
| REQ-001; scenarios 1 and 3 resume | Tracking/ExperimentRun identity, exact/name start, independent trials, parent and resume assertions; six Rust journeys and all three adapters pass. Approved Rust access/metadata remains absent: FIND-TASK-003-7. | FAIL |
| REQ-002; scenario 3 and scenario 2 final drain | Explicit end, conflict/idempotency and nonblocking Drop assertions pass. Split recording can acknowledge partial delivery and allow successful end: FIND-TASK-003-6. | FAIL |
| REQ-003/004; scenario 4 and typed logging in 1/2 | Shape/range/Int64, retry row counts and parameter immutability have concrete passing assertions. Admission, exact UID and borrowed public batches remain: FIND-TASK-003-4, -5, -7. | FAIL |
| REQ-005; scenario 2 and completeness in 1/4 | Sparse reads, repeated samples, per-series latest, saturation/delivery errors and pending/complete assertions pass. Queue poisoning and partial false acknowledgement remain: FIND-TASK-003-4, -6. | FAIL |
| REQ-007; scenario 5 | Existing small-history AND filters, source/metadata, paging/ranking and foreign-tenant assertions pass. Search completeness, named continuation, any-context predicate and exact UID fail: FIND-TASK-003-1, -2, -3, -5. | FAIL |
| REQ-009 structural ownership/schema; scenarios 1/4/5 | Four fenced built-ins, schema C6, production TenantConn/RLS and metadata-only registration inspected; both migration checks and real journeys pass. Projection tests execute owning SQL/decoder. | PASS |
| REQ-009 delivery with REQ-002/005 | Existing owners reused, but multirow fenced acknowledgement has FIND-TASK-003-6. | FAIL |
| Applicable tenancy, authorization and audit | Principal-derived tenant, actual query capability types, forced RLS and composite FK, canonical permission/audit and protected namespace inspected; negative journeys support covered cases. | PASS |
| Task-owned adapters, SDK projections, docs and structure | Shared handlers and connected journeys, mechanical Card projections and recorded codegen/checks support covered paths. FIND-TASK-003-7, -8, -9 remain. | FAIL |

## Findings and next action

Retained IDs: **FIND-TASK-003-1 through FIND-TASK-003-9**. See [findings-validation.md](findings-validation.md) for source locations, triggers, consequences, independent dispositions and exact correction boundaries.

One cohesive remediation packet is ready: [TASK-003-R1-tracking-integrity.md](TASK-003-R1-tracking-integrity.md). It corrects approved behavior at existing owners; no spec revision is required. Review does not implement the packet or initiate another review.

## Verification and limits

[Independent execution evidence](verification.md) records exact commands and nextest identities: six writer tests, six Rust journeys, six server projection/order tests, and one HTTP, MCP and CLI journey each passed; both migration checks passed. Existing broad gates, redux/schema suite, spec suite and SDK checks remain attributed to the implementation record and were not rerun. No new mutation/fault reproduction or benchmark was performed. Retained defects are independently source-traced; current assertions omit their counterexamples. No added sanctioned-hot-path wait or separate benchmark obligation was established in scoped specialist review.

TDD remains **VIOLATED** for scenarios 2–4 and portions of 5. Later mutations/GREEN executions do not repair that history. Original scenario 1 failure text was not retained. No historical RED or production churn is requested.

The missing guide, server placement of projection tests, rejected authored Experiment summary fields, and exact private final-drain attempt count are not retained blockers. Python/TypeScript recording wrappers, publication conveniences, UI and hardware sampling remain with their assigned later tasks. No source was changed, committed, pushed, merged or deployed.
