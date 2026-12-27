# Bifrost search roadmap

Status: finalized

[Shared decisions](design.md) · [Published plan](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/plan.md) · [Implementation tree](https://github.com/bohmian-ai/wyrd/tree/6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a/crates/vala/vala-bifrost-redux/src/vortex)

## Agreed sequence alongside OLAP

While OLAP work continues, prioritize component recovery, then global
ranking on supplied inputs (007) and the offline SearchBench map (004).
Mapping can proceed alongside ranking once the recovered matcher is
available. Design the Vortex edition, index policy and public contracts
during this period.

Production wiring starts after the [functional handoff](#integration-and-qualification-remain-open).
Oracle then owns distributed statistics and execution on a real authorized
view. Final OLAP performance qualification can follow integration.
Benchmark runs still require explicit authorization.

## Selected first change

[Recover the bounded search components and their tests](../../active/bifrost-search-recovery/design/notes.md) on current main.
Accept this independently of production integration. First prove that the
same supplied log and custom batches yield identical exact and indexed
matches, positions and scores with caller-supplied statistics. Then recover
lossless histories, local span matches and detached indexes. Reopen bytes
after dropping all builders, compare with exhaustive reads and force
corruption, restricted input, refusal and cancellation. Keep every existing
reader and writer on its current edition. No public API or OLAP rollout.

### Selective cherry-pick inventory

The [branch](https://github.com/bohmian-ai/wyrd/tree/change/bifrost-vortex-nextgen-search)
diverged from main at `57448e8f8` and includes unrelated OLAP work through
`df418c73c`. Use the following inclusive groups in order. They select the
28 commits touching the old crate after that OLAP checkpoint through
`6ddd2ebe1`. Retain fixes and tests with their features. Compare the
adapted result with the final source tree, including Bloom and trace bindings.

| Historical task | First through last commit | Import and evidence |
|---|---|---|
| 001 | `ebf9a4376` … `d334dc944` | Text analysis, predicates, positional postings, BM25 and work limits |
| 002–003 | `3a0bf969a` … `579346c19` | Reversible histories, occurrences and local span winners |
| 001–003 repairs | `bbb5f95e3` … `8d3176eaa` | Alignment fixes. The branch records 87 passes at this pin only. |
| 005 | `5fbf029a3` … `a90a6e718` | Detached archive, field bindings and acceptance tests. Historical approval recorded. |
| 006 | `51cb73500` … `6ddd2ebe1` | Text, exact IDs, shared-content postings and sensitive fields. Implemented. Recorded second review covered cases 1–4. Verify 5–6 explicitly alongside them. |

Use `9647f4558` for the packet. Exclude workflow edits, superseded plans
and older architecture patches from the code import. Review the decisions
in `63600d0ca` and `d1799b41a` against today's architecture before cutover.
The published tip `d808a5be6` changes build pins, including Vortex
`a935d053b` versus main's `ca4c38922`. Preserve main's dependency graph
and resolve only required codec, Unicode and test dependencies there.

- Adapt the three Vortex subtrees to [bifrost-storage](../../../crates/vala/bifrost-storage/src/vortex)
  and keep source mappings under [tables/traces](../../../crates/vala/bifrost-storage/src/tables/traces).
  Reuse today's module and test split. Avoid replaying the old root test move.
- Old tests call private [execution allocation probes](../../../crates/vala/bifrost-execution/src/fused/test_support.rs#L739).
  Execution already depends on storage. Reuse the probes at a test boundary
  that can access both or move the shared test instrumentation down.
  Preserve allocation sensitivity without a reverse dependency.
- Recheck imports, visibility, error ownership and metering. Main's
  `lint:bifrost:file-lines` covers split Bifrost roots. The separate local
  Vortex metering guard requested for 007 was not evident on this base.
  Resolve its coverage of UTF-8, CRC32C and mandatory work contexts and
  verify negative controls before starting 007.

## Remaining changes and dependencies

| Outcome | Dependency and current state |
|---|---|
| Exact population statistics and fair reduction (007) | After ported 001–003. Independent of file formats. Renew review of [all four cases](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/tasks/TASK-007-ranking.md) together against the new base. Integrate statistics before winner reduction and excerpts. |
| Offline query map (004) | Independent of production. `c0ef8745f` supplies an acceptance test only. Q01–Q92 mapping and its separate review remain open. |
| Production file support and SQL (008–009) | After functional handoff below. Bind 005–006 to the shared writer and both readers. Integrate predicates through bifrost-oracle and bifrost-execution. Require scan parity before distributed scoring with 007. Prove logs and custom fields first. |
| Coverage and reindex (010) | After 008 and schema disposition. Use bifrost-forge and vala-sql. Verify concurrent appends, durable retry, cancellation and stale publication refusal. |
| Original span retrieval (011) | After file support and reader rollout. Prove OTLP and bulk through detail, waterfall, hosted verification and linked timeline across Forge. Independent of ranked discovery. |
| Multi-source discovery (012) | Combine 007–009 for logs and custom rows. Add spans after integrated history and occurrence matching. Prove each shipped surface including denial, ties, fair allocation and terminal failure. |
| Qualification (013–014) | Deferred pending explicit benchmark authorization. Logs need the workload map and integrated search. Agent comparisons need retrieval and discovery. |

For 007 preserve the [six review findings](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/review/task-007-acceptance-01/findings-validation.md).
Count duplicate ordinary rows, skip statistics inputs on filters, charge
row visits across groups, exclude nested restricted content from rarity,
bound simultaneous retained allocations and interrupt long comparisons
and replay. Ten spans repeating one message must produce ten eligible hits
and one rarity contribution. With 1,000, 2, 0 and 100 eligible rows, a
20-hit request must allocate 9, 2, 0 and 9.

## Integration and qualification remain open

Revision 4 REQ-016 requires reviewed [OLAP retirement evidence](../../active/bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md).
Main still contains [vortex_engine](../../../crates/vala/bifrost-execution/src/vortex_engine).
Pin the surviving paths, accepted 13-family before/after replay, resolved
fork and all 43 correct answers on the same merged base. Reconcile the
verdict and citation checks with current verification owners. Require
inspectable verdict evidence from one invocation, original PDF page after
restart without re-extraction, and restricted mount exclusions. No evidence
here establishes that handoff. Resolve obsolete prerequisites explicitly
before integration. Keep isolated component work independent.

Preserve a merged pre-search control and an equally indexed log checkpoint
before generalizing the physical path. REQ-014 and 020–024 retain the five
OLAP bounds, fixed 1M/100M comparisons, full 1B SearchBench workload and
nine-shard Agent comparisons. The 100M log targets include at least 80%
published throughput, at most twice durable bytes, at least 5× faster
selective warm counts and at most 110% competing p99. Agent storage must
beat ordinary Variant on settled bytes and search must beat exact warm p99.
These are targets. No integrated speedup, storage saving or competitive rank
has been established. Functional acceptance and release remain separate.
