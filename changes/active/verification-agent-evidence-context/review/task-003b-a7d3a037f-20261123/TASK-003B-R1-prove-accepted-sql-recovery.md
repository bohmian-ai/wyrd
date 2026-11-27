---
id: TASK-003B-R1
kind: remediation
status: complete
original_task: ../../tasks/TASK-003B-merge-authorization-parent.md
review_base: 9b31998b280ab1b28b57bde6c34aaec8dd0cb48f
review_candidate: a7d3a037f7e3893780252ef540bffa29de831d0e
findings: [FIND-TASK-003B-1]
---

# Prove accepted SQL-fenced batches survive restart

## Outcome and boundary

Close the missing positive recovery proof for TASK-003B acceptance entry 3.
An acknowledged deterministic batch must survive next-epoch recovery through
the production PostgreSQL acceptance-fence resolver, while unaccepted attempts
remain absent and retries do not duplicate rows. This is the original
integration recovery promise, not a new capability.

Authority is the original direct-instruction integration task and owning Bifrost
recovery contract. No separate spec, TDD, benchmark or historical RED is required.
The validated gap is [FIND-TASK-003B-1](findings-validation.md); no production
defect has been established.

Current positive WAL restart tests use embedded construction without control
Postgres and bypass SQL fence resolution. The real-Postgres owner test
`scribe::shards::tests::group_commit_crash_between_sync_and_fence_restores_nothing`
proves suppression of its unfenced first attempt, then accepts retries and ends
without another recovery. Preserve its existing crash/refusal/retry assertions.

First check whether an existing equivalent executed assertion already covers
positive SQL-fenced restoration. If so, record its actual boundary, assertions
and candidate-bound focused result; no new code is needed. Otherwise extend the
existing real-Postgres/WAL owner fixture in
`crates/vala/vala-bifrost-redux/src/scribe/shards.rs`: after accepted retries,
reopen a next-epoch owner against the same WAL and SQL authority, recover and
assert the accepted batches restore exactly once. Reuse existing owner setup,
cleanup and restart mechanisms; add no production hook, new persistence layer or
separate test harness.

Keep TASK-003B's five Bifrost history tables, deterministic identities, SQL
coordination boundary and accepted/rejected recovery semantics. Do not change
production behavior merely to produce a test diff, reopen unrelated feature
review, rerun broad SDK suites or change the migration.

## Closure evidence

1. **Accepted recovery uses real SQL authority** (FIND-TASK-003B-1, original
   acceptance 3). Begin with the existing repository-Postgres/WAL owner case,
   establish its ordinary acknowledgement/fence for accepted retries, then
   recover a later epoch through configured control Postgres. Assert exactly
   those accepted rows are restored once. Keep proof that the earlier unfenced
   attempt contributes no restored or duplicate rows. An unavailable or bypassed
   SQL resolver cannot count as this proof. Record assertion locations and the
   focused execution result here. Evidence: no existing equivalent was found:
   `replay_into_owner` had one caller, and the other control-Postgres fixture
   (`shards.rs:7422`) checks published-range suppression only. Extended
   `group_commit_crash_between_sync_and_fence_restores_nothing`
   (`crates/vala/vala-bifrost-redux/src/scribe/shards.rs:9210`), keeping every
   prior assertion. After the acknowledged retry it drops the owner, asserts
   three `vala.scribe_batch_commits` rows for the batch IDs under writer epoch
   2 (`:9321`–`:9325`), opens a third-epoch owner with `control_postgres` set
   on the same WAL root (`:9327`), replays through the existing
   `replay_into_owner`, and asserts exactly three rows (`:9332`). The WAL then
   holds both the unfenced epoch-1 attempt and the fenced epoch-2 retry of the
   same IDs, so a bypassed resolver would restore six and a resolver
   suppressing everything would restore zero. The earlier zero-row assertion
   for the unfenced attempt is unchanged (`:9303`). The first command below
   passed 1/1 (1006 skipped) with repository Postgres; nextest resolved the
   selector to that one test. PASS.
2. **Record the bounded closure.** Update original acceptance entry 3 to identify
   the actual positive SQL-fenced recovery assertion and its run, preserving
   existing recorded limitations and historical review verdicts. Record the
   remediation candidate and any source changes. Evidence: original acceptance
   entry 3 now cites the assertion and run; its recorded limitations and the
   review records are unchanged. Source commit `139229c04` changes only that
   test and its rustdoc in `shards.rs` (31 insertions, 3 deletions); no
   production code changed. `mise run fmt`, `mise run lints` and
   `git diff --check` exit 0. The remediation candidate is the evidence commit
   that follows `139229c04`. PASS.

If extending the existing test, run from the repository root:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p vala-bifrost-redux --lib -P journey --run-ignored=all -E 'test(=scribe::shards::tests::group_commit_crash_between_sync_and_fence_restores_nothing)'"
mise run fmt
mise run lints
git diff --check
```

Confirm the focused selector with nextest list. If equivalent existing proof is
used or the assertion lives in another existing owner test, record that exact
non-weaker selector and setup instead. Document any new/changed Rust test items
under repository rustdoc rules. Run only checks affected by the actual diff;
evidence-only closure does not require formatting/build churn. A newly discovered
production defect or material boundary change returns to the caller rather than
silently expanding this evidence correction. Implementation returns its results;
the maintainer initiates the focused remediation review.
