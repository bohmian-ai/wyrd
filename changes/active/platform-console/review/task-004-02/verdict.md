## Verdict — FIX_REQUIRED

Round `task-004-02`. Verified the base HEAD, manifest SHA-256 and all 63 candidate file hashes. Read-only audit completed without executing tests or modifying files. The 75 waived file-size violations are excluded.

### Blocking implementation defects

| Finding | Confirmed defect and required correction |
|---|---|
| **FIND-004-1** | `query/floor.rs:557–588,779–803` accepts `sqrt(status)` and `left(status, 'bad')`. Enforce concrete operand types and positional signatures before Oracle submission. |
| **FIND-004-4** | `VerifyPage.tsx:407–426`, `ObservePage.tsx:466–484` bypass the in-flight guard during unheld Live refreshes. Coalesce the entire refresh cycle through settlement and discard obsolete held responses. |
| **FIND-004-5** | `ExecutionPage.tsx:120–130,299–307,911–917` reads `needs` instead of `depends_on`, loses invocation coordinates and lacks report/finding selection. Preserve exact producer identities and authored dependencies through reload and Back. |
| **FIND-004-7** | **Regression.** `verifier_executions.rs:3429` always returns `group: None`. `inspection.rs:596–628` consequently supplies empty membership to `search.rs:780–798`. Resolve the authorized recorded group snapshot within the approved read budget, including after queue cleanup. |
| **FIND-004-10** | `observe/service.rs:1450–1513` limits raw samples to 20,000 before aggregation, silently dropping later samples or entire selected series. Aggregate the complete selected population within the plot limits. |
| **FIND-004-11** | `queries.ts:695–709` sends `from`, `to`, `where_sql`. `observe.rs:884–895` rejects those fields and requires `highlight_*`. Real Observe-to-Trace navigation can fail. Map the complete originating filter into the typed request. |
| **FIND-004-12** | `DashboardPage.tsx:132–143,214–219` reexecutes panels after layout-only saves. `HomePage.tsx:82–107` executes shared empty layouts. Reuse unchanged results and suppress empty execution. |
| **FIND-004-13** | `QueryPage.tsx:230–266` ignores saved query references in charts and can overwrite them with default or previous inline SQL. Preserve the pinned reference through hydration, preview and save. |
| **FIND-004-14** | `short_links/service.rs:221–234,324–353` accepts Home and Query asset IDs without revisions, allowing later edits to change the shared target. Require paired ID and positive revision on creation and resolution. |

### Blocking evidence gaps

- **FIND-004-6, 15, 18** — `board.integration.test.ts:437–460,631–655,761–811,1087–1157` derives expected Verify IDs from the endpoint under test, uses redundant shared filters, exercises cancellation without approval recovery, stays in tenant A during the claimed Metrics switch, and fabricates a continuation without retrying it. Restore independent expectations, real transitions and the 10,000-span boundary journey. Reconcile `acceptance.md` against those assertions.
- **FIND-004-8, 17** — `pg_verify_search.rs:248,445–495,542–585,626–663` permits empty predecessor history to pass, checks plan text without establishing scan behavior, and tests pre-cancellation only. Prove 30 exact tied predecessors, operation-specific budgets, actual pruning, in-flight cancellation and retained-result transitions.
- **FIND-004-16, 17** — `pg_observe.rs:307–344` explains a superuser lookup and cleanup SELECT fragment. Verify the production tenant-bound lookup and operator DELETE plans, plus configured expiry.

The recorded closure claims in `TASK-004-investigation.md:97–108` exceed the executable assertions. Correct these defects and evidence gaps before acceptance.

**Final verdict: FIX_REQUIRED.**