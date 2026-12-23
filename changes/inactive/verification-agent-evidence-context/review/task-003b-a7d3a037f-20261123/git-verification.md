# Read-only Git verification

Executed during independent review; no source or Git state changed.

```text
git rev-parse HEAD
exit: 0
a7d3a037f7e3893780252ef540bffa29de831d0e
```

```text
git show -s --format=%H %P d85a22b8d
exit: 0
d85a22b8d34a6e0dd0faaa5647f67895a0811422 9b31998b280ab1b28b57bde6c34aaec8dd0cb48f 05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285
```

```text
git merge-base --is-ancestor 9b31998b280ab1b28b57bde6c34aaec8dd0cb48f a7d3a037f
exit: 0

```

```text
git merge-base --is-ancestor 05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285 a7d3a037f
exit: 0

```

```text
git rev-parse --verify -q MERGE_HEAD
exit: 1

```

```text
git diff --quiet
exit: 0

```

```text
git diff --check 9b31998b2 a7d3a037f
exit: 2
changes/active/bifrost-write-throughput-and-retention/design/reviews/cpu-b.md:936: new blank line at EOF.
changes/active/stored-secret-encryption/review/task-002-r1-52f69ed2d/TASK-002-R2-shared-google-credentials.md:171: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/logs.sql:55: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/metrics.sql:123: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/statstrip.sql:149: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/traces.sql:103: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/variants.sql:307: new blank line at EOF.
changes/active/verification-workflow-ui/design/query-audit/verification.sql:260: new blank line at EOF.
examples/finance-release/finance_service.ts:60: new blank line at EOF.
```
