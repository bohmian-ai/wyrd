# PR review generations, owned by GitHub

Read-only diagnosis of `29a439af3`; proposed design and verification, not implemented or measured.

Recommend one Bifrost row per admitted PR review generation in **`bifrost.github.pull_request_reviews`**. It freezes membership and admission identity; verification continues to own execution state, selected results, verdicts and output. This corrects r1's coupling of every verification input schema to an optional PR feature.

This deliberately changes current authority: `architecture/bifrost-design.md:503–511` explicitly requires existing verification records and says “No additional table or storage family is added”; `architecture/wyrd-design.md:2895–2901` assigns those admission facts there too. Replace those paragraphs as part of an approved design change. The proposed boundary fits PostgreSQL's metadata/control-plane role and Bifrost's analytical custody (`architecture/bifrost-design.md:40–49`), but is not already the documented contract.

Paths below abbreviate `crates/wyrd/wyrd-server/src` as **server**, `crates/wyrd/wyrd-sql/src/queries/verifier_executions` as **queue**, `crates/vala/vala-bifrost-redux/src` as **bifrost**, and `crates/wyrd/wyrd-server/wyrd-ui` as **ui**.

## Table and ownership

Add `PullRequestReviewsTable` under `bifrost/tables/github/pull_request_reviews.rs`, registered alongside the existing domain tables. The GitHub component produces its records; Bifrost owns its Arrow schema/layout and storage. Existing feature namespaces demonstrate this split (`bifrost/tables/gateway/calls.rs:83`, `bifrost/tables/storage/objects.rs:95`, `bifrost/tables/verification/execution_inputs.rs:1–5`). Do not put it in `verification` or `system`.

Real Arrow columns, not keys hidden in Variant:

| Column | Type / meaning |
|---|---|
| `host`, `repository_id` | Utf8; canonical host and stable provider repository ID |
| `pr_number` | Int64 |
| `head_sha`, `generation` | Utf8; generation is opaque, never decoded as time |
| `observed_at` | UTC timestamp; the admission's frozen PostgreSQL observation time |
| `repository_policy_ref` | Struct containing exact `kind`, `name`, `version`, `uid` |
| `request_key`, `delivery_id` | Nullable Utf8; retain each actual identity separately |
| `frozen_members` | List of Structs: `execution_id`, exact `verifier_ref` Struct (`kind`, `name`, `version`, `uid`), `admission_disposition` (`reserved` or `refused`), nullable admission refusal code/message |

The member struct's execution IDs and refs are typed columns, not serialized JSON. One immutable row includes **all** admitted members, including refusals, and permits selecting a generation before exploding its membership. Do not duplicate it once per member or copy verdict/output/status updates into it. Keep normal shared attribution dimensions and server-managed tenant/actor/correlation columns (`bifrost/tables/mod.rs:171`, `bifrost/tables/managed_columns.rs:62`). Tenant isolation is mandatory and supplied by the authorized Bifrost context. Add the table to protected built-in writes; a namespace grants no special access (`architecture/bifrost-design.md:2230–2240`). Retain trusted Repository-parent and sensitive-content authorization before exposing members/counts; recorded Verifier names require no referenced-Card reads (`architecture/wyrd-design.md:2910–2914`).

Use `daily_layout("observed_at", …)`: UTC day partitions, sort **`host ASC, repository_id ASC, pr_number ASC, observed_at DESC, generation DESC`**, nulls last on descending keys. Generation is only a deterministic tie-break, not chronological evidence. Bloom columns: shared attribution Blooms plus `host`, `repository_id`, `pr_number`, `head_sha`, `generation`, `request_key`, `delivery_id`. Do not assume nested member fields support scalar Blooms. This intentionally replaces the attribution-first sort default, which is explicitly replaceable (`bifrost/tables/mod.rs:115–137`, `235–265`, `654–660`). It clusters a PR's generations for the actual lookup without multiplying partitions by PR.

## Single producer and durability

`GithubConnections::admit` locks the PR, replays explicit request keys before provider reads, captures observation time before reading GitHub, freezes source/request identity, resolves bindings and reserves the generation (`server/components/github/pull_requests.rs:388–560`). Reservation creates runnable and refused executions and freezes their complete IDs (`queue/pull_requests.rs:839–845`, `875–929`). Admission commits coordination metadata before handoff (`server/components/github/pull_requests.rs:571–587`).

**Produce the new row only in `GithubConnections::hand_off`, from the entire frozen generation, before its `reserved.is_empty()` return** (`server/components/github/pull_requests.rs:722–778`). The current filtered handoff subset is not membership. Exact Verifier and Repository names/versions must be frozen during binding resolution into the existing admission metadata snapshot: generation reload currently exposes UIDs, not complete refs (`queue/pull_requests.rs:68–78`, `390–425`, `546–574`). Replay must not resolve mutable live Cards to reconstruct them. This extends existing coordination metadata, not PostgreSQL analytical custody or a new PostgreSQL table.

Submit a first-wins `ScribeWrite::Fenced` frame keyed by tenant/table/generation, with stable managed row identity and identical frozen payload on every retry. **Await its existing Bifrost append ACK, then stage execution inputs and admission refusals.** The Fenced path and tenant/table/key fence construction exist at `server/scribe_outbox.rs:332–355`, `1939–1950`; input frames already fence by execution ID (`:1551–1554`, `1596–1601`). ACK means WAL fsync plus durable batch-fence commit, not Oracle visibility (`architecture/bifrost-design.md:721–745`). This adds one generation frame/ACK at the existing recoverable PR admission boundary, not an execution/result recording wait. Document that ordering in the revised owner contract.

There is no mixed-table atomic append: frames are independent and concurrent; only result detail/summary has special ordering (`server/scribe_outbox.rs:2229–2246`). Generation-first is an explicit ordered handoff, analogous to series-before-points, not a transaction (`architecture/bifrost-design.md:419–428`). Input ACK still gates making runnable members due (`server/verification/submissions.rs:324–330`, `362–363`); delivery 2xx still requires every member due or durably refused/obsolete (`architecture/wyrd-design.md:2889–2897`).

Replay writes/ensures the generation even when no input remains to stage, includes refused members, and reuses its identity across restart. Current background recovery scans only newest non-deactivated generations (`queue/pull_requests.rs:1032–1044`). Extend that existing metadata recovery to finish an older generation superseded during partial handoff, recording obsolete/refused outcomes without reactivating it; do not rely on a user eventually replaying its request key. Activation already leaves superseded/settled members unchanged (`queue/pull_requests.rs:984–1005`).

`execution_inputs` needs **no PR lookup columns or generation ledger**. Its `inputs` can contain only what execution consumes. However, “no PR data whatsoever” would be false today: the PR extractor uses repository/head-repository ID, PR number, base/head SHA, and host/provenance; deferred evidence matches host/repository/head SHA (`server/components/github/extraction.rs:78–87`, `118–122`; `server/verification/runner.rs:904–931`; `architecture/wyrd-design.md:2472–2489`). Retain those source inputs. Remove generation, frozen members, request/delivery bookkeeping and unused title/full-name display fields from the retained execution payload/activation. Keep ordinary subject attribution for the Repository; the new relation owns the full selected policy ref. Removing the extractor's source pins would be a separate contract redesign.

## Exact target page SQL

One statement selects the latest **admitted** generation, then joins its frozen members. Bind `$1..$3` to authorized host/repository ID/PR number; `$4` to the full retained-history lower bound and `$5` to query time. A short dashboard window cannot silently redefine latest. Verifier names come from `frozen_members.verifier_ref`, not a Card list. The existing status/checkpoint SQL idioms are in `bifrost/oracle/verify_discovery_nested.sql:1`; typed list explosion is exercised at `bifrost/oracle/nested_pushdown.rs:972`.

```sql
WITH chosen AS (
  SELECT host, repository_id, pr_number, head_sha, generation, observed_at,
         repository_policy_ref, request_key, delivery_id, frozen_members
  FROM bifrost.github.pull_request_reviews
  WHERE host = $1 AND repository_id = $2 AND pr_number = $3
    AND observed_at >= $4 AND observed_at < $5
  ORDER BY observed_at DESC, generation DESC
  LIMIT 1
), exploded AS (
  SELECT generation, unnest(frozen_members) AS member FROM chosen
), members AS (
  SELECT generation, member['execution_id'] AS execution_id,
         member['verifier_ref'] AS verifier_ref,
         member['admission_disposition'] AS admission_disposition,
         member['refusal_code'] AS refusal_code,
         member['refusal_message'] AS refusal_message
  FROM exploded
), ids AS (
  SELECT execution_id FROM members
), inputs AS (
  SELECT execution_id FROM bifrost.verification.execution_inputs
  WHERE execution_id IN (SELECT execution_id FROM ids)
    AND recorded_at >= $4 AND recorded_at < $5
), statuses AS (
  SELECT execution_id,
         last_value(status ORDER BY occurred_at, event_id) AS status
  FROM bifrost.verification.execution_events
  WHERE execution_id IN (SELECT execution_id FROM ids) AND event = 'status'
    AND occurred_at >= $4 AND occurred_at < $5
  GROUP BY execution_id
), revisions AS (
  SELECT execution_id, max(sequence) AS sequence
  FROM bifrost.verification.execution_events
  WHERE execution_id IN (SELECT execution_id FROM ids) AND event = 'checkpoint'
    AND occurred_at >= $4 AND occurred_at < $5
  GROUP BY execution_id
), selected AS (
  SELECT e.execution_id, e.value -> 'terminal' ->> 'result_id' AS result_id
  FROM bifrost.verification.execution_events e
  JOIN revisions v ON e.execution_id = v.execution_id AND e.sequence = v.sequence
  WHERE e.event = 'checkpoint' AND e.occurred_at >= $4 AND e.occurred_at < $5
), results AS (
  SELECT execution_id, result_id, execution_status, verdict
  FROM bifrost.verification.results
  WHERE execution_id IN (SELECT execution_id FROM ids)
    AND ended_at >= $4 AND ended_at < $5
), outputs AS (
  SELECT execution_id, result_id, output
  FROM bifrost.verification.execution_outputs
  WHERE execution_id IN (SELECT execution_id FROM ids)
    AND ended_at >= $4 AND ended_at < $5
), assembled AS (
  SELECT m.generation,
         array_agg(named_struct(
           'execution_id', m.execution_id, 'verifier_ref', m.verifier_ref,
           'verifier_name', m.verifier_ref['name'],
           'admission_disposition', m.admission_disposition,
           'refusal_code', m.refusal_code, 'refusal_message', m.refusal_message,
           'input_retained', i.execution_id IS NOT NULL,
           'status', s.status, 'execution_status', r.execution_status,
           'result_id', r.result_id, 'verdict', r.verdict,
           'output', to_json(o.output)
         ) ORDER BY m.execution_id) AS members
  FROM members m
  LEFT JOIN inputs i ON i.execution_id = m.execution_id
  LEFT JOIN statuses s ON s.execution_id = m.execution_id
  LEFT JOIN selected p ON p.execution_id = m.execution_id
  LEFT JOIN results r ON r.execution_id = m.execution_id AND r.result_id = p.result_id
  LEFT JOIN outputs o ON o.execution_id = m.execution_id AND o.result_id = r.result_id
  GROUP BY m.generation
)
SELECT c.host, c.repository_id, c.pr_number, c.head_sha, c.generation,
       c.observed_at, c.repository_policy_ref, c.request_key, c.delivery_id,
       coalesce(a.members, []) AS members
FROM chosen c LEFT JOIN assembled a ON a.generation = c.generation;
```

An absent input/status/result remains absent; admission disposition explains refusals without inventing a completed execution. Never select the newest produced result: an abandoned attempt can leave nonauthoritative rows (`bifrost/tables/verification/results.rs:14–24`). Only the latest checkpoint's selected result ID authorizes the result/output join. Preserve frozen members even during partial handoff; no UI grouping.

For an older pin, issue **at most one additional statement**, identical except for `chosen` below. New pin links carry explicit observation time plus generation. `$6/$7` are that timestamp's UTC day boundaries; `$8` is generation. All verification scans still use `$4/$5`, not the pin day's upper bound: execution can finish days later. Missing pins return absent, never latest; no UUID-time heuristic.

```sql
SELECT host, repository_id, pr_number, head_sha, generation, observed_at,
       repository_policy_ref, request_key, delivery_id, frozen_members
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND observed_at >= $6 AND observed_at < $7 AND generation = $8
ORDER BY observed_at DESC, generation DESC
LIMIT 1
```

## Cost, failure modes, and r1

| Concern | r1 input columns | Recommended feature table |
|---|---|---|
| Coupling | PR columns/layout on every verification input schema | PR membership owned by GitHub; generic execution contracts stay narrow |
| Writes | No extra frame; PR metadata/member list repeated on each input | One extra row/frame and admission ACK; one frozen list, O(members) bytes |
| Reads | DISTINCT over repeated generation/member records before LIMIT | Scalar generation lookup with LIMIT, then member joins; same one page query |
| Pruning | Attribution-first input ordering; PR Blooms need adding | PR-prefix ordering/Blooms and own observation-day partitions; pin selects one day |
| Duplication | Full membership repeated per member; activation also repeats it | Execution IDs/refs coexist with necessary execution identity; live state/verdict/output stay single-owned |
| Partial failure | No independent generation row; missing input may hide membership | Generation can survive missing inputs; complete frozen members remain visible and repairable |

With generation-first ACK, an admitted execution cannot be activated through this path before the generation is durable. A crash after the row but before inputs leaves an admitted, incomplete generation; recovery completes or records obsolescence. The reverse can still be **observed temporarily** because query publication is independent, or caused by retention/data loss: ACK ordering is not visibility atomicity. Keep admission retention at least as long as its execution history; test delayed publication in both directions. Stable first-wins identities must prevent replay duplication, including after receipt expiry (`architecture/bifrost-design.md:230–272`); do not rely on a transient receipt alone.

The table is the better ownership choice even with its extra write. **It does not by itself satisfy the sorted-LIMIT performance requirement.** Oracle currently ignores `_limit`, unions live/persisted scans, and does not advertise file sort ordering (`bifrost/oracle/exec.rs:1836–1874`, `1223–1226`). Planning enumerates predicate-kept files/footers (`:1640–1666`). Full-retention latest cannot statically prune away earlier retained days; Blooms exclude unrelated PR data, not prove which day holds this PR's newest admission. Do not promise constant scan cost or infer early stopping from `LIMIT 1`. If the required no-full-scan plan fails, include bounded Oracle ordered-scan/TopK pruning work in the approved change before calling the design performance-complete; no PostgreSQL lookup/cache/materialized view substitutes for it.

## Delete and verify

Delete r1's proposed PR columns/member list/ref additions on `execution_inputs` (they have not shipped). Replace its proposed reader with the relation above. Remove `REVIEW_SET_ROWS`, JSON history/pin predicates, `reviewSets` Map/dedup, separate member query and UI assembly (`ui/packages/ui/src/lib/observe.ts:1427–1488`); remove the 200-Verifier list/name map (`ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server.ts:23–24`). Replace generation-only links (`ui/src/lib/repositories-host.ts:42–43`). Replace generic Verify population's PR JSON extraction with a join to the PR-owned relation (`ui/packages/ui/src/lib/schemas.ts:257–258`), retaining generic verification input readers for actual inputs. Delete the unused full-activation serialization for PR execution recording, not consumed extractor pins (`server/verification/results.rs:403–443`). No compatibility migration/backfill; update authored table owners/registration and recreate development warehouses, not generated schema files (`architecture/bifrost-design.md:141`).

Required tests, not claims of completed evidence:

- Producer/schema and real GitHub admission journeys: exact refs survive Card edits/deletion, request replay/restart, same SHA/new generation, refusals, empty/partial handoff, cancellation/supersession during handoff, older-generation recovery, generation ACK failure, input ACK failure, both publication orders and receipt-expiry replay. Assert no activated execution precedes generation ACK and no member disappears. Assert inputs retain consumed pins but exclude PR bookkeeping.
- Page journeys: newest pending beats older completed; late older result cannot win; selected result beats orphan output; missing input/checkpoint/output stays distinguishable; pin missing, pinned completion after its day, disconnected retained Repository, tenant/parent/sensitive-content denial. Recorded Verifier ref supplies the displayed name without Card reads.
- At **10 and 10,000 retained generations**, seed unrelated PRs/repositories and vary member count. Capture actual PostgreSQL statements using the existing `StatementCapture` pattern (`crates/vala/vala-sql/tests/integration/pg_scribe_batch_commits.rs:36`): warm authorized reads issue zero queue-history/member/Card reads, and permission/metadata counts stay identical at both sizes. Count Bifrost calls separately: latest exactly one; latest plus older pin at most two, independent of history/member size. Wire-operation counts alone do not prove this.
- Run the exact SQL through `EXPLAIN` **and `EXPLAIN ANALYZE`** against a large sealed multi-day dataset plus live rows, with target PRs both active and old/inactive. Record files, row groups, rows and bytes scanned, partition exclusions and Bloom exclusions using Oracle scan counters (`bifrost/oracle/exec.rs:101–129`; existing pruning journey `crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs:485`, `580`, `622`). Pin must prune admission to one day; latest must prune outside retention and use PR Blooms within it. Require joins restricted to frozen IDs, no tenant-wide event aggregation, and a sorted LIMIT that actually avoids a full scan—not merely `SortExec(fetch=1)` after reading everything. Report matching-history scan separately from unrelated-data pruning. If current Oracle cannot pass, report that failure and the required ordered-scan change; do not fabricate an EXPLAIN result or hide an inactive PR behind a short time window.
