---
id: CLOSE-01
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-00]
---

# Preserve PR generations, Oracle fixes and recoverable handoff

## Outcome and scope

PR admitted generation storage and the underlying query/recovery path. No PR page packing enters core.

This is a draft, not implementation authorization. Kept engine/table/eight deviation/FIND-8 scope is settled. Any additional schema or protocol returns to the maintainer under A6.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

PR admitted generation storage and the underlying query/recovery path. No PR page packing enters core.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

No panel SQL is introduced here. Own the kept engine/table/producer source hunks named below. Table declaration and five-key layout are read from PR-REVIEWS B/github/pull_request_reviews.rs:25-74 and physical_layout. Keep fields host, repository_id, pr_number, head_sha, generation, observed_at, title, full_name, admission_cause, repository_policy_ref, request_key, delivery_id and typed frozen_members. Layout is daily observed_at, host/repository_id/pr_number/observed_at DESC/generation DESC, with approved Bloom keys.

Recovery sequence: commit admission; generation Scribe ACK; member input/refusal ACK; activate runnable members; set pr_handoff_acknowledged_at for every member. Recovery enumerates null acknowledgment regardless of current/deactivated state, using the approved partial index. No Scribe await holds admission's transaction. Port only FIND-8 acknowledgment column/index/query/flow, finishing it at the existing owner. For tenant-scoped updates use TenantConn/RLS; operator-wide enumeration keeps its explicit operator boundary.

Fix the three named red Oracle cases in STATE.md without weakening them: published_cache_pruning_and_shutdown_are_production_governed, pg_bifrost_selective_predicate_and_projection_prune_distributed_reads, and footer_read_stall_ends_at_query_deadline's cancellation phase. Their presence is known; failure is historical, not a new execution claim. Before running, record their exact existing nextest module names/selectors from the test declaration. The owning lane is mise run test:bifrost:journey:oracle, not a benchmark.

## Exact deletions and tests to rewrite

No additional core deletion outside the specific scope above. Historical source/assertion dispositions are in delete-list.md; never delete historical records.

Use existing pg_github_pull_requests, pg_verifier_executions and bifrost/oracle/sorted_limit, published and distributed tests; no new harness.

## Named branch salvage

Port only the following commit/symbol hunks under delete-list.md, BRANCH SALVAGE. Its per-commit file/range list is the maximum candidate source; the narrower symbol restriction wins. All unlisted hunks are excluded, generated files are regenerated and old evidence is not proof.

Commit a1a62551f:

CLOSE-01: generation table/registration, protected admission, frozen source pins/producer and staged fence. Replace its pre-commit wait/recovery pieces with the approved FIND-8 design; no UI hunks.

- crates/vala/vala-bifrost-redux/src/gate/mod.rs: +48,2, +647,2.
- crates/vala/vala-bifrost-redux/src/namespaces.rs: +30,2, +37, +49, +66, +91.
- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +4104,4, +4109, +4112, +4144,8, +4156,5.
- crates/vala/vala-bifrost-redux/src/tables/github/mod.rs: +1,11.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +1,353.
- crates/vala/vala-bifrost-redux/src/tables/mod.rs: +33, +50, +1295,2, +1314, +1319.
- crates/vala/vala-bifrost-redux/src/tables/staged.rs: +37,3, +58, +73, +82, +183, +192,4, +200,5, +206,10, +283.
- crates/vala/vala-bifrost-redux/src/usage.rs: +177,2.
- crates/wyrd-spec/src/github_connection.rs: +150,2, +153,2.
- crates/wyrd-spec/src/verification/execution.rs: +559,2, +562,3, +567,3, +579,0, +587,0.
- crates/wyrd/wyrd-server/src/components/github/app.rs: +118,0, +124,0.
- crates/wyrd/wyrd-server/src/components/github/delivery.rs: +457, +483,2, +491, +529,5.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +23,9, +38, +45, +60,2, +68, +178,0, +212,0, +424, +464,11, +483,3, +509, +515,10, +526,0, +530,3, +534,3, +572, +599, +734,9, +779, +787,0, +813, +859,45, +979,44, +1095,0, +1126,0.
- crates/wyrd/wyrd-server/src/scribe_outbox.rs: +94,2, +341,4, +746,2, +781,3, +788, +802, +822, +859,3, +2326.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +55,2, +3421, +3769, +3791, +3793, +3795, +3969.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +17,4, +35, +75,4, +102,0, +221,24, +252,9, +264,5, +277,6, +285,3, +430,2, +434,2, +447,25, +476,3, +493, +552,2, +569,5, +614, +620,2, +623, +637,2, +902,3, +919, +923, +928, +963, +986, +993,0.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit ef340bed3:

CLOSE-01: GitHub Forge namespace registration and sorted-limit functional/pruning fixture, not old performance claims.

- crates/vala/vala-sql/migrations/20261127001000_forge_github_namespace.sql: +1,7.
- crates/vala/vala-sql/src/row_types/forge_tasks.rs: +113.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/main.rs: +38.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +1,535.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit 5f7c51896:

CLOSE-01: sorted LIMIT through persisted/live/native sources; keep all changed Oracle source hunks.

- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +1305, +1331,7, +1344,5, +1356,8, +1790,4, +1805, +1809,16, +1833,2, +1841,2, +1874,4, +1892, +1903, +2838, +3642,245.
- crates/vala/vala-bifrost-redux/src/oracle/follower.rs: +567.
- crates/vala/vala-bifrost-redux/src/oracle/live.rs: +449,2, +457,31, +811,8, +849,2, +872,40, +1010,2, +1031,5, +1893,90.
- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +2990.
- crates/vala/vala-bifrost-redux/src/oracle/nested_pushdown.rs: +555, +1287.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit cbff231b6:

CLOSE-01: multi-day bounded-order/pruning scenarios; rewrite assertion count if tied to packed page SQL.

- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +37, +44, +47.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit 04f4b1b9b:

CLOSE-01: approved five-key layout cap and observed_at/generation tie order.

- crates/vala/vala-bifrost-redux/src/catalog/layout.rs: +58, +2251, +2332, +2337, +2339, +2344, +2347, +2349,2, +2353.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +203, +256,2, +280.
- crates/wyrd-spec/src/vala/api.rs: +590.
- crates/wyrd-spec/src/vala/error.rs: +968.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit db7ae8cf5:

CLOSE-01: frozen title/full_name/cause and Repository-reader admission. Preserve parent masking; no broader namespace grant.

- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +4027,2, +4031,2, +4063,2, +5608,2, +5645,11.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +14,2, +30,5, +48,8, +130,6, +223,5, +236,3, +269,3, +287,2, +342,3.
- crates/wyrd/wyrd-server/src/components/github/app.rs: +119,4, +131,2.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +59,3, +89,7, +114, +159,15, +182,4, +202,2, +217,5, +223,2, +287, +289, +313,10, +486, +504, +536,2, +541, +543,8, +564,3, +1052,3, +1094,2, +1098, +1109,5, +1116, +1121,6, +1127,0, +1129,3, +1149, +1170,2.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +54,3.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +470,49.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit 90ceacbc9:

CLOSE-01: frozen admission fixture values only; do not copy evidence records.

- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +414,3.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit a85e4861d:

CLOSE-01: footer-free planning implementation and relevant cancellation/pruning tests.

- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +32,3, +43,0, +63, +64,0, +1245,5, +1263, +1302,6, +1310,18, +1353,2, +1356,4, +1404,2, +1443,5, +1613,3, +1617,8, +1628, +1630,18, +1648,0, +1656,4, +1682,6, +1703, +1733,4, +1807,2, +1826, +1843, +3660, +3721,3, +3729, +3849,54.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs: +3567,5, +5004,5, +5100,2, +5104, +5327,2, +5331.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/published.rs: +304,3, +308,4, +318,2, +321, +324,3, +329,3, +341, +350, +352, +371, +381,10, +393, +397, +401, +404,3, +486, +488.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +72,2, +279,6, +294,0, +298,9.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit e7f27ab4d:

CLOSE-01/03: existing native StatementCapture plumbing and two-size scenario. Discard exactly-one-Bifrost-query expectation; regenerate native declarations from source.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-review-budget.integration.test.ts: +1,122.
- crates/wyrd/wyrd-testing/src/server.rs: +1370,59.
- crates/wyrd/wyrd-testing/src/statements.rs: +37,19.
- sdks/wyrd-sdk-ts/native-testing/src/lib.rs: +58,3, +125,83, +898,26, +977,5, +1006, +1040, +1043,9, +1148.
- sdks/wyrd-sdk-ts/wyrd/tests/support/server.ts: +239,2, +290.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit b73be90b1:

CLOSE-01: newest-first published file order in every session, all production hunks.

- crates/vala/vala-bifrost-redux/src/oracle/analytical.rs: +6817,4, +6822.
- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +3960,81.
- crates/vala/vala-bifrost-redux/src/oracle/live.rs: +813, +819,4, +850, +880,6, +894, +1476,3, +1486,0, +1531,3.
- crates/vala/vala-bifrost-redux/src/oracle/session.rs: +5,4, +24,3.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Also port only uncommitted FIND-8 acknowledgment migration/index/recovery/hand_off and focused recovery-test hunks listed in delete-list.md. Leave the old worktree unchanged.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Prove identical sorted-LIMIT results across live/published/follower/distributed sources, selective file/partition pruning before footer work, and deadline/cancellation/shutdown behavior.
2. Prove recovery after interruption at each acknowledgment/activation boundary, including superseded/closed/refused generations. Frozen generation/member identity never changes. No waiter holds the admission transaction.
3. PostgreSQL EXPLAIN shows verifier_executions_pull_request_unacknowledged for recovery and the applicable tenant/identity indexes. Bifrost EXPLAIN shows observed_at partitions and provider-prefix/file ordering/pruning at 10 and 10000 generations. Permission/metadata counts are captured separately from history: zero PostgreSQL verification-history reads.
4. Viewer/custom Repository-role reads preserve tenant/parent masking and refuse uncovered sources. Retain first-wins frame validation and protected server-only append.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
