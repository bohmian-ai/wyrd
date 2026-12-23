# TASK-003 focused UI performance remediation review, r3

PASS

The merge-hold sharing race is corrected for analytics and principal Access writes. Their committed revision reaches the existing shared AuthorityCache fence before the successful response. FIND-TASK-003-17 and FIND-TASK-003-18 remain closed. No blocking finding or remediation task remains within this focused review.

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-003-r3.
- Base: 9ade091e778c5842df2e3f04e965f9882c6bf229.
- Candidate: 75c9ab0512fc1f8edbb1786b2acf992d95cc9a9a; detached HEAD unchanged during review.
- Reviewed remediation: git diff 9ade091e7 75c9ab051. Four files change: task evidence, AuthorityCache visibility/documentation, analytics access finalization and principal access finalization. Source and tests remained immutable.
- Contract: approved SPEC-wyrd-ui-refresh revision 6, REQ-007–011 and REQ-030; tasks/TASK-003-saved-analytics.md, including UI performance remediation and UIPERF r2 merge-hold.
- Prior closure: review/uiperf-003-r1 records and the external r2 verdict and findings-validation under /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-003-r2/changes/active/wyrd-ui-refresh/review/uiperf-003-r2/. The r2 candidate is this review's exact base.

Governing references: current maintainer instructions; the revised wyrd-task-review/SKILL.md in /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills; root AGENTS.md and applicable SQL transaction rules; changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md; implementation-plan.md hard rule 2; architecture/wyrd-design.md saved analytics ownership/access/execution; architecture/wyrd-security-posture.md authorization freshness, tenant binding and audit; architecture/bifrost-design.md audit ownership. No new product authority is inferred from passing tests or review findings.

## Independent coverage and navigation

A fresh remediation validator independently checked prior finding closure, affected consumers, performance assertions, evidence and repository invariants, and wrote findings-validation.md. A separate domain specialist inspected authorization revision concurrency, commit ordering, cache fill/install races, notification propagation and sibling writers. The calling role coordinated and records their reconciled conclusions here. The specialist report was returned directly and is incorporated below; no additional report file was created.

Additional discovery, repository, maintainability and recovery specialists were omitted because the bounded diff adds no storage mechanism, wire contract, dependency, recovery subsystem or UI layout. The validator covered remaining rules; the domain specialist covered the materially affected shared security state. Neither found a proposed blocker requiring a further validation pass.

Navigation: analytics grant/revoke → commit_access; principal role/binding/group/membership writes → commit_change; committed authorization revision → AuthorityCache::observe → usable/cached/fill/install; cross-replica notification → notify → the same observe fence. Relevant proof remains in authority.rs, pg_analytics.rs, the authority single-flight integration test, SQL role-binding plan tests and UI request/picker tests.

## Reconciled coverage matrix

Locations are repository-relative. authority.rs denotes crates/wyrd/wyrd-auth/src/authority.rs; service.rs denotes crates/wyrd/wyrd-server/src/components/analytics/service.rs; access.rs denotes that server's components/principals/access.rs.

| Requirement or closure | Implementation and inspected proof | Status |
|---|---|---|
| Merge-hold diagnosis; REQ-009 sharing | Warm cached authority formerly preceded delayed self-NOTIFY. service.rs:1815–1826 observes the advanced revision after commit, before response, for grant and revoke. Existing pg_analytics tests immediately read/list as the recipient after sharing and revocation; the task records 6 failures in 21 pre-fix suites versus 8 clean post-fix suites. | PASS |
| Principal access consumers | access.rs:60–78 applies the same post-commit fence to role, binding, group and membership mutations. Task records 11 passing principal role/component tests. Failed commits do not announce uncommitted authority. | PASS |
| Monotonicity, concurrent writers and fills | authority.rs:912–918 takes max under the shared mutex; usable:507–511 requires snapshot revision at least observed. install:879–901 and fill:820–825 prevent older in-flight snapshots becoming usable. Existing tests at :1732–1794 assert stale-load rejection and fencing during initial load. | PASS |
| Hot-path SQL and cross-replica freshness | Cached hits remain memory-only; invalidation reuses shared read-through. Existing authority single-flight test asserts eight cold requests share one state read, warm hits add none and notification causes one successor read. notify:929–945 calls the same observe owner. | PASS |
| Shared-root correction and sibling writers | Both affected commit paths reuse AuthorityCache::observe, without duplicating fence logic. Other authorization writers retain the narrower freshness contract discussed below. No universal authorization transaction framework is required for this closure. | PASS |
| FIND-TASK-003-17; UIPERF-003-3 | Unchanged scoped/keyset access listing fetches at most 101 and returns 100; recipient dependency lookup is independent of displayed pages. SQL assertions pin indexed order and bounds; handler assertions pin 1/105-grant statement parity, exact 100+5 traversal and dependency access beyond page one. | PASS, closed |
| FIND-TASK-003-18; REQ-011 | Unchanged picker forwards cursor and retains loaded choices/draft. BFF request assertions and the real dashboard journey reach the oldest of 101 charts, save its exact pin and reopen/render it without eager page requests. | PASS, closed |
| Hard rule 2 and mandatory evidence | Original table contains HTTP, SQL/Bifrost, sequential waves and six historical median comparisons. Count assertions and bounded-page supplement remain consistent; no per-row requests, new cache, materialized view or framework are added. | PASS with historical timing limit |
| Tenancy, SQL, audit, durability and contracts | No SQL text, migration or wire shape changes in r3. Existing TenantConn boundaries, revision advancement, forced RLS, mutation responses, pinning and audit paths remain. Changed fallible items have Errors rustdoc and retain WyrdErrorResponse transport; no generated projection is newly required. | PASS |

Inherited indexed-query evidence cites migrations 20261125003000_analytics_assets.sql for tenant-leading keys and forced RLS; 20261126003000_analytics_listing_indexes.sql for kind/family ordered listings; 20261126060000_auth_role_bindings_scope_key.sql for tenant/scope/id ordered paging; and 20261119000000_scoped_authorization.sql for binding tenant keys and forced RLS. This remediation introduces no new SQL requiring an additional index or statement budget.

## Remaining authorization writers

The user, service-account, API-key, revocation, role, callback, issuance and platform provisioning writers still relying on NOTIFY are not silently declared immediate-read consistent. A warm snapshot may briefly retain suspended-account or revoked-key authority before learning the revision. The owning architecture/wyrd-security-posture.md:995–1017 explicitly permits healthy-replica propagation within five seconds; server auth/revoke.rs:20–24 documents that bound for issued tokens. No evidence establishes a violation of that bound here.

The shared-owner rule is satisfied by putting revision fencing in the existing AuthorityCache::observe and reusing it from both affected commit owners. Transaction finalization remains caller-owned, as required by the SQL directory rules. Once a newer revision is observed, no older snapshot may authorize; that stronger known-revision invariant remains enforced. Requiring immediate visibility for every unrelated writer would add a guarantee beyond their current freshness contract. This scope decision rests on the owning contract and affected supported journeys, not correction cost or an assumption that unrelated stale reads are harmless.

## Evidence, limits and convergence

The task's original latency table describes five timed runs after warm-up against the same seed and in-process server/Postgres setup, with historical pre-fix identities d8fe1a381/ea8f60ea1. These are representative historical medians, not fresh measurements of 9ade091e7 versus 75c9ab051. The pagination supplement discloses no new timings. This round's repeated-suite results address intermittent correctness; they are not a latency benchmark or a measured dispute of an audit target.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-003-r3-checks.log ends with exit 0. It records workspace Clippy, UI checks with zero errors/warnings, 176 passing UI tests and codegen parity. The task records repeated pg_analytics suites and principal tests; those runtime results are implementer evidence, not independently rerun output from this review. Existing immediate-read assertions and cache tests were inspected. The repeated suites do not claim deterministic suppression of self-NOTIFY.

Review-time mise exec -- docker info failed with permission denied at the Colima Docker socket. Repository Postgres/Bifrost/browser reruns were unavailable; supplied evidence and source inspection were used as explicitly authorized. git diff --check 9ade091e7 75c9ab051 passed. No benchmark was run or requested.

This round addresses a missed intermittent shared-cache visibility defect discovered after r2 PASS, not a reopening of closed pagination requirements or an expanding product requirement. The correction converges at the existing revision fence; both independent reviewers found no remaining blocker in the assigned scope. Only this review directory was written; no source/test changes, commit, push or Git configuration changes were made.
