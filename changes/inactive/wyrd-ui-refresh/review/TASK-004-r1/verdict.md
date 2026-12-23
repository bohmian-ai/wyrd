# TASK-004 review verdict

FIX_REQUIRED

The candidate implements the shared background meter, staged/publication summary custody, batched delivery, authorized read contract and most of the Usage presentation. It does not yet meet once-only replay custody, retained binary inclusion, prepublication freshness, all public consumer/proof obligations, the mandatory mock rule or the complete read-shape/documentation gates. The retained diagnoses and their evidence appear once in findings-validation.md; this verdict references them.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-004-r1`.
- Candidate: `34e9401cf19acca6fc9cc3745f428a412f081f86`, detached HEAD; task branch `task/wyrd-ui-refresh/TASK-004`.
- Cumulative base: `0fcf7c6daae6c28d482b2894379af68d754213e8`; review used `git diff 0fcf7c6da 34e9401cf`, including the candidate's merged change-branch state. No integrated predecessor tasks and no prior review.
- Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md`.
- Approved contract: SPEC-wyrd-ui-refresh, spec.md revision 4. Original task metadata remains revision 2; review applied revision 4. Revision 4's Change Request removal adds no TASK-004 work. S05b physical expiration and configured-retention consumption remain dependent on TASK-009 as explicitly directed, without a finding or acceptance block for that dependency alone.
- Authority: current maintainer instructions; root AGENTS.md; Python/TypeScript SDK and wyrd-sql AGENTS.md where applicable; relevant agent_docs Rust, errors, maintainer-style and agent-surfaces guides; spec.md; task; implementation-plan.md Orchestrator decisions and Maintainer hard rules; design/usage.md; architecture/bifrost-design.md append/staging and ingress-accounting sections, architecture/wyrd-design.md client/usage ownership and architecture/wyrd-security-posture.md usage permission/tenant boundaries; local wyrd-ui skill and approved design/mock/src.
- Governing workflow: the maintainer-designated revised `.agents/skills/wyrd-task-review/SKILL.md`, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md under `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/`. These supersede older execution-order wording. Review assesses required behavioral proof, with no historical RED or per-scenario TDD order condition.

## Independent coverage assignments

The coordinating role established the subject and environment without discovering or validating its own findings. Separate fresh contexts performed discovery and validation:

- behavior-rev: assigned requirements, public surfaces, actual assertions and remaining repository/documentation rules; report task-review-behavior.md.
- domain-rev: persistent accounting, SQL tenancy, object completion, replay/takeover/cleanup and foreground waits; report task-review-domain.md. This assignment includes the materially affected invariant and failure/recovery boundary.
- UI/query specialist: approved mock source and supplied visual evidence, actual browser proof, route/load/BFF/server reads and query-count protection; report task-review-ui.md.
- ponytail-rev: independently read requirements, source, callers and assertions; reconciled every proposal and overall coverage, including omissions, in findings-validation.md and this record.

No additional invariant-rev or system-rev was selected because the sensitive persistent lifecycle/recovery work is assigned to domain-rev. No additional repo-rev or maintainer-rev was selected because primary review retains cross-tier contracts, ownership, projection, documentation and simplicity coverage; no separate materially different abstraction owner remains unassigned. All selected reports were obtained. These omissions leave no uncovered expertise requirement. Validation rejected the proposed cross-principal digest conflict on source counterevidence, and consolidated the two finite-receipt lifetime proposals. No validator-origin blocker remains unvalidated.

## Reconciled coverage matrix

PASS rows apply to the stated behavior and evidence, not a blanket task acceptance. FAIL rows reference retained findings. UNRESOLVED denotes the expressly deferred integration input.

| Requirement and scenarios | Implementation and inspected assertions/execution evidence | Result |
|---|---|---|
| REQ-012; S01a/b | vala-bifrost-redux/src/usage.rs meter_rows/add_sizes and usage/tests.rs substantively assert widths, nulls, content lengths, visible recursive values, dictionary/run-end/slice equivalence, Variant, unsupported-type refusal and hourly grouping. Supplied scoped owner run: 10 passed. Real accepted-row journey asserts 30 bytes/3 rows through Rust HTTP. | PASS |
| REQ-012; S01c | usage_source uses trusted tenant/table identity, excludes usage output and SYSTEM_OWNER, maps every current namespace to the closed source set. Inclusion/exclusion assertions inspected. Future TASK-006/008 producer integration remains a change seam, not invented here. | PASS |
| REQ-013; S02a/b | member_stager → versioned hot-stage record → claim manifest → fenced file-list transaction carries summaries; pending replay checks identical payload. Recovery journey retires WAL, restarts from retained stage and reconciles an ambiguous publication, asserting 60 bytes/6 rows. Source and supplied execution/mutation records support this path. | PASS |
| REQ-013; S02c | Incoming append/WAL/group-commit files unchanged. New traversal runs on the existing persistence CPU lane; contribution SQL runs in background publication; projector work is background. The admitted-row journey ACKs while projection has not run, then reports published backlog. No extra incoming-append usage lock/send/SQL/sync/ACK was found. | PASS |
| REQ-012/014/015; S03b/S04c/d | Immediate upload replay and live-receipt takeover are asserted, but completion remains replayable and delayed delivery offers remain possible after their only dedup receipt can leave custody. FIND-TASK-004-1 retains both post-cleanup cases. | FAIL |
| REQ-012/014; S01c/S03a/b | Shared inventory metadata/content path and the Card artifact length assertion work for covered uploads. Existing PayloadObjects::persist omits inventory completion for retained binary capture. FIND-TASK-004-2. | FAIL |
| REQ-015; S04a/b | UsageCustody::claim persists grouped body, ID and membership before send. pg_usage_custody assertions exercise grouping, row/body thresholds and further claims; production bounds are 4096/1 MiB. Source permits an oversized first contribution alone; discovery did not establish a supported production contribution exceeding the configured bounds, so no speculative oversized-input finding is retained. | PASS for exercised bounded claims |
| REQ-015; S04c/d | SQL and Scribe journeys assert identical takeover, live-lease exclusion, once-only resends while receipt retained, unresolved receipt protection, and another tenant's progress. Compact resolved identity lifetime is separately failed above, rather than inferred from those passing assertions. | PASS for unresolved/live-receipt paths |
| REQ-016; S05a | Rust hourly journey checks nonzero exact source counts, range, rollout cutoff, retained bound, storage, another tenant's zero result, no-grant stable refusal and invalid range. Service binds time parameters and tenant physical authority. Pure fold/retention assertions and supplied runs inspected. | PASS for covered hourly server path |
| REQ-016; S05b independent portions | Legacy hot-stage absence produces no fabricated backfill. A late-summary journey asserts 42 bytes/2 rows in the original hour; rollout cutoff comes from the migration's database timestamp. Source applies a 13-calendar-month read bound. | PASS |
| REQ-016/031; S05b dependency | Physical expiration and consumption of longer configured accounting retention need TASK-009's reviewed Forge/policy output, absent from this candidate. No expiry implementation or proof is claimed here. | UNRESOLVED — TASK-009 dependency, no finding |
| REQ-016; S05c | Published projector backlog has assertions, but accepted/staged unpublished dwell is invisible to freshness and a closed range can appear final. FIND-TASK-004-3. | FAIL |
| REQ-030; S05a | HTTP, shared Rust client, Python, TypeScript and MCP producers/dispatch/projections exist; public wyrd-ai Rust SDK exports omit Usage and usage. FIND-TASK-004-4. | FAIL |
| REQ-016/030; S05a/b | Python/TS/MCP real-server tests assert report shape/refusals without controlled nonzero intake. Production daily read has query-count assertions without result assertions. FIND-TASK-004-5; no numerical implementation error is inferred. | FAIL |
| REQ-030; contracts and repository gates | Architecture updates and generated/client wiring inspected; supplied codegen/lint/type results recorded. Public MCP storage/Python default descriptions contradict behavior, and new private/test/fallible Rust items miss the explicit rustdoc gate. FIND-TASK-004-6 and FIND-TASK-004-7. | FAIL |
| REQ-001/016; S05d | Approved eight-source layout and server-owned stored-byte/Not measured changes follow recorded rulings. Specialist inspected all supplied paired light/dark 1440/390 images with no page-wide overflow in those captures. Adaptive axis and lost legend selection on Table → Chart have no allowed exception. FIND-TASK-004-8 and FIND-TASK-004-11. | FAIL |
| REQ-001/016/030; S05a/c/d | Component test usefully asserts presentation and safe problems but fabricates browserSession.api; actual Usage session/BFF/server navigation/export/error journey is absent. FIND-TASK-004-9. | FAIL |
| Maintainer hard rule 2; Usage read path | Normal report has 2 Oracle statements, but snapshot storage adds per-table catalog/manifest work outside the metric assertion. Existing caches/batched cut are bypassed. FIND-TASK-004-10. Full independent read accounting appears below. | FAIL |
| Non-goals and architecture boundaries | No commercial cap/billing workflow or unrequested CLI is claimed. No benchmark was required or run. SQL custody uses explicit operator tenant binding and tenant-RLS freshness; scanner is corroboration, not proof of SQL semantics. Scribe meter/output recursion and normal physical rewrite exclusions were traced. | PASS within reviewed scope |

## Independent Usage query accounting

Only the new tenant Settings Usage route is added or materially touched as a Bifrost reader. Its server load makes one session-authenticated GET /v1/usage request for a selected UTC calendar month. The HTTP handler delegates to UsageReports::read; MCP uses the same owner. The shared Settings layout navigation addition adds no Bifrost query.

| Trigger | Usage BFF request count | Oracle statement count | Other source-visible work |
|---|---:|---:|---|
| Normal page load | 1 | 2 | Accounting-start SQL, tenant freshness SQL, table roster, per-table catalog/manifest loading, SYSTEM authority/principal and transaction setup |
| Month change | 1 | 2 | Same storage measure despite its all-time semantics |
| Chart ↔ Table | 0 by tracked load inputs | 0 | Local view change; actual browser count lacks executable proof |
| Legend toggle | 0 | 0 | Local component state; lifetime defect is FIND-TASK-004-11 |
| Export | 0 | 0 | CSV data URL from loaded buckets; actual browser path lacks executable proof |
| Permission refusal before read execution | 1 | 0 | Existing authorization/audit refusal |
| API range entirely before retained bound | 1 | 1 | Usage rows short-circuit; object inventory/storage work remains |

The two normal Oracle statements are the grouped usage_hourly read at service.rs:255-268 and the retained-object aggregate at inventory.rs:383-400. Usage binds hour_start >= $1 and < $2 plus meter version; its range prunes daily partitions. The object statement has three logical references to the same inventory, for completed rows and two deletion exclusions, inside one Oracle request. Its all-time semantics require older retained objects, so applying the selected month as a pruning predicate would be wrong. Both bind through the caller tenant's SYSTEM authority/physical tables; a missing literal tenant predicate on those logical tables is not a leak.

Additional explicit read operations include one accounting-start statement, one freshness statement on TenantConn, one table-list statement, and two independent SYSTEM-principal lookups in usage and inventory. Auth/authority/cut and transaction setup add further control-plane work. The full database round-trip total is not the Oracle profile count. The snapshot-storage path adds T SqlCatalog table-load operations, T manifest-list loads for tables with snapshots, and M manifest loads across those tables. Eight concurrent tables is a concurrency bound, not a cap on T. Physical object hits depend on library caching, but this path does not reuse BifrostCatalog's shared metadata/manifest mechanism. FIND-TASK-004-10 covers the avoidable catalog fan-out and unprotected repeat-read shape. No constant total read count is asserted.

Independent report inputs run concurrently, and table/object storage inputs run concurrently. Manifests inside a table are serial. No per-source/day Oracle N+1 was found. The two Oracle statements serve distinct tables/purposes and cannot be collapsed as duplicate identical reads. The separate SYSTEM-principal reads and same-table inventory subqueries are reported as repeated work; no unsupported numerical defect is inferred from their shape.

Aggregation outside SQL exists: the service sums grouped buckets into source/global totals, and the UI sums daily source buckets for stacking/axis/table totals. These are bounded integer sums over SQL-grouped results, not approximate raw-row analytics; no source-proven inexact aggregate was found. Current live-file byte sums process metadata as required by the maintainer's ruling. Exact data-bearing daily result proof remains missing under FIND-TASK-004-5.

The backend regression at wyrd-testing/tests/bifrost/scribe/usage.rs:470-515 observes oracle_query_profiles_total and asserts two for three ranges/granularities. It is real server-backed proof for Oracle statement count only; it does not observe catalog/metadata work. The direct-load fixture assertion observes one fake session request and cannot prove SvelteKit interaction counts.

## Verification and execution limits

The supplied task evidence records focused meter, staged restart/ambiguous publication, custody, receipt, storage, Rust HTTP, Python, TypeScript and MCP execution plus format, lint, codegen, UI component, typing and boundary checks. Their actual source assertions were inspected and credited only for what they establish. Supplied screenshots support the specialist's appearance assessment; they are not executable browser proof or independently candidate-bound runtime captures.

Independent coordinator checks: candidate/base identity and clean initial worktree; cumulative git diff --check passed; `mise exec -- python3 scripts/check_tenant_isolation.py` passed using temporary mise state/trusted config paths. Final identity remains the candidate; tracked source/test changes are absent. Only records in this review directory were written.

The default mise state directory was read-only; temporary state resolved task discovery/execution. Docker CLI exists, but docker info and the canonical `scripts/postgres/with-test-postgres.sh -- true` were denied access to the Colima Docker socket before any tests ran. pnpm 11.20.0 is available; this checkout has no UI node_modules. The warm Cargo cache is outside the sandbox's writable roots and was not mutated. No new Cargo/database/browser journey run is claimed. These are environmental limits, not product findings or behavioral test failures. No production edits, commits, pushes, configuration changes, benchmarks or synthetic load occurred.

## Findings, remediation and next acceptance

Retained: FIND-TASK-004-1 through FIND-TASK-004-11, as defined in findings-validation.md. Available but inadequate proof is FIX_REQUIRED, not BLOCKED. The source defects and mandatory gates are within settled approved behavior; no spec clarification is required to make the specified corrections. No prior remediation or convergence assessment applies to this first review.

Remediation: `changes/active/wyrd-ui-refresh/review/TASK-004-r1/TASK-004-R1-accounting-and-proof.md`. It retains both cleanup/reoffer closure paths, uses existing owners and focused journey runners, preserves valid prior evidence and keeps TASK-009's dependency explicit. After correction, provide a new immutable candidate and updated original-task evidence for focused independent re-review. This review neither implements nor authorizes integration.
