# TASK-008 r1 verdict

FIX_REQUIRED

## Immutable subject

- Review checkout: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r1, detached.
- Base: 7a875f1fb6175e4e5a22abfa48f640a7895b157f.
- Candidate: fbd2d725663449ade9a33256917d9b1b27e1b25c.
- Range: git diff 7a875f1fb fbd2d7256, the cumulative task diff after its predecessor merge.
- Task branch identity: task/wyrd-ui-refresh/TASK-008.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
- Approved authority: spec.md revision 4. Historical task revision/TDD wording does not override it or the current workflow. Change Requests are excluded.
- Integrated context: TASK-001, 003, 004, 005, 006, 007 except S03b, and 009.

This is the first full task review, with no prior finding closure or remediation convergence assessment. Production source and tests remained immutable. Only records in this review directory were written; no commit, push or Git identity change was performed.

## Authority and independent boundaries

Applied root and relevant nested AGENTS.md; the approved spec and original task; agent_docs maintainer-style, Rust, error and surface guidance; owning Browser RUM, Bifrost/storage/attribution and security sections; and the wyrd-ui skill/brand authority. The following maintainer-worktree files superseded checkout workflow copies:

- /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md
- /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/TESTING.md
- /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/implementation-execution.md
- /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/spec-driven-development.md
- /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/implementation-plan.md

The current plan's Orchestrator decisions and 2026-11-25 hard rules governed query review, proportionality and behavioral proof. Under its 2026-11-26 ruling, no approved RUM mock exists: Browser is assessed against the approved existing idioms and spec. No historical RED, per-scenario execution order, benchmark or extra coordination guarantee was demanded.

| Independent assignment | Boundary and completed record |
| --- | --- |
| behavior-rev | Full requirement/scenario and public-surface coverage, clients/CLI, assertions, repository rules and maintainability; task-review-behavior.md |
| domain-rev | Tenancy/authorization, persistent claims, Scribe, source custody/resolution/expiry, shared accounting, SQL reads and waits; task-review-domain.md |
| UI/browser specialist | Browser-safe collector, host lifecycle, instrumentation, real relay consumer path, explorer/idioms, responsive/mode evidence and route reads; task-review-ui-browser.md |
| ponytail-rev | Fresh independent requirement/proof reconciliation and validation of every retained proposal; findings-validation.md |

Separate invariant/system/repo/maintainer reviewers were omitted because the primary and selected specialists cover those affected responsibilities: receipt/ingest lifecycle, storage failure propagation, shared projections and owner shape. No material boundary or selected report is missing. The orchestrator assembled this verdict and remediation from the independent reports. The validator-originated stopped-lifecycle finding received a separate source/executable check by the UI/browser specialist before retention.

## Reconciled acceptance matrix

| Existing requirements/scenarios | Implementation and assertions/execution evidence | Status |
| --- | --- | --- |
| REQ-028 S01a–b | Spec/client → RUM service/receipt/Scribe → Bifrost. Real Rust/Python/TypeScript journeys assert exact Service attribution, tenant/scope refusal without mutation, retry/replay and stored-once rows. | PASS |
| REQ-027 S02a | Browser-safe entry and real Chromium → customer relay → Node SDK → WyrdTestServer/Postgres/Bifrost. Navigation/fetch/XHR/error/action/vital assertions exist, but reused XHR produces phantom resources. | FAIL, FIND-TASK-008-2 |
| REQ-027 S02b | Unit and real relay coverage of start/stop/clear, sampling/filter/redaction. Fresh source-current reproduction proves lifecycle delivery while stopped. | FAIL, FIND-TASK-008-1 |
| REQ-027 S02c | Browser units and real relay assertions cover bounded queue/retries, stable identities, recovery/exhaustion, unsupported vital units/coverage and latest samples. | PASS |
| REQ-028 S03a | Allowlisted traceparent/resource identity, third-party omission, backend OTLP continuation and authorized Observe link asserted through real browser/server flow. | PASS |
| REQ-028 S03b | Rust shared-chart journey consumes actual RUM exact-Service population, refuses missing viewer rights and inspects a nonempty platform stream without browser marker/session data. | PASS |
| REQ-029 S04a–c | Real scoped uploads, CLI injection/upload, matching/mismatched/late artifacts, original stacks and private-source refusal are asserted. service.rs/source_map.rs resolution runs synchronously on request workers. | FAIL, FIND-TASK-008-4 |
| REQ-001/028/029 S05a | TENANT declaration, CLI policy set/clear and generic hourly Forge proof establish event expiry/no default. Manual artifact deletion is asserted; configured artifact expiry lacks connected proof and an absent indexed map causes error-read 503. | FAIL, FIND-TASK-008-3,5 |
| REQ-001/028/029 S05b | UI route/load and real empty/missing/denied/populated session/error/performance flows; setup guide, approved idioms and supplied light/dark 1280/390 capture evidence. | PASS for presentation/setup; query proof below |
| REQ-001/028/029 S05c | Real Usage consumption asserts exact ObjectContent and deletion totals. OtherManaged lower bound is supported by exhaustive source mapping, stored-once rows and existing Scribe/meter owner proof. | PASS |
| Maintainer query rule | Load → transport → routes → service → SQL/query execution independently traced; predicates, exact aggregates and concurrency verified. Existing tests count HTTP operations/constructed SQL strings, not actual executions. | FAIL, FIND-TASK-008-6 |
| REQ-030 and repository gates | Contracts, HTTP, shared/Rust/Python/TypeScript/CLI consumers, managed table/migrations/generators/docs are connected. Fixed Python types and required Rust error documentation are incomplete. | FAIL, FIND-TASK-008-7,8 |

## Actual query and wait audit

Only the added Browser route reads RUM Bifrost; the Observe layout change adds navigation. Counts below are actual server executions when the table exists, excluding Postgres/control-plane and private object operations.

| Load/interaction | Bifrost executions |
| --- | --- |
| Empty application list | 0 |
| Sessions or Errors, including application/range changes | 1 |
| Performance | 3, concurrent |
| Session/Error drawer from corresponding tab | 2, concurrent |
| Performance with a detail in the URL | 4 |
| Close drawer | Selected tab's 1 or 3 |

Explicit application reads run independently; default selection waits for application listing. All statements restrict application and half-open ingested_at range, with tenant isolation established by the tenant-bound query capability. No per-row Bifrost N+1, missing pruning or approximate aggregates was found. Aggregation/windowing is SQL; assembling already grouped coverage totals is exact.

Performance's three scans have distinct domains/result shapes, including latest-vital windowing. A combined polymorphic result would add machinery; no additional scan-combination finding survives proportionality. Full route drawer navigation conventionally reloads the list. Serial map reads/repeated parsing belong to the bounded resolver finding. The missing actual-execution regression assertion remains mandatory.

The domain report's wait inventory traces added Postgres config/receipt/index/authorization reads and commits; Scribe admission/ACK; private object PUT/GET/delete; and inventory completion waits to their existing sanctioned owners. No Vault, audit persistence or foreground usage-projection wait was added. Resolver foreground CPU/work placement remains FIND-TASK-008-4. No benchmark was authorized or run.

## Findings and remediation

FIND-TASK-008-1 through FIND-TASK-008-8 are independently validated blockers. Each is recorded once in full in findings-validation.md with classification, authority, exact location, concrete scenario, evidence and smallest correction. Findings 5 and 6 are evidence gaps; they do not establish an implementation defect by themselves. The other findings cover concrete browser/source-resolution defects or explicit mandatory contract/documentation gates.

Remediation: TASK-008-R1-rum-behavior-and-proof.md in this directory. It preserves the approved behavior and uses existing owners and focused runners. No material contract clarification is required to return this verdict.

## Verification and limits

The recorded final source candidate ad331ad9a and reviewed fbd2d7256 differ only in task evidence. Accordingly, inspected existing Rust RUM/CLI, Python, TypeScript, Chromium relay, generic expiration, owner-unit and scoped check results remain relevant. The separate exact-candidate lint log at /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-008-r1-lints.log ends exit 0.

This review executed two focused current-source in-process browser reproductions, confirming stopped lifecycle delivery and reused-XHR duplication. It did not independently rerun full journeys or render screenshots. Initial mise trust-state writes were blocked; temporary state/cache enabled mise exec. This checkout lacks installed browser build/test artifacts, and the external warm worktree is read-only, preventing the full browser rerun. No product finding is based on those setup limits. Supplied screenshot evidence was assessed through its capture assertions and recorded results, not newly observed pixels.

Generic event expiry and the mixed OtherManaged lower-bound accounting proof are accepted compositions of existing owners. No new event-aging scaffold, usage dimension or out-of-window exactly-once guarantee is required. Required source-retention and query-count proof gaps remain explicit rather than being excused by source inspection.
