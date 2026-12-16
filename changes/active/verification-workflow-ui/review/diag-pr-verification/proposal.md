# PR verification lookup

Read-only diagnosis of `29a439af3`. Proposed changes only.

## Direct answer

**Neither `execution_outputs` nor `results` can answer this journey with a sorted lookup today.** Neither records PR identity. Outputs also lack verdicts. More fundamentally, the latest review is the newest **admitted generation**, including pending, refused and cancelled members, not the newest completed result. A same-head rerequest is a distinct generation. Sorting result completion times would show stale work while the next push runs, and can select an abandoned attempt's result.

Use real PR columns on the existing admission table, `execution_inputs`, and one SQL statement that selects generations newest first and joins their members to the authoritative result and details. Of the two result tables, `results` is the proper owner for summary identity if a completed-result PR search is later needed; `execution_outputs` is the detail owner. Copying PR context into either is unnecessary for this page once the admission lookup is fixed. Do not copy verdicts into outputs or introduce a new history table.

## Findings

Paths below are repository-relative. `server` means `crates/wyrd/wyrd-server/src`, `sql` means `crates/wyrd/wyrd-sql/src/queries/verifier_executions`, `tables` means `crates/vala/vala-bifrost-redux/src/tables`, and `ui` means `crates/wyrd/wyrd-server/wyrd-ui`.

- `GithubConnections::admit` takes the observation time before reading GitHub (`server/components/github/pull_requests.rs:430`; database `statement_timestamp()` at `sql/pull_requests.rs:580`). It constructs host, stable repository ID, PR number, base/head pins, delivery/request identity and generation (`server/components/github/pull_requests.rs:501`), then reserves at line 557.
- `VerifierExecutionQueue::reserve_pull_request` freezes all member IDs, including admission refusals (`sql/pull_requests.rs:852`, especially 925). Existing queue metadata stores pins as JSON and observation time as `pr_observed_at` (`sql/pull_requests.rs:228`). The handoff produces one input row per member at the generation's observation time (`server/components/github/pull_requests.rs:778`). `ResultPayloadBuilder::inputs` serializes the entire PR activation into `inputs`, and writes that observation time as `recorded_at` (`server/verification/results.rs:403`, 417, 443).
- Completion constructs `ResultRun` without PR context (`server/verification/runner.rs:267`; `server/verification/results.rs:228`). The builder writes requirements/steps to outputs, then verdict/summary to results (`server/verification/results.rs:327`, 364). Details are acknowledged before summaries (`server/scribe_outbox.rs:2229`). A produced result is not necessarily the selected outcome (`tables/verification/results.rs:14`); the latest checkpoint's terminal result ID selects it.
- Checkpoint and status producers record execution identity and lifecycle time, not PR pins (`server/verification/results.rs:463`; `server/scribe_outbox.rs:580`). Checkpoint state carries terminal result selection (`server/verification/state.rs:488`). Evidence is separately accepted per source/input/subscriber: its real source identity is host, repository ID and commit (`server/verification/evidence.rs:54`, 174, 285).

Actual table contents, distinguishing a column's existence from what producers write:

| Table and schema anchor under `tables/verification/` | Real columns relevant here | Inside Variant | Absent |
|---|---|---|---|
| `execution_inputs.rs:57` | `execution_id`, `verifier_card_uid`, `recorded_at` **is PR observation time**; shared subject fields identify selected Repository policy | `inputs`: host, repository ID, number, head SHA/base/head source, generation, request/delivery identity, frozen members | Real PR lookup columns; `verifier_ref` |
| `results.rs:46` | execution/result IDs, Verifier UID/version, verdict, execution status, start/end times | None | All PR pins, generation, PR observation time, Verifier name/ref |
| `execution_outputs.rs:46` | execution/result IDs, `ended_at` | `output`: requirements and steps | All PR pins, generation, observation time, Verifier ref, verdict |
| `execution_events.rs:51` | execution/event IDs, Verifier UID, sequence, status/event, `occurred_at` | `value`: checkpoint state/terminal result selection or status error; these producers do not write PR identity | Real PR pins/generation/observation time/ref |
| `evidence.rs:49` | `host`, `repository_id`, `commit`, Verifier UID, `recorded_at` (evidence acceptance time) | `value`: input declaration | PR number/generation/PR observation time/ref; `commit` is source commit, not push identity |
| `approvals.rs:44` | execution/Verifier UID, decision and `decided_at` | None | PR pins/generation/observation time/ref |

All receive the six shared dimensions and seven managed columns (`tables/mod.rs:171`; `tables/managed_columns.rs:62`). Subject/workload UIDs and ingestion time do not replace provider repository identity or PR observation time. **Contrary to the request's premise, `verifier_ref` does not exist on `execution_inputs` at this commit**, either in its schema or its row builder (`server/verification/results.rs:428`). Add it and populate it from the admitted exact Verifier; do not merely change the reader.

The current workaround is at `ui/packages/ui/src/lib/observe.ts:1430`: unbounded JSON predicates, 201 member-input rows, JS generation deduplication at 1443, then a member/result/output query at 1477. The page lists 200 Verifier Cards to label them (`ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server.ts:17`). Current pin URLs contain generation alone (`ui/src/lib/repositories-host.ts:41`).

## Proposed shape

Promote admission facts to nullable domain columns on `execution_inputs`: `pr_host`, `pr_repository_id` (Utf8, like evidence's repository ID), `pr_number` (Int64), `pr_head_sha` and `pr_generation` (Utf8). Reuse `recorded_at` for observation time. Add a typed `pr_member_ids` list of execution IDs from the already-frozen membership and recorded `verifier_ref` (exact canonical name/version reference). Other origins leave these PR fields null. Keep the original execution selector payload; new columns are producer-derived lookup projections, not caller-supplied identity. The typed member list lets SQL preserve missing handoffs without JSON predicates or client grouping.

Keep shared dimensions and universal managed fields unchanged. Extend input lookup Blooms with host, repository ID, number and generation, retaining existing execution/Verifier/binding/group and attribution Blooms. Keep daily `recorded_at` partitions and the existing attribution sort followed by time descending (`tables/mod.rs:125`, 235, 251; `execution_inputs.rs:74`). Do not introduce PR partitions or claim the attribution sort supplies a global PR ordering; SQL explicitly orders by observation time. Equal observation times use generation as a deterministic tie-break only, never as a time surrogate.

This follows `architecture/bifrost-design.md:63`, 101, 436 and 503: inputs own admission, results own verdicts, outputs own requirement detail. It preserves exact frozen membership, missing handoffs and parent authorization (`architecture/wyrd-design.md:2851`, 2879, 2889, 2911). Perform trusted Repository-parent and sensitive-output checks before returning members or counts. Recorded names remove the separate Verifier permission/list dependency.

### Target SQL

One Bifrost statement returns one row per review generation with nested members. Bind `$1/$2/$3` to host/stable repository ID/PR number from the authorized Repository; `$4/$5` bound input history. `$6` is a small generation-page limit, not a member limit; `$7` is the optional pin; `$8` is query clock time. Latest/history use the retained-history lower bound and `$5 = $8`. A pin query uses the same statement, replacing only `sets` as shown below. No generation UUID is decoded as time.

```sql
WITH sets AS (
  SELECT DISTINCT pr_generation, recorded_at, pr_head_sha,
         subject_name, subject_version, subject_card_uid, pr_member_ids
  FROM bifrost.verification.execution_inputs
  WHERE origin = 'pull_request'
    AND pr_host = $1 AND pr_repository_id = $2 AND pr_number = $3
    AND recorded_at >= $4 AND recorded_at < $5
  ORDER BY recorded_at DESC, pr_generation DESC
  LIMIT $6
), members AS (
  SELECT pr_generation, recorded_at, pr_head_sha,
         subject_name, subject_version, subject_card_uid,
         unnest(pr_member_ids) AS execution_id
  FROM sets
), ids AS (
  SELECT DISTINCT execution_id FROM members
), statuses AS (
  SELECT execution_id,
         last_value(status ORDER BY occurred_at, event_id) AS status
  FROM bifrost.verification.execution_events
  WHERE execution_id IN (SELECT execution_id FROM ids)
    AND event = 'status'
    AND occurred_at >= $4 - INTERVAL '1 hour' AND occurred_at < $8
  GROUP BY execution_id
), checkpoints AS (
  SELECT execution_id, max(sequence) AS sequence
  FROM bifrost.verification.execution_events
  WHERE execution_id IN (SELECT execution_id FROM ids)
    AND event = 'checkpoint'
    AND occurred_at >= $4 - INTERVAL '1 hour' AND occurred_at < $8
  GROUP BY execution_id
), selected AS (
  SELECT e.execution_id, e.value -> 'terminal' ->> 'result_id' AS result_id
  FROM bifrost.verification.execution_events e
  JOIN checkpoints c ON c.execution_id = e.execution_id AND c.sequence = e.sequence
  WHERE e.event = 'checkpoint'
    AND e.occurred_at >= $4 - INTERVAL '1 hour' AND e.occurred_at < $8
)
SELECT m.pr_generation, m.recorded_at, m.pr_head_sha,
       m.subject_name, m.subject_version, m.subject_card_uid,
       array_agg(named_struct(
         'execution_id', m.execution_id,
         'retained', i.execution_id IS NOT NULL,
         'verifier_ref', i.verifier_ref,
         'status', coalesce(q.status, 'pending'),
         'result_id', r.result_id,
         'verdict', r.verdict,
         'output', to_json(o.output)
       ) ORDER BY m.execution_id) AS members
FROM members m
LEFT JOIN bifrost.verification.execution_inputs i
  ON i.execution_id = m.execution_id AND i.pr_generation = m.pr_generation
 AND i.recorded_at = m.recorded_at
 AND i.recorded_at >= $4 AND i.recorded_at < $5
LEFT JOIN statuses q ON q.execution_id = m.execution_id
LEFT JOIN selected s ON s.execution_id = m.execution_id
LEFT JOIN bifrost.verification.results r
  ON r.execution_id = m.execution_id AND r.result_id = s.result_id
 AND r.ended_at >= $4 - INTERVAL '1 hour' AND r.ended_at < $8
LEFT JOIN bifrost.verification.execution_outputs o
  ON o.execution_id = m.execution_id AND o.result_id = r.result_id
 AND o.ended_at >= $4 - INTERVAL '1 hour' AND o.ended_at < $8
GROUP BY m.pr_generation, m.recorded_at, m.pr_head_sha,
         m.subject_name, m.subject_version, m.subject_card_uid
ORDER BY m.recorded_at DESC, m.pr_generation DESC;
```

For latest only, `$6 = 1`; for history, bound the number of generations and use an observation-time/generation keyset cursor. Requirements remain in the existing output payload; display failed requirement IDs from that returned payload. No Card lookup and no UI generation grouping are needed. A missing input remains `retained=false`, regardless of the fallback status; it is never declared complete. Latest checkpoint selection is retained from `ui/packages/ui/src/lib/schemas.ts:238`, rather than selecting the latest produced result.

Links should carry both generation and its explicit observation timestamp. If a requested older generation is not in the returned page, run at most one additional statement with this `sets` body, binding `$4/$5` to that timestamp's UTC day and the next day and `$7` to generation:

```sql
SELECT DISTINCT pr_generation, recorded_at, pr_head_sha,
       subject_name, subject_version, subject_card_uid, pr_member_ids
FROM bifrost.verification.execution_inputs
WHERE origin = 'pull_request'
  AND pr_host = $1 AND pr_repository_id = $2 AND pr_number = $3
  AND recorded_at >= $4 AND recorded_at < $5 AND pr_generation = $7
ORDER BY recorded_at DESC, pr_generation DESC
LIMIT 1
```

For that statement, **only input scans use the pin-day upper bound**: `$8` still bounds events/results/outputs at query time, since a pinned execution can finish days later. Their lower bound remains the pin day minus clock slack. An absent pin returns absent, never latest. Since nothing shipped, update generated links and the input contract together; generation-only links cannot yield an honest narrow time partition bound.

There is an unavoidable distinction: finding the globally latest retained admission must cover the retained history, even for an inactive PR. A short default dashboard window would silently hide valid history. The latest query therefore uses the full retained interval; Blooms prune unrelated PR files/row groups, while explicit time predicates prune outside that interval. A pin prunes to one input day. `LIMIT` bounds returned generations, not files examined; neither a new column nor sorting guarantees a constant physical scan or zero Bloom false positives. Do not claim otherwise in the performance gate.

## Owner changes and deletion

Change the authored Arrow fields/layout in `tables/verification/execution_inputs.rs` and `ResultPayloadBuilder::inputs`/its admitted context. Runtime schema construction, fingerprints and definitions derive from these owners (`tables/mod.rs:611`, 649, 1257; `catalog/bifrost_catalog.rs:1351`). There is no separate committed Bifrost schema to hand-edit. Built-ins are creation-only; recreate development/test warehouses, with no compatibility migration/backfill (`architecture/bifrost-design.md:141`). Update typed public pin inputs and run `mise run codegen:regen`/`codegen:check` if those contract changes affect generated outputs; those tasks do not generate Bifrost table schemas (`mise.toml:1476`). PostgreSQL remains admission/coordination metadata only.

Delete the UI PR JSON predicates, `REVIEW_SET_ROWS` member-row limit, `reviewSets` Map/deduplication, separate member read and its UI assembly, and the 200-Verifier Card list/name map. Replace the PR JSON-derived columns in the shared Verify population with the typed projections too (`ui/packages/ui/src/lib/schemas.ts:255`). Keep output parsing for failed requirement presentation and existing authorization.

## Required verification

- Producer/schema tests assert every PR projection, exact Verifier reference, frozen members and observation timestamp, including refusal and replay. Test same SHA/new generation, newest pending versus older completed, delayed completion of an older push, abandoned result versus checkpoint-selected result, incomplete handoff, disconnected Repository history, missing pin and completion after pin day.
- At **10 and 10,000 retained generations**, seed unrelated repositories/PRs and multiple Verifiers. Capture actual `sqlx::query` statements using the `StatementCapture` pattern at `crates/vala/vala-sql/tests/integration/pg_scribe_batch_commits.rs:36`. With authorized caches warm, assert zero per-member/Card/queue-history PostgreSQL reads and identical permitted metadata/permission statement counts at both sizes. Separately assert one `bifrost.query` for latest/history and at most two with an older pin. Existing UI tests count only wire operations (`ui/src/lib/ui-library.integration.test.ts:2244`), which is insufficient by itself.
- Run `EXPLAIN` and `EXPLAIN ANALYZE` for both exact SQL shapes against a large seeded, sealed multi-day table, with selective PR identity spread among unrelated PRs. Require the inner sorted LIMIT/TopK, input time predicates reaching partition pruning, PR/execution/result equality predicates reaching Bloom/statistics pruning, and bounded projections. Assert scanned files/row groups/bytes are below the seeded full scan; verify the nested joins are filtered to member IDs rather than aggregating tenant-wide events. Exercise hot and published data. Use the existing pruning journey/counters at `crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs:485`, 580, 622. A plan that scans all rows before sorting fails even if statement count is constant. This diagnosis has not run or claimed those future checks.
