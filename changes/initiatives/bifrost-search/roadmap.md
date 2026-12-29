# Bifrost search roadmap

[Design](design.md) · [Crate boundaries](crates.md) · [Qualification](qualification.md)

Status: finalized. The architecture and sequence are agreed.
[Shared sequences (`bifrost-search-history`)](../../completed/2026/bifrost-search-history.md)
is complete on `main` (PRs [#335](https://github.com/bohmian-ai/wyrd/pull/335)–[#337](https://github.com/bohmian-ai/wyrd/pull/337)),
selecting prefix sharing on measured retained bytes. Next recommended
parallel change: `bifrost-search-text`.

**Search target — #1 cold and #1 hot on SearchBench.** Require 92 correct
answers in both modes on one billion rows. Qualify the log SQL path as
soon as it is complete, independently of typed discovery and Agent
benchmarks. A lower rank keeps the leadership goal open.

**Recommended parallel change — `bifrost-search-text`.** Give a caller the
same positional selection over a supplied log batch and an unrelated
UTF-8 column. Start with hand-labeled workload examples. Prove exact
matching, then reopen compressed pages and prove the same positions with
zero body reads on covered counts. Use the real codecs with supplied
buffers. Keep the analyzer and page codec in storage. Put predicate and
selection work in execution so tuning it cannot pull ingest and Forge
into the dependency path. No public activation, catalog or session changes.

## Independent of the OLAP handoff

| Candidate change | Needs | Finish when |
|---|---|---|
| SearchBench mapping | Pinned workload in [qualification](qualification.md) | All 92 IDs have independent labels, operands and result comparators. Cross-check lexical cases when text is ready. |
| Text selection | Supplied final-order rows and grants | The text change above passes, including negative, null, Unicode, dense-list, skipped-block and interruption controls. |
| [Shared sequences](../../completed/2026/bifrost-search-history.md) · **complete** | Declared Variant paths and supplied rows | Reopen OTel, gateway-shaped tool loops and custom steps exactly. Compared four encodings, selected prefixes over flat references on retained bytes, verified selective frame reads and deterministic ordinary fallback. |
| Message extraction for search | Captured Variant examples and declared message mappings | Classify nested tool content, emit typed occurrences and retain source coordinates. Match canonical and reconstructed rows once storage is available. No provider logic in the codec. |
| Exact keys | Typed scalar and repeated input | Reopen full-key pages, distinguish incoming edges from ownership, reject corrupt ranges and compare selections with a scan. |
| Ranking and evidence | Text, then message extraction for occurrence reduction | Supplied authorized populations yield identical split and unsplit scores, distinct hits, source rounds and winner excerpts. Filter-only input visits no scoring state. |

Start the map, text, history and key changes independently. Give shared
histories a parallel owner from the start. With a single owner, label the
initial cases, deliver text, then histories and keys before finishing the
map and reducers. Keep small controls in their owners. No temporary
archive, mock query engine or production I/O. Use clean isolated worktrees
and one integrator for shared declarations and dependencies. Keep OLAP fork
pins unchanged. Each change needs its own agreement, spec, plan and
independent task review before implementation.

## Functional handoff — open

The current [execution tree](../../../crates/vala/bifrost-execution/src)
still contains `vortex_engine`. Do not attach search to it. Before changing
production owners, require the following evidence on one merged base.

- Record the resolved Vortex dependency, OLAP, verification and citation
  revisions. Pin the accepted [retirement replay](../../active/bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md).
  Require identical assertions before and after removal across parallel
  execution, prepared decoding, group/radix, front-light dictionaries,
  countwalk, distinct, two-pass top K, unordered grouped limits, ordered
  top K, cache and metadata, consumer retirement, storage and maintenance,
  security and resources. Exercise cold plans, warm rebinding, workers,
  followers, old editions, fallback, cancellation and grant refusal.
- Reconcile the [fork revisions and dependency graph](vortex-fork.md#build-and-integration-decisions).
  Identify which optional-range and governed decode operations the merged
  reader supports. Carry any gaps into storage integration before enabling
  the affected layouts. Preserve nullable child statistics on ordinary data.
- Require all 43 correct OLAP answers on that base. Reuse valid evidence.
  A missing result or skipped case keeps the handoff open.
- Verify [one invocation and its verdict](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_direct_execution.rs)
  with inspectable evidence. Verify [citations](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_citation_index.rs)
  resolve the original PDF page after restart with one extraction and
  that a restricted selection excludes unselected evidence and citations.
- Reconcile the affected architecture owners, peer and resource boundaries
  and edition availability. Preserve this base as the pre-search control.

The functional handoff permits integration work on the surviving owners.
Production activation additionally requires accepted OLAP exit, including
the [five measured bounds](qualification.md#cost-controls). Repeat those
bounds on the integrated candidate for qualification. Functional parity
alone grants neither production activation nor performance acceptance.

## Earliest benefit for Agent telemetry

1. **Before handoff**, prove bounded sharing and complete selected replay
   without a search dependency. Choose the shared representation. No existing
   table changes during this step.
2. **First storage milestone**, deliver shared file support, custom
   opt-in, trace access and [gateway request histories](telemetry.md#gateway-request-histories)
   together. Verify all readers and the writer on one build, including
   exceptions, uncovered fields, deletes and Forge rewrites. Gateway
   acceptance is required before activation alongside the OLAP conditions.
3. **At first publication**, enable managed span and gateway defaults.
   Existing trace and gateway callers benefit independently of distributed
   ranking, discovery and gateway text extraction. Record shared rows and
   settled bytes separately for each source after ordinary rewrites.
4. **Later**, expose ranked message discovery. Qualify storage, retrieval
   and content search separately on the complete Agent workload. The first
   storage release makes no performance claim.

## Integration after handoff

| Candidate change | Needs | Finish when |
|---|---|---|
| Exact SQL | Text, functional handoff | One real client request finds a phrase on live rows, hot objects and uncovered files in logs and custom data. Denial, deletes and terminal errors work through Oracle. |
| Shared file support | Text, sequences, message adapter, keys, functional handoff | Freeze all three layouts together. Verify storage-only custom paths and independent message indexing. Both readers restore logical values. Exercise every writer on the candidate, including disabled and declined fields. Verify [read and write readiness](operations.md#durability-and-activation) on the same build. |
| Covered analytics | Exact SQL and file support | Counts, groups, latest rows and joins agree with exact scans. Observe required and avoided reads. Pin this equally indexed log control before extending the integrated path. |
| Trace access | File support | OTLP and bulk span detail, waterfall, hosted verification, linked timeline and conversation equality survive Forge. No dependency on ranking or discovery. |
| Gateway request histories · first storage milestone | File support and existing capture | Prove [real capture, savings, selective reads and access control](qualification.md#gateway-storage) through Forge. Required alongside trace access. |
| Coverage and reindex | File support | One Forge job covers index gaps and sharing policy changes. Verify replay, cancellation, fences and uncertain commits. |
| Message SQL | Exact SQL and shared file support | Group eligible occurrences from spans and a custom table. Distinguish repeated parts from matching calls. |
| Distributed ranking | Covered analytics and pure reducers | Skewed workers, deletes, overlapping files, uncovered and live contributions produce exact global scores and winners within grants. |
| Discovery | Distributed ranking, then integrated occurrence reads for message sources | Prove logs and custom rows, then messages and exact capture reopening. Every promised surface preserves fairness, authority, evidence and all-or-error delivery. |
| Qualification | Integrated capability, controls and explicit timing authorization | Log leadership needs the map and complete SQL through distributed ranking. Agent comparison needs discovery and all trace consumers. Publish results and failures separately for each claim. |

Exact SQL and reader integration can proceed together. Trace access, gateway
storage and maintenance can proceed independently of covered analytics. Integrate
the first working slice before dependent changes. Put real server, SDK,
peer, SQL, storage and failure journeys at those integration boundaries.
Keep task checks minimal and scoped. Component success cannot close an
integrated obligation. Design approval alone starts no work or benchmark.
