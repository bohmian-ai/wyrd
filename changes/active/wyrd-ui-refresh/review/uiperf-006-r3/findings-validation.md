# TASK-006 focused performance remediation validation r3

Recommendation: PASS. FIND-TASK-006-12 is closed. Both Observable closure rows of TASK-006-R2-denied-search-proof.md are satisfied. No blocking finding remains.

## Immutable subject and governing scope

Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: 05c233caa3bb6beb0656ad4855832f68efae2ce2.
Candidate: ddecd07d67ea6c619cf9f7ba0a33966607294323.
Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r3.

Inspected git diff 05c233caa ddecd07d6 and cumulative git diff ea8f60ea1 ddecd07d6. The latest diff adds eleven test lines and updates the original task's evidence; it changes no production code, dependency, configuration or generated output. The prior candidate is an ancestor. Source and tests remain immutable.

Authority is SPEC-wyrd-ui-refresh revision 4, approved, especially REQ-020/023/024/030; implementation-plan.md hard rule 2; current review instructions; root AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md, rust.md and maintainer-style.md; TESTING.md; architecture/wyrd-security-posture.md Platform telemetry; architecture/wyrd-design.md server diagnostics; architecture/bifrost-design.md system-owner diagnostics. The revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md governs. No nested AGENTS.md applies to the latest changed test. Other authorize_read consumers remain excluded.

Prior r2 verdict, validation and remediation were read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/review/uiperf-006-r2/ because those records are absent from this immutable checkout. Original findings are in review/ui-performance-audit/TASK-006.md; the duplicated audit path supplied in the request does not exist. Existing r1 records remain available here. This review carries forward unchanged source-backed acceptance and examines the remaining negative-flow proof, rather than restarting discovery.

## FIND-TASK-006-12 closure

Disposition: CONFIRMED CLOSED. Its sole remaining EVIDENCE_GAP concerned denied search starting no Bifrost work; it did not establish a production authorization defect.

Observable closure row 1 is satisfied by crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs:1049-1064. The real authenticated platform client's telemetry grant has been withdrawn. A capture checkpoint immediately precedes its existing SDK trace search. The test retains the exact PermissionDeniedRbac assertion and then requires zero bifrost.oracle.query spans for that finished request.

The observation is connected to the relevant dependency. finished_request at :88-105 waits for a post-checkpoint search_traces handler span, fails on timeout, and returns spans sharing that handler's trace ID. It cannot silently pass by returning an empty capture without the handler. BifrostTelemetryCapture::spans_since uses finished production spans, not a mock counter. The successful SDK search assertions at :537-553 provide the existing positive control: the same checkpoint/helper counts exactly one Oracle query per successful request. The search handler at telemetry/mod.rs:255-266 still authorizes before awaiting TraceReads::search. Any awaited Oracle work would finish before that handler finishes. The task additionally reports that moving authorization after search made the new assertion fail with an Oracle span, then production was restored. This mutation report supports the inspected assertion; it is not claimed as a reviewer-executed run.

The journey still starts a real bound WyrdTestServer with repository Postgres. The fake Prometheus dependency serves only metric requests. Existing assertions remain intact: live principal_grants reads for all four handlers; zero authorization-only transaction statements; one allowed-view and one denied-cached-view audit decision; cached and uncached metric refusal; unchanged Prometheus request count; tenant-token rejection; restored grant access; safe labels/credentials; chart history and timeout behavior. The new Oracle assertion complements the Prometheus counter rather than misidentifying that counter as Bifrost evidence.

Observable closure row 2 is satisfied by TASK-006-platform-performance.md:409 and :412. The existing evidence row now distinguishes Prometheus observations from request-associated Oracle spans, cites the assertion, records one selected test and one pass, and includes the exact affected journey command. The final paragraph records format and affected Clippy success. It preserves the route-median qualification and explicitly says latency was not remeasured for this test-only correction. These are supplied execution records, subject to the limits below.

## Carried-forward coverage and regression check

UIPERF-006-1 remains closed. SearchQuery::of retains bounded validation and supplies both execution and EXPLAIN. The single time-pruned spans input computes subsystem membership with bool_or and representative selection with row_number. The connected journey at platform_telemetry.rs:537-646 asserts one successful Oracle dispatch at each requested result limit, top-five prefix, ordering, unique distributed representatives and one logical/physical provider source. Multi-entry/non-entry-child semantics remain tested. The latest diff alters none of these statements or assertions.

UIPERF-006-2 now closes fully. Existing four-handler transaction pins at :940-1000 remain, and the missing denied-search Oracle pin now exists. The conventional transaction-free identity::decide path preserves live PlatformCaller session/grant resolution and nonblocking audit staging before backend work.

UIPERF-006-3 remains closed. metrics.rs:1467-1567 pins six cold backend calls for both Overview selections, each source family once, with multi-replica sums, selected chart answers and fleet queue semantics. Source planning/projection is unchanged in this round.

UIPERF-006-4 remains closed in the audit's explicitly permitted minimum form. Snapshot responses retain one newest served point per series, departed replicas remain visible at their last sample, and charts retain histories. metrics.rs:1574-1620 and journey :910-928 preserve those assertions. Backend range transfer remains honestly disclosed; no instant-query optimization is claimed.

UIPERF-006-5 remains closed. metrics.rs:1627-1669 pins four calls, fleet p95 across thirty replicas without truncation, and selected p50/p95. The shared macro applies that selection across duration families. Canonical semantics remain documented in wyrd-spec; UI integration rejects p99 queries.

UI request and wave evidence remains valid: ui-pages.test.ts:2741-2768 asserts exact status/one-batch/optional-one-search paths and peak concurrency across sections and selections. Its panel counts describe public panel reads, not Prometheus calls; server source sharing establishes the six-call Overview target. Tests :2848-2888 preserve metrics-only refresh, explicit trace refresh and independent metrics completion while search is pending. No loader, page or production source changes in r3 can regress that accepted path.

## SQL, invariants and proportionality

No new PostgreSQL statement or migration is introduced. Existing session lookup uses the unique session_hash declaration in crates/wyrd/wyrd-sql/migrations/20261123000001_platform_console_sessions.sql:30-32. Principal and grant lookups retain primary keys in migrations/20260601000020_admin_principals.sql:31 and :72. Platform-plane tables are intentionally tenantless; they confer no tenant-data authority.

TraceReads::batches at traces.rs:306-356 fixes DataTenantId::SYSTEM_OWNER and the sole traces.spans grant through SystemReadAuthority. Search retains the maximum seven-day window, result limit 200 and existing admission/deadline; detail retains trace equality and bounded pages. Physical support is declared in crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs:161-165 and tables/mod.rs:249-276: hourly time partitioning and trace_id Bloom support. These are Iceberg physical declarations, not PostgreSQL migrations. Subsystem/name/status/duration filters are residual filters on the time-pruned input, not nonexistent secondary-index lookups. Real plan assertions address the duplicated source identified by the audit.

No PostgreSQL, Scribe, object-storage or Vault wait is added or moved. The cumulative correction removes empty authorization-transaction waits. Live authentication/grant reads and admitted bounded Oracle diagnostics reads retain their existing sanctioned dependencies. Nonblocking decision staging and collection durability remain unchanged. No new cache, materialized view, framework, fixture owner, public contract or error variant is introduced. Existing wyrd-spec ownership, generated projections, WyrdError paths and fallible-helper Errors rustdoc remain valid. No concrete correctness, tenancy, audit, durability, privacy or supported-user-journey regression was identified.

## Measurements and execution limits

The mandatory before/after table at task :376-390 retains HTTP requests, PostgreSQL/Bifrost statements, sequential waves and measured medians. Its arithmetic agrees with the pins and source: Overview Prometheus calls 8/10 to 6; selected waves 3 to 2; three authorization statements removed per telemetry request, giving PG 12 to 6, 17 to 8 and 7 to 4; one Bifrost statement with one provider source. The inherited session hook is included separately.

Latency is explicitly Rust HTTP route time, median of five with the same seed, three replicas, thirty-seven points and controlled 25 ms backend calls. It is not browser page-load latency. Related sections reuse measured route paths rather than claiming independent measurements. Directions and magnitudes are credible against reduced work. Scratch probe/raw samples were not retained and were not reproduced here. No finding is disputed using a worsening-latency claim.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r3-checks.log ends exit 0 and records workspace all-features/all-targets Clippy, server-bin Clippy, UI checks with 168 passing tests and codegen synchronization. It identifies the implementer worktree and does not print an immutable commit hash. The focused one-test journey result and mutation are task-reported evidence, not output in that log. Earlier four-journey/fifteen-unit and browser results remain qualified as supplied records; the historical one-off browser alert-count failure is disclosed with subsequent passes, without a newly established regression.

The orchestration attempt of the exact r2 packet journey command exited 1 before runtime because mise could not create its trusted-config symlink under the read-only /home/thorrester/.local/state/mise/trusted-configs. No fresh runtime pass is claimed. This is the sandbox limit expressly allowed by the current request; source inspection plus supplied evidence support closure. git diff --check for the cumulative range succeeded.

This round completes the incomplete proof from r2 without expanding scope or introducing production churn. All five audit targets are closed, required negative-flow proof now observes the correct backend, and no retained blocker or additional remediation is required.
