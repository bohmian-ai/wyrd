# TASK-006 UI performance remediation review r1

FIX_REQUIRED

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r1.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Candidate: d9c723801ece58a32daa8d001ac0cb2e9e9ba777.
- Remediation range: git diff ea8f60ea1 d9c723801. This includes implementation commit 0003e1212 and evidence commit d9c723801.
- Approved specification: changes/active/wyrd-ui-refresh/spec.md, SPEC-wyrd-ui-refresh revision 4. The original task's older revision frontmatter does not supersede it.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md, including UI performance remediation and Before/after.
- Prior performance findings: changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-006.md, UIPERF-006-1 through UIPERF-006-5. The duplicated path supplied in the request does not exist; this existing record contains all five named findings.

The maintainer's revised skill was read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md. Governing requirements are the current review instruction, implementation-plan.md maintainer hard rule 2, specification REQ-020/023/024/030, root AGENTS.md, changes/spec-driven-development.md, agent_docs/maintainer-style.md, TESTING.md, architecture/wyrd-security-posture.md Platform telemetry, architecture/wyrd-design.md server diagnostics, and architecture/bifrost-design.md system-owner diagnostics. There are no nested AGENTS.md files in the changed directories.

## Independent coverage and navigation

A fresh remediation reviewer covered all five prior findings, changed producers/consumers, measurement and test evidence, contracts, safety, authorization and proportionality. A separate fresh reviewer independently source-validated the proposed mandatory-proof gap for UIPERF-006-1 and UIPERF-006-2. Its confirmation is incorporated in findings-validation.md. The calling role reconciled these results into this record without reviewing or validating its own findings.

Separate domain, lifecycle, recovery, abstraction and broad repository specialists were omitted: this correction introduces no new storage, migration, authorization model, durable lifecycle, dependency or public shape. The remediation reviewer traced the existing system-owner and live-session boundaries directly. The additional focused validation covers the disputed adequacy of the required SQL and physical-plan pins; no selected review is missing.

Navigation: unchanged Performance layout/page loaders and trace-detail loader call the four platform telemetry handlers. PlatformCaller resolves live platform identity and grants. telemetry::authorized uses identity::decide to stage the decision. MetricsSource groups source reads through Window/Source and Projection::plan, then closes bounded safe panel answers. TraceReads::search uses search_statement through the existing fixed system-owner reader. The canonical MetricPanel documentation remains in wyrd-spec. Backend unit tests, platform client/server journeys, and UI loader/browser tests cover their corresponding seams. CodeGraph was consulted before tracing code.

## Reconciled coverage matrix

Server telemetry paths below are relative to crates/wyrd/wyrd-server/src/components/platform/telemetry. Detailed retained evidence and independent validation are in findings-validation.md.

| Requirement / prior finding | Implementation and observable proof | Result |
| --- | --- | --- |
| Hard rule 2; REQ-023/024; UIPERF-006-1, subsystem span scan | traces.rs:438-531 computes subsystem membership and representative entry over one time-pruned input, preserving non-entry child membership and entry filtering. The new distributed Http result assertion supplements the existing journey. However, traces.rs:633-672 counts SQL text references rather than physical sources; neither this test nor the journey asserts the requested actual Bifrost statement count and physical scan target. FIND-TASK-006-12 applies. | FAIL: required proof |
| Hard rule 2; REQ-023; UIPERF-006-2, empty authorization transactions | mod.rs:104-117 calls synchronous identity::decide instead of opening an authorization transaction. PlatformAuthorization::decide retains allow/deny audit staging; PlatformCaller retains live authentication/grant checks. Existing metrics journey checks audit and revocation. No handler-seam SQL statement-count test pins zero authorization-only transaction statements across all four handlers. The compiler does not establish that property. FIND-TASK-006-12 applies. | FAIL: required proof |
| Hard rule 2; REQ-020/024; UIPERF-006-3, repeated Overview families | metrics.rs Projection::plan reuses one counter-family source for chart/table and all-replica memory/work for selected panels. metrics.rs:1467-1567 asserts exactly six cold backend calls for both selections, each family once, projected sums, selected answers, fleet queue and chart histories. Existing UI tests retain the single metrics-batch path. | PASS |
| Hard rule 2; REQ-020/024; UIPERF-006-4, unused histories | metrics.rs:700-707 selects the five snapshot panel kinds; :811-815 retains at most the newest served point. Tests :1574-1620 cover departed replicas, latest values and preserved chart history; Overview tests also validate projected rate snapshots. The unchanged BFF carries these compact DTOs without reconstructing histories. Minimum explicitly permitted server-response projection is implemented. Backend range transfer remains documented; no claim of instant-query optimization is made. | PASS, minimum form |
| Hard rule 2; REQ-020/024; UIPERF-006-5, unused percentiles | metrics.rs:62-89 selects fleet p95 or selected p50/p95. Tests :1627-1681 assert query percentile sets, returned labels, backend calls and 30-replica fleet coverage. UI integration :6329 excludes p99. Canonical MetricPanel rustdoc describes the selection. | PASS |
| REQ-023/030; tenancy, audit, contracts and bounded reads | System-owner table/read authority remains fixed; no tenant-controlled owner, query or credential is added. Live-session/grant checks remain indexed, and audit staging remains nonblocking before backend work. No wire field, new error, generator output or SDK surface is introduced; fallible changed helpers retain documented errors and existing WyrdError paths. No concrete correctness, durability or journey regression was identified. | PASS by affected-path inspection and carried-forward journeys |
| Mandatory before/after evidence | Task table lists HTTP, PostgreSQL/Bifrost, sequential waves and five-sample route medians with seed, cold-window method and fake backend delay. Six-call results agree with the new tests; statement deltas agree with removal of the empty transactions. Route measurements are explicitly route measurements, not browser page medians. The scratch probe/raw measurements are unavailable, so medians are plausible supplied evidence rather than independently reproduced results. Missing statement/plan pins prevent full acceptance of the count claims. | Present; proof limit under FIND-TASK-006-12 |
| Proportionality | Existing query, authorization and projection owners are reused. No new cache, materialized view, framework, migration or dependency is introduced. The pre-existing approved ten-second cache remains unchanged in purpose. | PASS |

## SQL, pruning and waits

No new PostgreSQL statement or migration is introduced. Existing platform session lookup is supported by the unique session_hash index in crates/wyrd/wyrd-sql/migrations/20261123000001_platform_console_sessions.sql:30-32. Existing principal and grant keys are declared in 20260601000020_admin_principals.sql:31 and :72. These are the live authentication waits that remain on every request; they are not removed or replaced by caching.

The changed Bifrost statement retains the fixed system owner, seven-day visibility/window predicates, bounded result limit and existing admission/deadline. Its physical support is an Iceberg declaration, not a PostgreSQL migration: crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs:161-165 and src/tables/mod.rs:241-276 declare hourly time partitioning and trace_id Bloom support. Trace detail's trace equality benefits from that Bloom; subsystem listing instead relies on time pruning and must rank the selected window. Name/entry/duration predicates are residual filters, not indexed lookups. A single SQL table reference is insufficient proof of a single physical scan; this is precisely the remaining test gap.

No wait on PostgreSQL, Scribe, object storage or Vault is added or moved into customer execution. The correction removes authorization pool acquisition and set_config/BEGIN/COMMIT waits. It preserves live session/grant database reads, bounded Prometheus calls, and the existing admitted Oracle/system-trace read path including its storage/catalog dependencies. Decision audit continues through the existing nonblocking outbox. No benchmark gate is added; current repository instructions and this focused request govern measurement scope.

## Verification and limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r1-checks.log ends with exit 0. It records workspace all-features/all-targets Clippy, additional build/check work, UI checks with 168 passing tests, and codegen checks. Its paths identify the implementer worktree; it is supplied evidence, not fresh execution on this detached checkout. It contains neither the focused nextest execution nor browser journey logs. The task separately reports 15 telemetry unit tests, four platform telemetry journeys and successful browser reruns after one unexplained alert-count failure. Those claims are distinguished from inspected log output. No new reproducible regression was established from that reported intermittent failure.

The independent reviewer attempted mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/platform::telemetry/)'. It exited 1 before launching nextest because mise could not create its trusted-config symlink under /home/thorrester/.local/state/mise/trusted-configs (read-only filesystem). No fresh runtime success is claimed. The user expressly permits supplied evidence plus source inspection when sandbox setup is blocked. Available but inadequate count assertions remain an evidence gap, not an external-access BLOCKED verdict.

mise tasks ls --hidden and git diff --check ea8f60ea1 d9c723801 succeeded. The immutable candidate and source/test tree were preserved; only records in this review directory were written. No commit, push or Git configuration change occurred.

## Closure and next bounded scope

UIPERF-006-3, -4 and -5 close. UIPERF-006-1 and -2 have conventional production corrections but remain open for the required physical-plan and statement-count proof. No finding is disputed on performance grounds. FIND-TASK-006-12 is an EVIDENCE_GAP, independently confirmed, not a claim that the production correction is incorrect.

Prior TASK-006-r4 acceptance is carried forward only for unchanged collection, projection privacy, retention, lifecycle and streamed-promise behavior; this review reopens the performance paths changed by the current remediation. This is the first performance remediation review after the source audit, not two failed performance remediation rounds. The remaining work converges on focused proof at existing owners without expanding product scope.

Remediation: changes/active/wyrd-ui-refresh/review/uiperf-006-r1/TASK-006-R1-performance-proof.md.
