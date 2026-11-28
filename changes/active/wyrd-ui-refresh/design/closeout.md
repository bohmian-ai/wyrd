# wyrd-ui-refresh closeout

Status: exploring

Current state lives in `../STATE.md`. This file is the closeout proposal; the
maintainer owns every decision in it.

Current query-design direction (2026-11-27): the maintainer requested a full
redo of the query analysis. Earlier target SQL in this file, the audit and r1/r2
drafts is evidence to reassess, not approved replacement SQL. Use simple,
readable queries per actual page need. Nesting requires a demonstrated need
that a flat query or separate bounded read cannot reasonably satisfy. The
agent's nested `frozen_members` PR read proposal and UNNEST-based PR assembly
are withdrawn. The maintainer has approved a flat PR-to-execution row model
below; concrete fields/keys still need to be reconciled with the existing
admission records. Preserve settled user-visible outcomes and independent verification.

## Problem

The UI refresh was meant to make pages match the approved mocks and load with
few, bounded queries. Instead:

- **Query packing.** Page queries grew into packed, hard-to-read SQL.
  - Example: TASK-002 `overviewQueries` (`packages/ui/src/lib/observe.ts` around line 1311). It merges charts, totals and Service choices into `GROUPING SETS` statements, then splits the rows apart in TypeScript (`flagged`, `foldEnvironments`).
  - It turns the Service filter into `CASE` flags instead of a `WHERE`.
  - It deduplicates spans in UI SQL (`GROUP BY trace_id, span_id`).
- **Endless review loops.** Reviews kept returning FIX_REQUIRED, and each remediation added machinery: proof harnesses, extra findings, scope.
- **Scope drift.** Three things together pushed the work far past the page:
  - diagnostician proposals were forwarded without a simplicity check;
  - orchestration errors (wrong rules cited, Postgres reads proposed, a mock misdescribed);
  - an implementer-claimed "ruling" that was never recorded.

## Desired outcome

- Every UI-refresh page shows what its approved mock shows.
- Each page or panel reads with plain, literal, parameterized SQL:
  - `WHERE` on tenant, time range and the stamped built-in columns;
  - `GROUP BY` on those columns or `date_bin`;
  - `ORDER BY … LIMIT`.
- The page's statement count is fixed, not minimal.
- No packed or convoluted query remains in merged or open work.
- The change packet closes one task at a time, in a fixed order.
- The rules that caused the drift are changed so it does not recur.

## Constraints and non-goals

- **Kept (maintainer):**
  - The Oracle and Bifrost bug fixes on the PR-REVIEWS branch: footer-free planning, newest-first file order for sorted LIMIT.
  - The `pull_request_reviews` table and its approved deviation fixes.
- **Dropped (maintainer, 2026-11-27):** FIND-8-specific history acknowledgment
  and recovery machinery; see the disposition below.
- **Maintainer drives:** no implementer or reviewer runs without explicit maintainer instruction.
- **Prior rulings stand:** the rulings at the end of `implementation-plan.md` remain in force unless this design revises them.
- **Non-goal:** new Bifrost features beyond the kept fixes.
- **Non-goal:** new test frameworks. The native StatementCapture hook already built for FIND-10 is reused, not extended.

## Why it happened

Each cause, with its evidence:

1. **Plan hard rule 2** (`implementation-plan.md`, "Maintainer hard rules", 2026-11-25). It says each task "removes N+1 and duplicate queries, **combines same-table/range reads**, runs independent reads concurrently, and proves partition-pruning predicates and exact aggregates", and that "no implementation is approved until the UI is optimized".
   - "Combines same-table/range reads" is the direct instruction that produced the `GROUPING SETS` and flag-column packing.
   - "No implementation is approved until optimized" made every review open-ended.
2. **The orchestrator's audit and review prompts** (scratchpad `uiperf-review-TEMPLATE.md`, `uiperf-TASK-002.md`).
   - They said "every page load and interaction reaches its data in the fewest round trips and SQL statements" and "Any per-row request is a defect, including bounded ones".
   - "Fewest statements" rewards packing. Nothing rewarded simplicity or checked mock alignment.
3. **AGENTS.md "Reads have budgets".** It pins statement counts at two sizes plus EXPLAIN for every changed read.
   - That is correct as a ceiling on per-row growth.
   - But it was applied as "minimize", and every proof gap became FIX_REQUIRED, so reviews looped on evidence instead of behavior.
4. **Data guarantees leaked into the UI.** A suspected duplicate-span-on-retry case was handled in UI SQL instead of being proven, or fixed, at Bifrost ingest.
5. **The orchestrator failed to filter.**
   - Reviewer and diagnostician output was forwarded as instructions.
   - A repeated FIX_REQUIRED was not treated as a design signal.
   - Engine, table and migration work was started under a UI task without first asking whether the page needed it.

## Proposed implementation

### A. Prevent recurrence

These are proposals; the standards are not edited until the maintainer disposes of each one.

1. **Revise plan hard rule 2.** Replace "combines same-table/range reads … no implementation is approved until the UI is optimized" with:

   > Use common sense when writing SQL. A page lookup is a plain SELECT: WHERE on tenant, time range and the stamped columns, GROUP BY, ORDER BY, LIMIT. One query per panel is better than one giant packed query. For example, never merge panels with GROUPING SETS or flag columns that code then splits apart. The page's query count must not grow with the number of rows; it does not need to be minimal.

2. **AGENTS.md "Reads have budgets": add one sentence.**

   > Budgets are ceilings that must not grow with rows, not targets to minimize; prefer one plain statement per panel over packing reads together.

   Keep the two-size StatementCapture and EXPLAIN rule.

3. **AGENTS.md "Code": add one sentence.**

   > UI and page SQL never compensate for a storage guarantee (duplicate rows, missing columns); fix it at the owning Bifrost or server component.

4. **Review prompts (packet and orchestrator).**
   - Every review first checks the page against its mock and checks that each query is plain.
   - A finding must name a user-visible defect or a real budget violation, and must write the plain fix.
   - A proof gap alone is FIX_REQUIRED only when the behavior itself is in doubt.
   - After two FIX_REQUIRED rounds on one task, the review stops and escalates to the maintainer instead of issuing a third.
5. **Task packets.** Each page task lists the mock panels and the target SQL for each panel, literally, before implementation starts. Implementers implement that, not a minimized alternative.
6. **Preference (Wyrd Factory).**

   > Proposals from reviewers or diagnosticians that add a table, migration, engine change or new harness are presented to me for approval before any implementer acts on them.

### B. Simplify the code

The complexity audit (pending) lists every convoluted query and its plain replacement, page by page. Each listed query is deleted and replaced with its literal plain SQL. The per-page target query sets are copied here once the audit is reviewed.

Known now: the TASK-002 Overview. Under the mock (`design/mock/src/observe/Overview.svelte`) it has six reads. Each is one statement over `bifrost.telemetry.spans`, `.logs` or `.metrics`, with time range, `deployment_environment` and `service_name` as WHERE predicates:

- Stats and the three charts: root spans (`parent_span_id IS NULL`), `GROUP BY date_bin(...)[, deployment_environment]`, count, error count, p50 and p95. The stats row is the same aggregate without the bucket, so it is a second statement.
- Services table: root spans `GROUP BY service_name, service_version, deployment_environment ORDER BY errors DESC LIMIT n`, per D1.
- Error logs per Service: `logs WHERE severity_number >= 17 GROUP BY service_name, service_version, deployment_environment`.
- Recent failures: root spans `WHERE status_code = ERROR ORDER BY start_time DESC LIMIT n`.
- Selector choices: `SELECT DISTINCT service_name, deployment_environment` over the range.
- Signal coverage: per-Service latest time per signal, one GROUP BY per signal table.

### C. Three sequential closeout tasks (approved 2026-11-27)

The maintainer approved this grouping and order in the resumed design session:

1. **Storage and server foundations:** inspect and retain the necessary
   PR-REVIEWS Oracle/Bifrost fixes, resolve FIND-8, and establish server reads
   needed by pages.
2. **Observe and verification:** simplify SQL and SvelteKit loading/rendering,
   preserving the approved mocks.
3. **Cards, Home and settings:** simplify remaining pages, then perform
   integrated verification and the mock walkthrough.

Implementation details and branch dispositions are discussed individually before
being recorded as agreed. This grouping does not approve the old drafts' SQL,
new contracts, or additional machinery. Detailed supplements will accompany the
tasks; their contents are settled through the same discussion.

### FIND-8: dedicated history recovery dropped (2026-11-27)

The maintainer rejected a special recovery guarantee for PR history: pre-Scribe
recording loss is an existing Wyrd boundary. WAL recovers accepted Bifrost
writes; records never accepted by Scribe do not acquire a stronger guarantee
merely because they describe a PR generation. This supersedes the earlier
approval of FIND-8's dedicated acknowledgment/recovery flow.

Task 1 must not carry over:

- `pr_handoff_acknowledged_at`, its constraint, partial index or backfill;
- the dedicated acknowledgment methods and unfinished-handoff scanner;
- recovery-loop integration or tests requiring this stronger history guarantee;
- branch architecture wording asserting the dropped guarantee.

Preserve existing queued-execution admission, input-acknowledgment and activation
guarantees. Remove the compensating waits on an older generation's Scribe
recording inside admission transactions. PR reads must represent missing or
incomplete evidence honestly, rather than promise automatic reconstruction.

Nothing has shipped and no deployed PR data needs an upgrade/backfill. Leave
the frozen worktree intact; the disposition is to exclude this machinery from
the core implementation, not to delete branch work during design.

### PR metadata and verification boundary (maintainer clarification, 2026-11-27)

**The verification engine is an independent capability, not a PR pipeline.**
PRs are one of several ways to trigger a Verifier. The GitHub integration owns
PR semantics and submits work through ordinary queued verifier admission, as
other triggers do. The engine must not acquire PR-specific orchestration,
history state, recording prerequisites or recovery responsibilities.

PR metadata is recorded in Bifrost to surface it in the UI. The GitHub owner
produces that metadata through the existing asynchronous Scribe outbox.
Verification owns its normal execution lifecycle and evidence; it does not
own PR-history recording. Correlating PR metadata with execution IDs for a UI
read does not make PR history an engine dependency.

No verifier-pipeline stage waits for a PR metadata append acknowledgment,
publication, query visibility, or history recovery. Remove the branch's
generation-history acknowledgment prerequisite before staging member inputs,
as well as its compensating waits inside admission transactions. Preserve
ordinary queued-verifier guarantees without adding PR-specific prerequisites.

The UI combines recorded PR metadata with verification evidence through frozen
execution identities. Missing PR history does not block execution or imply that
verification did not run. This supersedes older draft generation-first ACK
requirements; specific table, read and rendering details remain to be settled.

### CLOSE-001: focused decision status (2026-11-27)

Current scope (maintainer): discuss only CLOSE-001 decisions. Observe, Metrics,
Verify page SQL and Cards/settings page work remain in later closeout tasks.
This section reconciles prior approvals; it does not approve a task or new work.

**Already agreed**

- CLOSE-001 owns storage/server foundations and precedes the other two tasks.
- Retain the necessary PR-REVIEWS Oracle/Bifrost behavior: footer-free scan
  planning, newest-first published-file ordering and sorted LIMIT through
  published/live sources. Verify those fixes in the integrated core checkout.
- Retain the GitHub-owned bifrost.github.pull_request_reviews table and the
  approved PR metadata behavior. GitHub records metadata asynchronously through
  the existing Scribe outbox. Keeping the table does not approve every old
  column/member representation or the rejected packed UI query.
- Verification is independent of PRs; a PR submits ordinary queued work.
  No verifier-pipeline stage waits on PR metadata recording or recovery.
- Drop FIND-8's dedicated history ACK column/index/scanner/backfill and its
  stronger recovery promise. Preserve ordinary queue guarantees and Bifrost's
  existing accepted-write recovery boundary. Nothing has shipped, so no
  deployed PR-history upgrade/backfill is needed.
- PR representation (maintainer: "yes"): one plain pull_request_reviews row
  per PR-triggered verifier execution, containing PR identity, review generation,
  verifier_card_uid and execution_id. No nested member arrays or UNNEST-based
  assembly. The PR UI identifies the latest review rows, then uses ordinary
  verification reads for those IDs. This approves the row model, not every
  additional metadata field or a page query.
- Correlate PR metadata and ordinary verification evidence by frozen execution
  identities. Verification history is read from Bifrost, not reconstructed
  from PostgreSQL coordination records. Viewer grants apply to every read.
- A1–A5's intent is already approved. Their exact task wording is being
  clarified in "CLOSE-001 standards wording" below at the maintainer's request;
  the shorthand "readable queries, fixed budgets, existing machinery and no
  endless review loops" is not sufficient implementation acceptance text.

**Remaining maintainer decisions, one at a time**

1. Approve the [concrete flat PR schema](closeout-001-schema.md): 18 authored
   fields, unchanged shared/managed columns, exact nullability, logical row
   identity and the existing daily/five-key layout with member lookup Blooms.
   The proposal retains existing metadata/refusal behavior and scalar CardRefs;
   it removes frozen_members and adds no member_position or verifier endpoint.
   Row grain and verifier_card_uid/execution_id linkage are already settled.
Branch disposition approved (maintainer: "agree"): the
[PR-REVIEWS disposition](closeout-001-disposition.md) identifies each committed
reference's keep/adapt/defer/exclude scope and the dropped dirty FIND-8 work.
The presented list and existing-reader flow are approved. This is behavior
salvage, not a wholesale branch merge. The remaining design work is the exact
flat PR row column/key contract, preserving already-approved metadata behavior.

Server-read question closed for the approved model (maintainer: "agree"):
reuse authorized Bifrost queries and ordinary execution reads. Inspection
confirms those existing owners can read known execution IDs. The PR metadata
source and page queries change; no new verifier endpoint/projection is needed.
See the same supplement for the current and intended reader flow. Concrete
page queries remain CLOSE-002; this does not approve their old SQL.

**Ordering agreed (maintainer: "agree"):** select the latest review using
its recorded timestamp and display that review's independent Verifiers in a
stable name order. Use existing execution identities for deterministic ties.
There is no member_position column. The agent's proposal to preserve binding
order with a new ordinal is withdrawn; GitHub's documented step numbering did
not justify an ordinal for independent Verifiers. This settles the schema
point in CLOSE-001; page-query implementation remains CLOSE-002.

### CLOSE-001 standards wording — clarification proposed for approval

The maintainer requested explicit wording before CLOSE-001 is written. A1–A5
remain the existing decisions; the following operational clarification is not
yet recorded as agreed. Apply it to this change's implementation/review packet,
not as an automatic rewrite of shared review skills or Factory configuration.

1. **Built-in page SQL follows the approved page design.** Prefer separate
   statements per panel; never combine panels using GROUPING SETS, result-shape
   flags or tagged rows decoded by the UI. Joins, CTEs, subqueries and windows
   must serve a concrete approved behavior; fewer statements is not sufficient
   justification. Implementers/reviewers do not redesign approved queries to
   meet an invented minimum-query target. This is a built-in page rule, not a
   restriction on SQL a user authors in Query or on Oracle's support for SQL.
2. **Read budgets are explicit ceilings, not optimization targets.** A changed
   page/read states its maximum HTTP requests, SQL/Bifrost statements and
   dependent waves. Counts do not grow per displayed row; empty/conditional
   paths may cost less. No per-row get/read loop. Count authorization/control
   statements separately rather than hiding them. Retain StatementCapture at
   two row counts (normally 1 and 50). PostgreSQL EXPLAIN checks the intended
   index path; Bifrost checks time-partition/file pruning for the relevant read.
   Bifrost sorts are allowed. A predicate printed in a plan is not proof that
   files were skipped, and it is not a scale/latency claim.
3. **Reuse the existing test owners.** Use WyrdTestServer, the existing GitHub
   mock/native bridge, StatementCapture and existing Oracle tests as needed.
   Tests assert stored/returned facts, ordering, access, failure behavior or
   budgets. They do not pin SQL spelling, placeholder positions, CTE count or
   repeat a shared dependency's tests in every caller. A necessary fixture or
   assertion can extend its existing owner; no new generic harness, diagnostic
   framework, benchmark or synthetic host load is included. Missing mandatory
   verification still blocks completion.
4. **Review the assigned contract; stop automatic review loops.** Only the
   maintainer initiates reviews. Findings need source-backed evidence of a
   contract/invariant violation, supported-behavior regression, budget violation
   or missing mandatory verification. A suggestion is not a new requirement.
   Already-disposed findings are not reopened without new relevant code,
   evidence or a changed approved contract. After the second FIX_REQUIRED
   verdict for the task, stop automatic remediation/re-review and report the
   unresolved issues and options to the maintainer. Do not begin a third round
   without instruction. Stopping is not PASS and does not waive failing gates.
   New tables, migrations, engine behavior, public contracts/filter fields or
   harnesses beyond approved scope return to the maintainer before action.

**Concrete edits owned by CLOSE-001, after this wording is agreed:**

- Amend the repository AGENTS.md budget/Code/Changes clauses according to
  A1–A5 and this clarification; do not weaken mandatory tests or invariants.
- Replace implementation-plan.md's minimum-query/combine-same-table/optimized
  approval wording with the approved rule. Mark obsolete read tables as
  superseded; do not rewrite historical task packets into new requirements.
- Put the applicable criteria and two-verdict escalation in the closeout
  packet's review instructions. No shared skill or hook configuration edit.
- For CLOSE-001 itself, check its storage/writer/Oracle contracts using their
  owning tests. It has no page composition to compare against a mock and no
  requirement to redesign later page SQL or walk every UI page. Page mock and
  exact query acceptance remain in CLOSE-002/CLOSE-003.

**Implementation/research work, not additional product decisions**

Inspect current core/branch deltas, identify the existing writer/read owners,
reuse configured retention when binding reads and diagnose the three recorded
Oracle failures. The exact fix mechanics, command selectors and which files
carry approved behavior are implementation details. A new retention promise,
identity-only read exception or public contract would need a concrete proposal;
none is introduced here. Do not turn unknowns into speculative requirements.

**Next:** inspect the existing admission records to finish the flat row
contract, then present only a concrete unresolved detail. Do not revisit the
approved row model, engine independence, FIND-8 or the approved table itself.

### Historical page inventory — superseded task split

The sequence below is retained as an inventory while its individual items are
reconciled. It is not an executable plan; the three-task sequence above replaces
its eleven-step task split and merge instructions.

The old task branches are not finished or merged. They are kept, not deleted.

Each step below becomes one new task, written by `$wyrd-plan` from the revised spec and this design. Each task packet lists:
- the mock panels, with the audit's target SQL (`review/complexity-audit/report.md`, "Target query sets");
- the code to delete and the tests to rewrite (#28);
- the only commits salvaged from old branches.

Each task is reviewed once under the A4 rules, then merged `--no-ff`.

0. **Standards:**
   - apply A1-A6 and the D1 REQ-005 text;
   - mark `review/ui-performance-audit/*` and the "one joined Bifrost query" clause of `implementation-plan.md:544` superseded.
1. **PR page** (#6, #7, #27):
   - salvage the PR-REVIEWS Oracle commits (`5f7c51896`, `a85e4861d`, `b73be90b1`), the table and the deviation fixes;
   - apply the current FIND-8 disposition above and resolve the three red Oracle tests;
   - replace the page SQL with the audit's history, current and pin reads, with members paged at the owner.
2. **Observe Overview** (#1, #2, #19): the audit's query set.
   - Salvage `bf04f2c1d` (descriptions through `cards.lookup`).
   - Delete `name_version`, `selected`, span dedup, `keyed`/`perService` and chart folding.
3. **Observe Traces, Logs and Metrics** (#16, #20, #27).
4. **Home, Service, Model and Data** (#3-#5, #10-#15, #21). Nothing is salvaged from TASK-001.
5. **Verify and execution detail** (#8, #9, #17). Salvage `verifier_ref` (`175cef55a`, `74f5ecde0`) and the bounded member page. No SDK or MCP projection.
6. **Gateway pages and admin** (#18, #23).
7. **RUM** (#22).
8. **Settings and principals** (#25). Salvage the summary counts and the bounded issuer and Operator pages. No new client-surface projection.
9. **Saved analytics and Registry repositories** (#24, #26).
10. **Closeout:**
    - lints, `ui:check`, `codegen:check` and one gate;
    - a browser walk-through of every page against its mock;
    - the maintainer runs `$wyrd-change-review`.

## Decisions and alternatives

- **A1 (maintainer, 2026-11-27): approved.** Plan rule 2 becomes the maintainer's "use common sense, one query per panel" wording in section A.
- **A2 (maintainer, 2026-11-27): approved.** Two changes to AGENTS.md "Reads have budgets"; the budgets and the two-size StatementCapture rule stay.
  - Add: "Budgets are ceilings, not targets; a plain query per panel is preferred over packing reads to lower the count."
  - Make EXPLAIN storage-specific:
    - PostgreSQL reads show the intended index without a full scan;
    - Bifrost reads show partition and file pruning on the time range and stamped columns.

    "Without a sort" is dropped for Bifrost.
- **A3 (maintainer, 2026-11-27): approved.**
  - AGENTS.md "Code" gains: "UI and page SQL never compensate for a storage guarantee (duplicate rows, missing columns); fix it at the owning Bifrost or server component."
  - The UI span dedup (`GROUP BY trace_id, span_id`) is deleted outright.
  - Step C3 (duplicate-span experiment) is dropped: identical OTLP retries are absorbed by the batch fence (`architecture/bifrost-design.md:259`).
- **A4 (maintainer, 2026-11-27): approved for this change's review prompt.** Every review of this change:
  1. checks the page against its mock first, and checks that each query is plain;
  2. makes each finding name a user-visible defect or a budget violation that grows with rows, and write the plain fix. A missing proof alone is FIX_REQUIRED only when the behavior is in doubt;
  3. after two FIX_REQUIRED rounds on one task, stops and escalates to the maintainer.

  Adding point 3 to `$wyrd-task-review` is the maintainer's own optional edit.
- **A5 (maintainer, 2026-11-27): approved.**
  - Existing packets are not rewritten. Their read tables are only marked as replaced.
  - One new simplification packet per page group lists each mock panel, the audit's plain SQL and the code to delete. Each packet names the old read table it replaces.
  - AGENTS.md "Changes" gains: "Page task packets list each mock panel and its plain SQL; implementers do not write SQL designs into packets."
- **A6 (maintainer, 2026-11-27): approved, widened.** Submitted to Wyrd Factory, pending approval there:

  > Before an implementer acts on a reviewer's or diagnostician's proposal that adds a table, migration, engine change, public contract or filter field, or test harness, present it to me for approval. Fixes to page SQL use the approved plain query; they never add new SQL machinery.
- **Rejected (maintainer, 2026-11-27): never approved.** Both are already on the change branch, merged by `e1b7f022f` "Integrate TASK-002 Observe" (from `3ed9e4879`). Both are deleted in the TASK-002 rewrite (C4):
  - the reserved Card filter field `name_version`: `wyrd-sql` `queries/cards/field_resolver.rs:11,21,63` and its test at `:125`, plus its caller `observe.ts:1210,1356,1425`. Overview descriptions come from UNOWNED's `cards.lookup` instead;
  - the `max(CASE WHEN <selection> …) AS selected` ordering, `observe.ts:1300,1319,1321`. The selection becomes a WHERE.
- **D1 (maintainer, 2026-11-27): follow the mock and standard convention; the overcomplicated REQ-005 wording is rejected.**
  - REQ-005's request clause (`spec.md:135-140`) is replaced with: "Requests, errors and latency count root spans (`parent_span_id IS NULL`), attributed to the root span's stamped service_name, service_version and deployment_environment. Service and environment selections are WHERE predicates on those columns. Every figure on the page sums the same rows."
  - Deleted with it:
    - the `Binds.roots` owner reference;
    - the matching-child trace selection (trace_id join);
    - "count root identities once" (span dedup).
- **Q3 (maintainer, 2026-11-27): match the mock.**
  - Service "By component" shows one row per declared component plus the mock's "no component" row, from one `GROUP BY subject_card_uid` over the Service's spans.
  - Delete the "this Service" and "other subject {uid}" rows (`ServiceOverview.svelte:147-153`) and TASK-001's `pageOthers` paging.
  - The Service's totals are the Signals panel.
- **Q1 (maintainer, 2026-11-27): the drift data exists.**
  - Per-feature scores are in `bifrost.verification.execution_outputs.output`, joined to `results` by `result_id` (`architecture/bifrost-design.md:461-466`).
  - Raw samples are in `bifrost.drift.observations`.
  - The audit's "no result_features table" claim was wrong.
- **Q4 (maintainer, 2026-11-27): no metrics math in the browser.**
  - Counter rates and histogram quantiles are computed in the panel's SQL, the standard query-engine approach. The browser only renders.
  - Anything Bifrost SQL cannot express goes to the server, never the UI.
- **Q5 (maintainer, 2026-11-27): every query runs as the viewer.**
  - The Verify list is a plain SQL query authorized against the principal's own grants, user or service account (`architecture/bifrost-design.md:2438-2454`). It is rewritten plainly.
  - Every task's acceptance checks that a panel returns only rows the viewer may read and refuses without the needed grant.

## Standards conflicts

- Plan hard rule 2, the AGENTS.md read-budget wording and REQ-005: revised (A1, A2, D1). The edits are applied in step 0.

## Open questions

Each must be ruled on before its step's task can be written.

- **Q2, semantic version order (#10; step 4).** This needs a sortable precedence column in the registry, which is a migration and needs A6 approval.
- **Q6, mock gaps (audit table).** Disposition of each:
  - Home action detail;
  - the Service Charts drift chart and Custom metrics region;
  - the Verify Failed-requirement and Repository facets.
- **Q7, PRINCIPALS worktree (step 8).** Abort its half-finished merge?

## Handoff

Not ready. It waits on Q1-Q7. Then: finalize this design, revise the spec (REQ-005 and any Q rulings) for maintainer approval, and run `$wyrd-plan` to write the step 0-10 tasks.
