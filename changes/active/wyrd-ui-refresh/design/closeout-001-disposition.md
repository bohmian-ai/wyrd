# CLOSE-001: PR-REVIEWS disposition and reader context

Status: PR work, flat schema, disposition and reader direction approved.
The maintainer reaffirmed on 2026-11-30 that all PR work was already approved.
The keep/adapt/exclude/defer list, existing verification readers and
[flat-row contract](closeout-001-schema.md) are settled. No further PR schema or
workflow approval is required. This is selective integration/adaptation of an
existing implementation, not a wholesale branch merge or a new PR subsystem.

Source branch: task/wyrd-ui-refresh/UIPERF-PR-REVIEWS at b73be90b1; comparison
base b6cbc5f3c. Its dirty FIND-8 worktree was inspected separately. Historical
review verdicts are evidence to inspect, not integrated verification results.

At the 2026-11-30 inspection, this worktree and branch still existed at
b73be90b1. That head was not an ancestor of the core UI-refresh branch, and the
PR table was absent from core. The source branch's table still used nested
frozen_members; the approved flat-row schema is the required adaptation. Dirty
FIND-8 recovery/acknowledgment changes remain excluded and must not be imported.
These are execution/integration differences, not missing design decisions.

## Exact branch disposition

| Reference | Disposition in core | Behavior / exclusion |
|---|---|---|
| 5f7c51896 | Keep in CLOSE-001 | Carry sorted LIMIT through persisted and live Oracle sources. Do not import page-query packing or unrelated optimizer work. |
| a85e4861d | Keep in CLOSE-001 | Footer-free planning, including partition-derived time bounds needed to avoid footer reads. Retain cancellation and pruning behavior; do not weaken their tests. |
| b73be90b1 | Keep in CLOSE-001 | Published files ordered newest-first in every Oracle session. No unrelated cache redesign. |
| ef340bed3 | Keep in CLOSE-001 | Register/maintain bifrost.github and pull_request_reviews in the built-in namespace, table and Forge owners. Keep necessary exhaustive-match/usage-source wiring, not a new subsystem. |
| a1a62551f | Adapt in CLOSE-001 | Retain the GitHub-owned protected PR table, admission facts and asynchronous outbox recording. Replace nested frozen_members with the approved flat rows. Exclude its UI, generation-first ACK prerequisite and waits on prior PR-history recording. Keep normal verifier input acknowledgment/activation behavior. |
| db7ae8cf5 | Keep behavior; adapt row writer in CLOSE-001 | Preserve title, repository owner/name and admission cause frozen at admission. Preserve provider identity and custom-role Repository access under existing read-parent authorization. No live GitHub lookup to reconstruct historical display facts and no broader namespace grant. |
| 04f4b1b9b | Keep approved ordering behavior in CLOSE-001 | Retain deterministic observed_at/generation ties and the already-approved fifth-sort-key support. Adapt declarations to the flat schema; do not expand the layout cap further under this disposition. |
| cbff231b6 | Keep behavioral coverage in CLOSE-001 | Sorted LIMIT over multi-day retained history. Adapt fixtures to the flat rows. Exclude any requirement that a page use one packed statement. No new benchmark lane. |
| 90ceacbc9 | Keep fixture facts only in CLOSE-001 | Frozen admission facts used by sorted-limit fixtures. Do not copy historical completion/evidence claims as current results. |
| e7f27ab4d | Reuse necessary test plumbing | Existing StatementCapture/native-test bridge for real statement-count evidence. Adapt old generation fixtures to flat rows. Exclude exactly-one-query page assertions; do not skip capture verification or build another harness. Page-budget scenarios belong to CLOSE-002. |
| 87d8ff51b | Defer useful UI behavior to CLOSE-002 | Retain provider-based identity, complete history paging and exact generation pins as outcomes. Do not port packed reviewRead, SET_OUT/current tags, nested member output or its old route query. These need the approved page queries in CLOSE-002. |
| d3ccdb82e | Defer journey coverage to CLOSE-002 | Preserve the requirement that retained generations are reachable by paging and exact pin. Rewrite against the replacement page flow; exclude one-statement/SQL-spelling assertions. |

The PR table remains protected against public appends. Only the GitHub owner
produces its rows, with existing tenant attribution and Repository read scope.
The approved exact flat-row field contract carries the preserved metadata
behavior; do not invent extra columns or a new table.

### Exclude completely from core delivery

- FIND-8's uncommitted pr_handoff_acknowledged_at column, constraint, partial
  index, migration/backfill, acknowledgment methods, unfinished-history scanner
  and recovery-loop integration.
- Tests and architecture wording requiring that special PR-history recovery
  guarantee, or requiring PR-history ACK before member inputs/activation.
- The committed branch's compensating record_review waits inside admission
  transactions and its record_review(...).await prerequisite in hand_off.
- The old nested frozen_members schema/builder and packed PR page assembly.
- The older VERIFY branch's proposed member-page API as a prerequisite for
  reading the already-known PR execution IDs.
- Copied generated artifacts, obsolete query budgets and old PASS claims.
  Regenerate contracts normally when approved source contracts change.

Excluding work from core does not delete, reset, merge or otherwise modify the
frozen worktrees. General generation admission, ordinary input acknowledgments,
cancellation, supersession and delivery idempotency remain intact.

## Decision 3: what existing reads already provide

### Current core behavior — inspected

The PR loader loadReviewSets in packages/ui/src/lib/observe.ts currently:

1. Searches verification.execution_inputs, including PR JSON predicates, for
   review generations/membership.
2. Uses a bounded member-ID query through the shared execution population,
   joining verification results/outputs. Its guessed tiny time window is part
   of the rejected page read, not a new server contract to preserve.

The core also already has:

- The generic authorized Bifrost query API used by UI executors.
- The shared execution population over execution_inputs, execution_events and
  results, used by the Verify page. PR identity does not belong in that owner.
- verification.get_execution and the existing InputResolver result/checkpoint
  readers for opening an execution; details/report/output reads are existing
  capabilities as well. Queued outcomes use their checkpoint-selected result.

### Agreed direction — existing capabilities, new metadata source

When the PR page is remediated in CLOSE-002:

1. Read PR metadata from pull_request_reviews to identify the selected/latest
   generation and its verifier/execution IDs.
2. Read the displayed executions together, using a bounded ID-set query over
   ordinary verification data. No get_execution call once per displayed row.
3. Clicking an execution uses the existing execution/detail capability, just
   as clicking it from Verify does. That read does not need PR metadata.

For example, a PR linked to executions E1 and E2 supplies those IDs. One set
read resolves their status/verdict from ordinary verification evidence; opening
E2 uses the ordinary E2 execution page/read. No new verification status, result
endpoint, PR-aware lifecycle rule or server projection is needed for this flow.

The SQL and exact PR-page read budget are defined in
[the approved PR page contract](closeout-001-sql/verify/pr.md); their implementation
belongs to CLOSE-002. Do not revive a hidden per-row read, guessed time bound or
unbounded history scan. Missing metadata does not block verification or imply
that no execution ran.

## CLOSE-001 delivery boundary and verification

CLOSE-001 delivers the adapted PR table/writer, its existing registration and
access controls, the retained Oracle fixes and their focused evidence. It does
not implement PR page composition or modify generic execution readers merely
because their consumer will now have PR metadata in a separate table.

Resolve the three recorded Oracle failures against the integrated candidate,
without assuming they are still failing or that their prior cause is known:

- published::published_cache_pruning_and_shutdown_are_production_governed
- distributed::pg_bifrost_selective_predicate_and_projection_prune_distributed_reads
- published::footer_read_stall_ends_at_query_deadline (cancellation phase)

Also verify flat metadata recording, ordinary queued verification despite
unavailable PR-history recording, protected public writes, custom-role
Repository reads, denied/other-tenant reads and unchanged ordinary queue
behavior. Reuse the existing harness. Nothing in this design pass claims those
integration checks have run or that the old branch is ready to merge.
