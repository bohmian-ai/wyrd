# Snapshot correction: independent source validation and handoff decisions

Scope: original remediation item 11 / `FIND-R12-05`, the user-selected
per-statement snapshot replacement, and AGY findings F1–F4. This is a bounded
source validation for authoring the final packet, not an implementation PASS.
No production files, tests, benchmarks or other reviewers' documents changed.
Wyrd CodeGraph was consulted first; specific omitted function ranges were then
read directly. Root AGENTS, task-review skill, current Bifrost source/terminal
authority and structural-plan Phase 1–2 were read. No narrower AGENTS govern
the assigned source directories.

## Reconciled AGY findings

### F1: CONFIRMED, with a complete per-participant routing boundary

`RegistryTailStreamDiscovery::discover` at server
`oracle/tail_discovery.rs:357–366` chooses the local path only when
`self.tls.is_none()`; `release` repeats this at `:408–417`. With TLS present,
even a co-located Scribe goes through the transport path. Existing `list_local`
at `:183–209` expects the whole roster to be local and checks only node ID.
`route` at `:213–235` checks the writer fence only for returned nonempty streams.
An empty capture therefore does not establish local epoch validity through
that later check.

The correction is to dispatch each participant of the already frozen roster:
same node as the process-local Scribe handle and exact writer fence → existing
in-process capture/release; same node with wrong fence → `StaleIdentity` before
capture/retention; other node → existing authenticated peer transport. TLS
configuration does not change the local choice. A mixed roster may contain
both kinds; a local participant cannot divert remote peers into a local-only
loop. Keep one result per roster participant, original roster ordering for
failure precedence, bounded concurrent listings, the shared deadline and
existing cleanup on any failure. A remote participant without required peer
transport remains the existing typed failure, never an empty capture.

This reuses the trusted in-process handle and previously authorized table
binding; it does not create a public unauthenticated endpoint or bypass the
tenant binding, fence, query identity or deadline checks. Nonempty local
captures retain their current query-owned lifetime.

### F2: REVISED — preserve existing correct empty-capture behavior

The alleged missing empty retention/timer bypass is **already implemented**.
`FetchLiveTailService::capture_active_streams` (`scribe/tail_rpc.rs:735–777`)
obtains the capture's revision and, when `capture.is_empty()`, returns
`capture_id: None`, no streams, and that revision before calling `retain`.
`RegistryTailStreamDiscovery::admit` (`server/oracle/tail_discovery.rs:253–267`)
records every answering participant's revision before testing for a capture ID.
Thus empty captures do not currently create the expiry task in `retain`
(`scribe/tail_rpc.rs:860–894`). No duplicate production special case is needed.

The final task should make preserving this path an invariant and prove that
local routing uses it under both TLS modes. Empty capture still carries its
publication revision through `admit` to `Oracle::list_live_routes`; dropping
that revision would make a stale published cut appear complete. A capture
refused for unsettled publication or an error cannot become successful empty.

Use the real `LiveCapture::is_empty` at `scribe/memtable.rs:1954–1962`. AGY's
example `memory.is_empty() && staged.is_none()` is too narrow: the current
registry can supply a `Some` lease containing zero staged sources. No new
empty-representation convention should replace the existing method.

### F3: REVISED — delete current negative-proof state, not a stale expression

The old `A || (B && A)` expression is **not the current code**. The current
warm branch at `oracle/mod.rs:3010–3028` combines
`has_no_active_routes_fast` with the cut-cache no-live flag and
`PersistedOnlyProofCache` epoch/roster/cut-generation checks. AGY's historical
line reference is not an actionable current edit.

The selected source-snapshot mechanism retires the actual cross-statement
negative-proof machinery:

- `TailStreamDiscovery::{has_no_active_routes_fast,persisted_only_epoch}`;
  `PersistedOnlyEpoch`, `PersistedOnlyProof`, `PersistedOnlyProofCache` and the
  token-only test in `oracle/tail_discovery.rs`;
- the Oracle `persisted_only_proofs` field/initialization and warm/cold record,
  validity and invalidation branches (`oracle/mod.rs:1192,1555,3005–3067,
  3177–3195,3255–3276`);
- `BifrostCatalog::{all_tables_have_no_live_routes,mark_no_live_routes}` at
  `catalog/bifrost_catalog.rs:750–781` and the cut-cache `no_live_routes` set,
  mark/check helpers, and flag invalidation bookkeeping
  (`catalog/cut_cache.rs:135,174–205,244,260,263`);
- `RegistryTailStreamDiscovery::has_no_active_routes_fast` and
  `FetchLiveTailService::has_no_live_data_fast`; remove their now-unused
  subordinate flag APIs/state only after verifying no remaining consumers.

Preserve the real listened cut cache, its generations, notification/reconnect
handling and stale-cut eviction. `cut_cache_generation` may become unused
after proof retirement; remove it only when its actual callers are gone. Do
not delete `fill_generation` or listener epochs used to fence real cut fills.
Keep physical/logical plan templates and in-memory source rebinding.

The root's concurrently authored remediation revision 2 now records the agreed
replacement in original item 11 and structural-plan Phase 1's no-active-routes
bullet; it does not leave snapshot-mechanism approval pending. A query takes a fresh
authoritative local snapshot; remote participants retain frozen-roster peer
capture/revision validation. Cross-statement distributed emptiness reuse is
retired. That is a selected mechanism replacement, not an unimplemented future
optimization and not a weakening of source visibility or result terminals.

AGY's absolute assertion that a network RTT *cannot* fit within 0.6 ms is
unsupported and should not become a requirement or finding. The structural
plan defines a 16-vCPU/32-GiB 9950X ClickBench envelope; the current runner
starts one `LocalServer`, bulk-loads it, restarts it, then times full-SDK
queries (`clickbench.rs:500,545–552,561–647`). Retain that exact benchmark
target/topology and all production functional guarantees. The selected
mechanism adds no universal sub-millisecond promise for arbitrary remote
fanout. Local routing must be ordinary production behavior under TLS as well
as non-TLS; do not hide a benchmark-only source mode in the runner.

### F4: RESOLVED by current source; preserve the demonstrated ordering

**Cross-shard selection ordering is established in source.**
`LiveCapture::take` (`scribe/memtable.rs:1890–1942`) collects all memtables,
acquires each writable-then-immutable read-guard pair and holds every guard
while selecting memory sources and calling `registry.capture_staged`. It
excludes memory generations reported superseded by publication, captures the
registry revision/staged lease, and only then drops the guards. Appends/freezes
cannot change those maps during this selection. This supplies a statement
selection boundary, not a promise that the query includes writes accepted
after its selection.

**The global publication Notify is not a global refusal condition.**
`ScribeHotSourceRegistry::capture_staged` (`scribe/hot_source.rs:918–929`)
reads the table's revision under the registry lock and returns `None` only
when a publishing entry matches both requested tenant and table. Unrelated
publications do not make it refuse. `FetchLiveTailService::capture`
(`scribe/tail_rpc.rs:803–842`) creates the Notify future before the capture
attempt; it waits only after that table's capture returns `None`, under its
existing deadline, then retries the full capture. A global wake can cause a
harmless recheck; it does not establish cross-tenant waiting. Reject the
suggested new per-table publication-notifier machinery absent a separate
observed defect.

**The first-small-append shortcut defect is CONFIRMED.**
`Memtable::insert_with_layout` (`memtable.rs:346–376`) appends writable rows
without registering a frozen generation. Production `insert_committed_slice`
(`shards.rs:5871+`) calls it; completed fencing inserts, publishes inspection
state and acknowledges rows, then only freezes keys reaching size threshold
(`shards.rs:4601–4648`). `finish_stage` lowers pending ownership after
`complete_fenced_group` returns (`:4474–4477`). A first below-threshold batch
on a fresh Scribe can therefore be acknowledged and writable with pending zero
and the never-registered registry still reporting empty. The production
non-TLS local warm shortcut consumes that false predicate. Removing the
shortcut and using the real capture fixes this at the existing source owner.

## Complete source-selection and failure contract to carry into the task

1. Pin the published cut using the existing catalog owner and freeze the
   participant roster. No new PostgreSQL coordination state, lease, freshness
   knob, public source mode, or write-visibility barrier is needed.
2. On every physical-template hit as well as cold planning, obtain each
   participant's actual capture using the per-participant local/remote rule.
   A truly empty frozen Scribe roster needs no captures. Use captures only for
   that statement/attempt; do not reuse an empty result on a later statement.
3. Preserve empty revisions and route nonempty captures through existing
   `admit`. Nonempty query-owned captures keep their deadline/release behavior;
   failed multi-peer admission releases every capture that succeeded.
4. `Oracle::list_live_routes` (`oracle/mod.rs:3443–3446`) compares every Scribe
   revision, including an empty capture, with the pinned per-node revision.
   Higher revision marks the table's cut stale. `build_physical_root` evicts
   stale cuts and returns no root; captured ownership drops/releases before
   rebuilding. `classify_one_build` (`:2139–2162`) repins and rebuilds under the
   same deadline, counting selection retries. This cut-mismatch loop is
   deadline-bounded, not limited to a single repin.
5. Distinguish that loop from roster staleness: `discover_live_routes`
   (`:3368–3378`) refreezes once after first `StaleIdentity`. A still-stale or
   unavailable listing then sets `listing_lost` and follows existing degraded
   source behavior. Deadline maps to `QueryTimeout`; authorization/binding
   maps to `QueryPeerSecurity`; other state/protocol faults map to
   `QueryExecutionFailed` (`:3414–3440`). Never convert these into complete
   successful empty. Preserve the existing explicit degraded terminal rather
   than promising full rows across unavailable sources or creating a new
   shared-process outage. Do not introduce retry after Analytical selection.
6. A validated empty route set can still restore the existing physical
   template (`:3077–3120`). Nonempty routes invalidate the persisted-only
   physical-template entry and feed fresh planning; carry the capture forward
   if listing scopes match (`:3179–3185`) instead of capturing twice.
7. Every selection error/cancellation/deadline releases its owned capture and
   staged lease through the existing lifecycle. A retained source must remain
   charged while its query/reader holds it. Restarted Scribes restore their
   publication revisions before serving, as the owning architecture requires.

These decisions close the material source-selection questions. The implementer
may choose private helper names and per-participant future composition within
them. No separate snapshot service or owner abstraction is justified.

## Focused closure proof and existing test owners

New tests must record their actual exact names after creation; do not invent
selectors. Required connected scenarios are:

- Warm the query/template on an empty/persisted table, acknowledge its first
  small streaming batch below freeze/rotation threshold, and immediately query
  through real SDK/server. Return the writable rows under TLS and non-TLS.
- Take an empty local capture at publication revision R+1 while Oracle holds
  cut R. Preserve its revision, retain zero capture IDs/timers, evict/repin and
  return the published rows exactly once.
- Exercise mixed local+remote frozen participants with TLS. Local matched
  identity/fence uses the direct handle; wrong local fence is rejected even
  when empty; remote transport remains mTLS. Release reaches the same owner
  that retained each nonempty capture.
- Race append/freeze/stage/publication with selection across multiple shards.
  Test exact rows and ownership; while table A's publication is held, unrelated
  table/tenant B is not refused by A's publication mark. Reuse existing scoped
  registry behavior instead of adding a new notification subsystem.
- Preserve existing peer loss, restart/refreeze, deadline, security,
  degraded/failure terminal and capture-release journeys. Measure the unchanged
  single-server ClickBench full-SDK Q00/Q06 targets after implementation under
  the plan's explicitly requested gates; this source validation runs none.

Existing useful owner tests (not execution evidence):
`scribe::hot_source::tests::staged_captures_are_scoped_ordered_and_exclude_other_authorities`,
`scribe::hot_source::tests::a_publishing_generation_refuses_capture_until_it_settles`,
and `scribe::tail_rpc::tests::active_rollover_during_capture_is_read_once`.
Their exact inline command form is `mise exec -- cargo nextest run --locked -p
vala-bifrost-redux --lib -E 'test(=<one fully qualified name above>)'`.

The existing `oracle` journey binary declares module `distributed` in
`tests/bifrost/oracle/main.rs:32`; relevant existing scenarios include
`distributed::live_query_routes_only_relevant_scribes`,
`distributed::published_workers_and_live_scribes_share_one_plan`, and
`distributed::live_query_terminal_failure_matrix`. The owning managed lane is
`mise run test:bifrost:journey:oracle`; focused iteration preserves its
Postgres/migration, journey profile and ignored-test contract and records the
actual exact selector. No new full-journey aggregate or benchmark is introduced
by this validation.
