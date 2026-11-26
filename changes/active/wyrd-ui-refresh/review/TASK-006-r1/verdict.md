# TASK-006 r1 verdict

FIX_REQUIRED

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r1
- Base: 6f13dfc333fef02caa3157d30239e40314bf4974
- Candidate: d5bb1b09e8b74f15b00c51a439487c638a3e88ea, detached.
- Task branch: task/wyrd-ui-refresh/TASK-006.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md.
- Approved contract: changes/active/wyrd-ui-refresh/spec.md revision 4. The older task frontmatter does not replace that revision. REQ-031's private-diagnostics expiration seam is included.
- Inspected cumulative range: git diff 6f13dfc33 d5bb1b09e. TASK-001 ab1e5339c and TASK-009 6f13dfc33 are integrated predecessors.

The maintainer-specified revised task-review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md were read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh. They supersede historical per-scenario execution-order language. Review assesses required behavioral proof, not TDD order.

Additional authority: AGENTS.md and applicable SQL, TypeScript and docs instructions; approved spec; implementation-plan.md including Orchestrator decisions and Maintainer hard rules; owning sections of wyrd-design.md, bifrost-design.md, wyrd-security-posture.md and operations/reliability-and-recovery.md; maintainer-style.md; wyrd-ui skill; approved design/mock/src sources and recorded mock rulings. No additional telemetry SDK, CLI or MCP surface is inferred beyond REQ-023's HTTP/Rust client/UI surfaces.

## Independent assignments

The calling role orchestrated; separate discovery and validation contexts performed the review.

| Role | Boundary | Record |
| --- | --- | --- |
| behavior-rev | Primary requirement, scenario and proof coverage; UI/mock parity; metrics adapter; query audit; contracts, consumers, documentation and remaining repository rules | task-review-behavior.md |
| domain-rev | Privacy, live platform authority/audit, private peer and SYSTEM_OWNER persistence/read capability, trace identity pagination | task-review-domain.md |
| system-rev | Collector lifecycle, backpressure, failure isolation, replica delivery, visibility/physical expiry and hot-path waits | task-review-system.md |
| ponytail-rev | Fresh independent requirement/proof reconciliation and validation of every proposed finding; specialist applicability | findings-validation.md |

Separate invariant, repo and maintainer specialists were omitted because the selected primary/domain/system assignments cover the affected state, cross-tier rules and existing-owner changes. There is no new coordination protocol or substantial independent abstraction boundary requiring another specialist. All selected reports were received. A new Gate-duration concern received one focused independent source check and was rejected: the chart correctly names request-opening duration and matches the mock and architecture. It creates no remediation.

## Reconciled acceptance matrix

Paths below are relative to the repository; server telemetry means crates/wyrd/wyrd-server/src/components/platform/telemetry, and UI means crates/wyrd/wyrd-server/wyrd-ui.

| Approved requirements / existing scenarios | Implementation and actual assertions / execution | Status and retained references |
| --- | --- | --- |
| REQ-001; S05a/S05b | UI Performance routes, performance.ts, LineChart and platform shell; approved mock sources; ui-pages tests and browser captures recorded in C7 | FAIL: FIND-TASK-006-3. Remaining assessed differences have server-data, spec or recorded-ruling justification. |
| REQ-020; S03a/S03b | telemetry/metrics.rs fixed queries, Window and closed response; adapter tests, fake-backend browser assertions, platform metrics journey; C3/C4/C7 | FAIL: FIND-TASK-006-2/3/5. Transport/closed labels/credentials have proof; emitted-series numeric semantics do not. |
| REQ-021; S01a/S01b/S04a | wyrd-telemetry diagnostics/export, boot attachment, DiagnosticWriter and process outbox; real single/role-separated replica journeys, disabled collection and independent-cap tests; C3/C4/C9 | FAIL: FIND-TASK-006-9. Native delivery, sampling separation, bounded staging and tenant independence otherwise have credible scoped proof. |
| REQ-022; S02a/S02c | Local closed projection and WAL privacy assertions; capture_peer private admission; telemetry/traces.rs decode/exclusion; C3/C4 | FAIL: FIND-TASK-006-6/8. Local projection proof does not establish complete peer-envelope privacy or whole-read exclusion. |
| REQ-023; S01a/S02b/S04b | PlatformCaller/authorize_read, fixed SYSTEM_OWNER capability, HTTP/Rust facade, search/detail; permission withdrawal/cache/tenant-token tests and trace journeys; C4/C5/C7 | FAIL: FIND-TASK-006-4/7. Current authorization and batch audit proof pass; subsystem selection and trace pagination do not. |
| REQ-024; S03b/S04a/S04b/S05a | Metrics semaphore/deadline/cache and bounds; trace SQL/cursors/read pool; UI timer and visibility tests; C3/C4/C6/C7 | FAIL: FIND-TASK-006-1/2/6/7. Query-count tests exist; they do not prevent these behavioral defects. |
| REQ-030; S05b, scoped delivery/authority | HTTP contracts/OpenAPI, Rust Platform facade, owning telemetry/security/Bifrost/deployment docs and generated projections; C2/C5/C8 | PASS for required surface and authority delivery. This does not waive the behavioral failures above. |
| REQ-031 private-diagnostics seam; S01b | tables::binding_expiration, Forge discovery/planning/revalidation; partition_expiry::platform_diagnostics_expire_under_their_deployment_horizon and inherited expiration checks; C9 | PASS: old system partition expires, recent diagnostics and old tenant spans remain, tenant policy is refused. |

## Query and wait audit

Independent source tracing through loads, platform handlers and SQL established these cold-cache counts. Authorization/catalog metadata and nonblocking audit writes are separate from data-query counts.

| Load / interaction | Platform requests | Prometheus panel evaluations | Bifrost data SQL |
| --- | --- | --- | --- |
| Overview, fleet / selected replica | status then one metrics batch | 8 / 10 | 0 |
| Memory | status then metrics batch and search concurrently | 7 | 1 |
| Verification | same | 5 | 1 |
| Bifrost | same | 6 | 1 |
| Gateway | same | 4 | 1 |
| Trace detail or cursor page | one detail request | 0 | 1 |

Explicit range/replica/section navigation repeats its bounded load. The current 15-second timer and visible-again event also repeat trace search on non-Overview sections, contrary to explicit trace refresh; FIND-TASK-006-1 covers that extra SQL. Hidden views initiate no timer read. Denied status stops subsequent calls; unconfigured sources suppress their reads. Metrics panel/scope reads are deduplicated, backend work is bounded to four calls, and cache hits reduce evaluations.

Search has fixed SYSTEM_OWNER/table authority, both time predicates, SQL ordering and a limit. Detail has trace-ID equality, seven-day lower time pruning and bounded cursor ordering. No N+1, caller-selected tenant, unbounded browser fetch/sort or per-trace follow-up query was introduced. Search must correct subsystem selection and per-trace pagination at its existing owner. The inexact browser memory aggregate is FIND-TASK-006-3. Query-count regression tests exist in ui-pages.test.ts at the load and trace-detail assertions; adapter tests also count backend panel calls.

The system report enumerates all added/moved waits: none enter customer span completion or enqueue. Existing Scribe acknowledgment waits remain in outbox workers, diagnostic Oracle waits remain bounded caller-requested reads, Forge IO remains background maintenance, and no Vault wait is added. No benchmark gate is required. Corrections must preserve existing batching, authorization, canonical storage and Forge ownership without new durable state or generic machinery.

## Findings, verification limits and handoff

FIND-TASK-006-1 through FIND-TASK-006-9 are retained. Their complete validated diagnoses, source locations, supported triggers, authority, consequences and smallest corrections appear once in findings-validation.md. Eight are implementation defects; FIND-TASK-006-5 is an EVIDENCE_GAP and does not by itself require production changes.

Supplied C1-C9 results were checked against their actual assertions and consumer boundaries. Runtime/test source is unchanged between evidence candidate 6194e9d8b and the reviewed candidate; only task evidence and a Bifrost authority clarification differ. The supplied exact-candidate lint log at /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r1-lints.log ends exit 0. Cumulative diff whitespace checking is clean.

Additional local execution was blocked because mise attempted to create a trusted-config symlink outside the writable sandbox. No local Cargo/UI/Postgres rerun or new screenshot capture is claimed. This setup failure is not a product finding. Available but inadequate metric-semantic proof is classified separately as FIND-TASK-006-5.

This is the first review; no prior finding closure or convergence assessment applies. Source and tests remain immutable at the stated HEAD; only this review directory was written. No commit, push or Git configuration change occurred.

Remediation: TASK-006-R1-platform-telemetry-corrections.md. Return it to implementation, then perform focused independent remediation review against this candidate, carrying forward unchanged acceptance evidence.
