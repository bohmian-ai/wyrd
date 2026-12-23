# Domain discovery — acceptance mode, revision 4

TASK-002, 003, 007 and 010. Verified WORKING_TREE at d7d81b501930508cdf38680e3ef962417d508d2a, binary diff SHA-256 035888bfa8ff9bf23e7010543349be4ca6ea2c78f21c670ef4acd9bef6594c48, untracked excluding this review 0327e2637e659c06ffdec9975abee5311a2e8bfc323a5ad4acf9fcf59f27276b. Inspected the test diff and shared B1, Q1 and S1–S2 rerun logs. The four selected server controls passed. The two new domain probes failed at the documented first assertions. No production edit in this diff. No codec, conversion or authorization deferral has exact source and a demonstrated control here. The packet explicitly leaves these extensions open.

## D1 — EVIDENCE_GAP · TASK-002, VE-01/11/12/25

B1 in vala-bifrost-redux/src/tables/mod.rs:1493–1508 correctly detects the six old names through builtin_fqns at 1412. Its passing schema control at 2126 reads the old contracts at 1854–2047. Renaming registrations alone satisfies the inventory. Neither the new admission axis nor actual framed content is compared. S1 in pg_verification_routes.rs:1736–1763 checks judgments, audits and a queue sentinel. A synchronous durability wait or loss of all staged detail after run_direct could pass.

Keep the inventory assertion and replace the obsolete schema expectations with independent fields, partition and ordering checks. Exercise service.rs:656–884,1092 through real local and peer Scribe capture with held, failed and saturated recording, checking reservations, effects, losses and drain at both depths. Compare logical rows, immutable UTC admission across retries, scan bytes and independent root and batch vectors through results.rs and inputs.rs:670,729. Require reordered exact duplicates to decode and corrupted, incomplete or cross-scope frames to fail.

## D2 — EVIDENCE_GAP · TASK-003, VE-02/03/13

Q1 in pg_verifier_executions.rs:420–450 stops at 437 with 42P01 before claim. The passing stale-token control at 1684 verifies fencing. The helper at 492 still counts the old relation and calls enqueue_scheduled on the same TenantConn. That path prepares and accepts directly (queries/verifier_executions.rs:2365), bypassing SubmissionSink at submissions.rs:312–316. Even after updating the helper, any constant 32-byte digest and a pending flag never cleared can pass. Only the claim ID is compared with the returned row. No second tenant participates.

S1 at pg_verification_routes.rs:469–540 checks keyed replay and conflict. S2 at pg_verification_groups.rs:1397–1504 holds SQL, then compares transaction IDs and cursor changes. pg_github_pull_requests.rs:1375–1418 checks a suspended actor's refusal and empty claim. None establishes root provenance, lost-response recovery or a late ACK losing activation.

Keep a typed SQL seam with the renamed fixture at cutover. Compare the known pair with storage and returned claim, clear pending before claim to observe it reset, and check status versus renewal/progress changes and tenant isolation. Extend S1/S2 with real acknowledged input bytes, independent ACK and transaction holds, rollback and response loss, concurrent generation and replay. Race late ACK against cancellation and supersession. Check absent pairs, no effects or dispatch, and retained pending work on temporary failure.

## D3 — VIOLATION · TASK-003, SQL owner rule

wyrd-sql/AGENTS.md:53 requires named mapping. Both new query_as tuple reads at pg_verifier_executions.rs:433–449 map by position, including two bigint fields. A reordered projection can exchange revision and version. Use named Row access or a named FromRow projection for both reads. The tenant connection itself is appropriate.

## D4 — EVIDENCE_GAP · TASK-007, VE-15/16/17/20

The S1 editor read and S5 retired-row control cannot detect disclosure of a competing branch, cross-grant counts or a same-digest File substitution. No selected test exercises the new Oracle grants or measured read budgets. See wyrd-security-posture.md:317–335, service.rs:293,392 and wyrd-testing/tests/bifrost/server/verification_runtime.rs:465–589,1066.

Exercise current parent and sensitive rights, denial and surviving grants across deletion and retirement on the supported surfaces. Compare exact File identity and selected content. Run disjoint grants over mixed hidden and visible branches across activation, terminal selection and compaction locally and on peers, including joins, aggregates and paging. Check positive IDs, request, SQL, Oracle and wave counts at 1 and 50, an extra-lookup control, seeded plans and pruning.

## D5 — EVIDENCE_GAP · TASK-003/010, VE-13/24/25

Q1 starts a fresh PgFixture. A replacement table that loses prior rows, grants, forced RLS or notification dependencies could satisfy it. No selected case drives the migration lease in pg_migration.rs:38–50 or the two releases required by deployment-and-release.md, Verification queue cutover.

Exercise fresh and populated two-tenant installs, comparing OID, data, grants, constraints, indexes, trigger, notification, renewal, claim and completion. Check pending-index plans. Rehearse snapshots 3–7 and all dispositions against a drained cut, block ambiguous inputs before rename, prove old-binary recovery on abort and forward restart either side of pointer installation. Verify exact details, deadlines, replay, grants and delivery without new effects before separate enforcement.
