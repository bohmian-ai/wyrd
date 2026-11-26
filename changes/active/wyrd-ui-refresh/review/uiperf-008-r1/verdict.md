# TASK-008 focused UI performance remediation review

Verdict: FIX_REQUIRED

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-008-rr1x.
Base: 913ff3ab5a3168ff06a1caf095746561e5625371.
Candidate: 9814f0fc96a4d7cbf7979f58f60116b442ea984c, detached.
Reviewed remediation range: git diff 913ff3ab5 9814f0fc9. The base is an ancestor of the candidate. Initial tracked worktree was clean. Only this review directory is changed by review.

Contract: SPEC-wyrd-ui-refresh revision 5, approved; original task changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md. The task's older spec_revision metadata does not supersede the approved specification. Scope is closure of UIPERF-008-1 through UIPERF-008-6 in review/ui-performance-audit/TASK-008.md and affected paths, not a repeat of the entire RUM acceptance review.

Applied the current maintainer instruction, implementation-plan.md hard rule 2, REQ-028/029/030, Browser RUM in architecture/wyrd-design.md, resource visibility in architecture/wyrd-security-posture.md, Bifrost read ownership, root/nested AGENTS.md, changes/spec-driven-development.md, agent_docs maintainer/Rust/error/surface guidance, TESTING.md and UI conventions. The maintainer-worktree wyrd-task-review/SKILL.md explicitly supersedes the checkout skill. No new product requirements are introduced.

## Independent boundary coverage

A fresh remediation reviewer checked all six prior findings, UI navigation, object work, test assertions, measurements and contract projections, and wrote findings-validation.md. A separate domain review covered SQL plans/indexes/bounds, tenancy, authorization/audit, source-map identity/tombstones, and Performance semantics. Both independently confirmed the incomplete UIPERF-008-3 fix. A further fresh focused source check independently confirmed the proposed UIPERF-008-4 proof gap before retention. The calling role assembled this verdict from those independent results.

No separate lifecycle or recovery reviewer was selected: this diff adds no durable state machine or recovery mechanism, and the SQL/domain and remediation reviews cover affected failure paths. No broad repository or abstraction specialist was needed: conventional query, route composition and bounded worker changes remain in existing owners. Selected independent coverage is complete; there is no unvalidated new blocker.

Navigation: UI rum/+layout.server.ts boots the composed read; (explorer)/+layout.ts and +page.ts split view and drawer dependencies; rum-host.ts and server/rum-explorer.ts project URL and BFF reads. Rust routes.rs calls Rum in service.rs, which owns permission checks and delegates to rum/sql.rs for Bifrost and wyrd-sql queries/rum.rs for Postgres. Wire contracts live in wyrd-spec/src/rum.rs with shared client and SDK projections. Tests cover these seams in ui-rum.integration.test.ts, Rust SDK integration/rum.rs, owner unit tests and SQL pg_tests.

## Reconciled coverage matrix

Locations below are relative to their owning RUM modules unless expanded. PASS carries forward only unaffected prior evidence; it is not a fresh suite execution.

| Existing requirement / finding | Implementation and inspected proof | Result |
| --- | --- | --- |
| REQ-029; UIPERF-008-1 bounded latest artifact identities | queries/rum.rs:355–374 uses deduplicated identities and lateral ordered LIMIT 1, projecting identity/id/deleted only. service.rs:1250–1305 preserves debug-id fallback and tombstone unavailable behavior. Migration 20261125008100_rum_read_indexes.sql:8–15 provides tenant/application/path-release and debug-id history indexes; 20261125008000_rum.sql provides RLS and tenant keys. pg_tests:476–563 seeds 5,000 history rows per identity and asserts two winners including a tombstone and indexed probes. Rust SDK rum.rs:1252–1341 pins one artifact statement at runtime. | PASS, closed |
| REQ-029; UIPERF-008-2 distinct bounded object work | service.rs:1654–1687 admits before GET, bounds concurrent map work and releases raw bytes per map. Tests :1946–2042 assert distinct live work, exactly one GET for 50 absent/present frames, one attempt per distinct map and peak within two permits. Existing expired/tombstoned/source-access journeys preserve observable mapping states. | PASS, closed |
| Hard rule 2; REQ-028; UIPERF-008-3 combined Performance range work | sql.rs:109–145 returns tagged sections in one execution but independently scans EVENTS four times. UI test :444–467 pins B1 and the extra detail execution; runtime SYSTEM lookup pin exists. Repeated physical range work remains explicitly admitted in task evidence. Before/after timing does not dispute the shared-scan target. | FAIL, partial closure; UIPERF-008-3 |
| Hard rule 2; REQ-028; UIPERF-008-4 composed boot and navigation | Split loaders reuse mounted data without a data cache; explorer shares application metadata. UI test :376–467 pins initial H1, detail-only H1/B1, close H0/B0, range/tab reads and deep-link H1/B2; :487–503 covers empty/missing app. Required runtime pin for the composed boot's single application SELECT is absent: SDK capture covers get_error/get_performance, not get_explorer. Source structure is credible; required execution proof is incomplete. | FAIL, partial closure; UIPERF-008-4 |
| Hard rule 2; REQ-028/030; UIPERF-008-5 bounded accessible selector | queries/rum.rs:158–210 filters service families before keyset LIMIT, includes selected app by key and lookahead. Existing tenant/name key plus migration 20261125008100:19–20 tenant/service/name index support probes. pg_tests:575–627 checks filtered page/selected row and plan. SDK bounded-page journey checks continuation/invalid sizes; UI :707–728 checks 102 applications, selected app outside first page and one manual next-page request. | PASS, closed |
| Hard rule 2; REQ-028; UIPERF-008-6 bounded rates with exact totals | SQL calculates exact distinct-rate count and coverage, returns at most 16 rates and bounded resources; final-vital window preserved. Rust SDK rum.rs:1183–1242 asserts 17 distinct rates, 16 sorted returned, exact 17/17 coverage and resource limit 1. | PASS, closed |
| Applicable tenancy, audit, correctness and contracts | TenantConn binds caller tenant and FORCE RLS applies. Explorer retains per-section permission/audit checks; source originals remain separately gated. No new durable mutation/recovery path. Typed request/response owners remain wyrd-spec; generated TS and authored Python/native/client projections track pagination/count contracts. Changed fallible owners/handlers include # Errors and use existing WyrdError. No new cache, materialized view or framework. | PASS within affected scope |
| Mandatory performance evidence | Required H/P/B/waves/median table and raw five-run samples are present; reported medians are consistent. P is openly source-derived. Timings are at ea8f60ea1 and 0203ea967, not the final candidate. Both commits resolve and measured after commit is an ancestor; relevant main paths are unchanged apart from paging and a statement-pin adjustment. Historical timings support reductions achieved, not a sound dispute of scan reuse. | Partial evidence accepted; does not close UIPERF-008-3 or 4 |

## Evidence and limits

Directly inspected the supplied review-uiperf-008-rr1x-checks.log. It records successful workspace/server Clippy, UI type checks with zero errors/warnings, 14 test files / 169 tests passed, and codegen checks, followed by exit 0 at line 199. Additional appended Clippy output finishes successfully but the actual final line is a Finished message, not an exit marker. No failure is inferred from that logging detail.

Behavioral executions are supplied implementation evidence in the task's UI performance remediation section, checked against actual assertions: owner units, SQL/Postgres tests, Rust/CLI, Python, TypeScript and real UI journeys. They were not rerun by this review. This review used source inspection and supplied evidence; no fresh browser latency measurements or external-service runs were performed. git diff --check 913ff3ab5 9814f0fc9 passed. No broad gates or generated/source mutations were run by review.

## Disposition

Four findings close; UIPERF-008-3 and UIPERF-008-4 remain partially open. Their full validated records appear once in findings-validation.md. This is the first focused performance remediation review; the remaining work is incomplete original correction/proof, not expanded scope or a new product requirement. No spec revision is needed.

Remediation: TASK-008-R1-performance-closure.md in this directory. Required independent validation is complete. Acceptance awaits its two bounded closure scenarios.
