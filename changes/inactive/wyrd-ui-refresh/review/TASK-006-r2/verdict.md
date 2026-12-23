# TASK-006 r2 verdict

FIX_REQUIRED

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r2, detached.
- Cumulative base: 1472212fb521b9ac645996e34f8772d2721c8af9.
- Prior candidate: d5bb1b09e8b74f15b00c51a439487c638a3e88ea.
- Candidate: 27c03e72c44d4c2c993ef80c79be7dc8352d5adf.
- Task branch: task/wyrd-ui-refresh/TASK-006.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md.
- Approved specification: spec.md revision 4. REQ-031's TASK-006 private-diagnostics expiration seam is included; the task's older frontmatter does not supersede approval.
- Comparisons: git diff 1472212fb 27c03e72c and focused git diff d5bb1b09e 27c03e72c. The prior candidate is an ancestor; no patch correspondence reconstruction is needed.

The maintainer-designated revised task-review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md were read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh. They supersede historical execution-order mechanics. Review assesses behavioral proof, not per-scenario TDD order.

Additional authority: root AGENTS.md, agent_docs/index.md and rust.md/maintainer-style.md, applicable docs instructions, approved spec, implementation-plan.md including Orchestrator decisions/proportionality and Maintainer hard rules, wyrd-ui skill, approved design/mock/src/admin/Performance.svelte, and owning sections of architecture/wyrd-design.md (operator collection), bifrost-design.md (telemetry/system owner/expiration), wyrd-security-posture.md (Platform telemetry), and operations/reliability-and-recovery.md (operator telemetry). No extra language, CLI or MCP telemetry surface is inferred beyond the approved HTTP/Rust client/UI surfaces.

## Scope and independent assignments

This is the first remediation re-review: closure of FIND-TASK-006-1..4 and 6..9, the remediation's affected paths, Forge expiration merge composition and four Box::pin lint fixes. Integrated TASK-001/005/007/009 remain context. Unrelated merged Gateway/query changes are not rediscovered as TASK-006 work. Prior source-backed acceptance evidence is carried forward where unchanged; new C2/C3/C7/C9 records cover affected proof. FIND-TASK-006-5 is rejected by the maintainer and is excluded from acceptance/remediation.

The calling role orchestrated. A fresh ponytail-rev independently assessed closure, changed behavior, affected consumers and proof, and wrote findings-validation.md. The newly discovered load-scheduling regression received a separate fresh focused source validation, recorded in concurrency-validation.md, before retention. There is one reconciled matrix below; findings-validation.md records finding dispositions and the complete retained diagnosis.

Separate broad behavior, domain, system, invariant, repository and maintainability discovery passes were omitted under the revised skill's remediation default. The prior domain/system/primary reports retain their unchanged boundary coverage, and this review rechecked the changed private admission, request exclusion, drop accounting, SQL, adapter, UI and Forge seams. No new protocol, durable coordination or independent abstraction boundary warrants restarting discovery or adding another specialist. The focused scheduling validator covers the only new material issue found. Both selected reports were received.

Navigation: registered sampled operations → diagnostic projection → ServerSpanSink/DiagnosticWriter → existing ScribeOutbox/private peer → system spans; platform handlers/Platform client → fixed TraceReads SQL or MetricsSource adapter → Performance layout/page and trace detail. Tests remain at those owner seams plus real platform/client and production browser journeys.

## Reconciled acceptance matrix

Paths below abbreviate server telemetry as crates/wyrd/wyrd-server/src/components/platform/telemetry and UI as crates/wyrd/wyrd-server/wyrd-ui. C1-C9 refer to the original task's R1 remediation execution evidence, whose assertions were inspected.

| Approved requirement / existing scenarios | Implementation and assertion/execution evidence | Status |
| --- | --- | --- |
| REQ-001; S05a/S05b | Performance page, performance.ts, LineChart and approved mock. Removed sampled-peak footer; served peak rendering test at ui-pages.test.ts:2332; connected browser assertions and 32 light/dark/wide/narrow captures recorded in C7. Remaining differences retain data/spec/ruling justifications. | PASS for scoped visual/navigation promise; concurrent loading is retained separately under REQ-024 and the mandatory query rule. |
| REQ-020; S03a/S03b | MetricsSource fixed queries and Window.current; coarse current/historical freshness assertions, whole-window pool-peak query at 15-second resolution and served UI result; C2/C3/C7. Closed dimensions, credentials, reset/histogram/population expressions retain the accepted adapter/fixture-backed transport proof. | PASS; FIND-2/3 closed. FIND-5 remains rejected. |
| REQ-021; S01a/S01b/S04a | Existing sampler/export, boot attachment, process outbox and private delivery; diagnostic-cap test now checks unattached counter then delivery. Native single/multi-replica collection, disabled collection, tenant independence and bounded loss assertions; C3/C9 plus valid unchanged r1 evidence. | PASS; FIND-9 closed. |
| REQ-022; S02a/S02c | Closed local policy, strengthened admits_diagnostic_frame, canonical derivation validation and matched-route sink exclusion. Peer safe/unsafe envelope tests; real journey's unchanged complete span-row count during repeated searches/details, subsequent customer collection and audit; C3/C9. | PASS; FIND-6/8 closed. |
| REQ-023; S01a/S02b/S04b | Live PlatformCaller/authorize_read, fixed SYSTEM_OWNER authority, HTTP/Rust facade and trace detail. Subsystem membership plus per-trace ranking before pagination; real two-request distributed trace, one-trace pages and actual Bifrost inclusion/Gateway exclusion; C9. Cache revocation, tenant-token and batch-audit proof retained. | PASS; FIND-4/7 closed. |
| REQ-024; S03b/S04a/S04b/S05a | Metrics backend cache/semaphore/deadline and bounds, trace SQL/cursors/read pool, strengthened admission, timer visibility and metrics-only invalidation. Load-count test at ui-pages.test.ts:2204 covers all sections/replica modes; refresh-count test at :2311 distinguishes three metrics batches from one trace search. C2/C3/C7/C9. | FAIL: prior FIND-1/2/6/7 closed; new validated FIND-TASK-006-10 violates mandatory concurrent-read scheduling. |
| REQ-030; S05b and scoped contracts/authority | Typed MemoryPoolPeaks panel carried into existing contract generation and consumers; required HTTP/Rust/UI surfaces and owning documentation remain. C2 codegen/ui, C8 documentation and tenant-isolation checks. No new endpoint or durable resource. | PASS. |
| REQ-031 private-diagnostics seam; S01b | One Forge::declaration at expiration.rs:66 returns configured query-profile horizon, system-owner-only diagnostics horizon, otherwise table_expiration. Planning and claimed commit revalidation use it. Real configured-ten-day query-history expiry and seven-day diagnostics expiry retaining old tenant spans; C9's three partition_expiry journeys and two expiration journeys. | PASS; requested merge composition preserved. |
| Applicable lint and immutable merge correction | Four verifier_orchestration.rs changes wrap the same Desk::start_with future in Box::pin and await it; no assertions or setup semantics change. Supplied exact-candidate workspace/all-features/all-targets and server-bin Clippy log ends exit 0. | PASS. |

## Independently counted queries and waits

These are cold-cache counts with both sources configured. A panel evaluation is a Prometheus call, not a Bifrost query. Platform authorization/catalog reads and nonblocking audit staging are separate from analytical SQL counts.

| Full page load | Platform requests | Metrics backend evaluations | Bifrost SQL statements |
| --- | --- | --- | --- |
| Overview, fleet / selected replica | status + one metrics batch | 8 / 10 | 0 |
| Memory | status + one search + one metrics batch | 8 | 1 |
| Verification | same | 5 | 1 |
| Bifrost | same | 6 | 1 |
| Gateway | same | 4 | 1 |
| Trace detail or next cursor page | one detail GET | 0 | 1 |

Section/range navigation reruns status and the section's one search plus batch. A replica-only change reruns the metrics page; the layout tracks section/range, not replica, and traces deliberately do not filter by replica under the accepted mapping-data gap. The 15-second timer and visible-again invalidation rerun only the metrics page: one batch and zero Bifrost SQL. Hidden pages initiate no timer read. A denied status stops subsequent requests; unavailable sources suppress their corresponding reads. Cache hits can reduce backend evaluations. Panel/scope reads are deduplicated; Memory's extra read is the required exact range peak, not a duplicate ordinary series query.

Search is one fixed SQL statement, with a second same-window table scan for subsystem membership. Both scans have lower/upper time predicates; the system-owner table capability fixes tenant identity before planning. Ranking, cursor, ordering and limit are SQL-owned. Detail is one bounded query with trace-ID equality, seven-day lower bound and cursor/limit. No per-row follow-up query, N+1, arbitrary owner selector, unbounded browser aggregation or inexact browser peak remains. Existing count regressions cover section loads, metrics-only refresh and detail cursor calls. Their concurrency assertion currently enforces serialization, the new retained defect.

The remediation adds no PostgreSQL, Scribe, object-store or Vault wait to sampled customer span completion or diagnostic enqueue. The producer remains bounded projection plus synchronous try-stage/counter work. Existing outbox Scribe/private-peer ACK waits remain in workers; platform SystemReadAuthority/Oracle waits remain caller-requested reads under the five-second/two-read bound; Forge discovery/catalog/manifest/fenced commit waits remain background maintenance. The new UI scheduling dependency delays healthy metrics behind trace completion, as independently validated. No benchmark gate is required.

## Mock, evidence and verification limits

The approved mock remains the presentation authority. The changed Memory table retains Pool/Now/Peak in range/Metric, consumes a server-owned range peak and removes the unapproved substitute footer. Layout/wording and unchanged light/dark/narrow composition use prior source-backed comparison plus C7's refreshed production/mock capture record. No new screenshots were captured in this sandbox. Accepted server-data gaps (including metric/replica identity differences, absent process series and absent labels), REQ-020's independent source/process requirements, and the real safe trace viewer remain justified. Unequal replica capacities cannot truthfully share one threshold; shared shell differences remain outside this task's ownership. No additional visual difference is retained as a finding.

Supplied C1-C9 execution records were checked against the actual current assertions and consumer paths: C2 reports codegen and ui:check with 145 tests, C3 reports 35 focused Rust checks, C7 reports two real browser cases and 32 captures, C8 reports docs and tenant isolation, and C9 reports ten real server/Scribe/Forge cases. These are implementer execution records, not new reviewer runs. The separately supplied exact-candidate lint log at /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-006-r2-lints.log ends exit 0.

The reviewer attempted focused nextest selections for coarse freshness, pool peaks, private admission and unattached loss, and probes for pnpm/Docker. All stopped at mise configuration before starting those programs: it could not create its trusted-config symlink outside the writable sandbox. No local runtime rerun, Docker availability conclusion or new behavioral failure is claimed. This setup limit is not a product finding. Cumulative git diff --check is clean. Source and tests remain at the immutable candidate; only this review directory was written.

## Handoff

FIND-TASK-006-1..4 and 6..9 are closed; FIND-TASK-006-5 stays rejected. The sole retained blocker is independently confirmed FIND-TASK-006-10, a fix-induced scheduling regression. Its complete diagnosis appears once in findings-validation.md, with focused corroboration in concurrency-validation.md.

This is one remediation round, not two unsuccessful remediation rounds. Closure has converged on the existing owners; the next correction is limited to Performance load scheduling and its regression assertion. Do not restart discovery across the platform task or reintroduce the rejected proof harness.

Remediation: TASK-006-R2-concurrent-performance-loads.md. No commit, push, merge or production edit occurred.
