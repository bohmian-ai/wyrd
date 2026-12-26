# Bifrost search implementation plan

[Approved revision 4](spec.md) · [Finalized design](design/notes.md) · [Benchmark hold](#benchmark-hold)

## Next action

Resubmit [007 cases 1–4](tasks/TASK-007-ranking.md#acceptance-in-order)
together for independent acceptance after
[review 01](review/task-007-acceptance-01/verdict.md). The revised
observations address [FIND-007-1 through -6](review/task-007-acceptance-01/findings-validation.md)
at the same starting source
`6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`. Before implementation,
require both [local Vortex gates](tasks/TASK-007-ranking.md#release-and-execution-order)
on the integrated base. Run A through Astra PASS and integration before B.
The initial benchmark hold remains in force.

The maintainer reports 006 implemented. Its
[second acceptance review](review/task-006-acceptance-02/verdict.md)
covered cases 1–4. Preserve its historical scope and evidence.
007 uses the current shared owners without depending on 006 file formats.

The maintainer confirmed [005](tasks/TASK-005-history-bytes.md#verification)
was implemented and approved at `a90a6e71888a05543da10dd83d91fe22a952835d` after its
[second acceptance review](review/task-005-acceptance-02/verdict.md).
[004 case 1](tasks/TASK-004-l1.md) retains its reviewed offline scope.
Case 2 needs its completed artifact and separate acceptance. Do not
reopen 001–003, merge the OLAP worktree or start timing.

The integrated Tasks 001–003 alignment review closed all findings (`F1–F7`,
fuzzy DP banding, `R1–R2`) with verdict `ALIGNED` at `8d3176eaa6`.

The maintainer confirmed that [TASK-001](tasks/TASK-001-e1.md) and
[TASK-002](tasks/TASK-002-a1.md) passed implementation review. Their task
records identify the code available here. The [acceptance review](review/phase-1-acceptance-03/verdict.md)
records the original test decisions separately.

## Component verification

At `8d3176eaa6`, `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)'`
passed all 87 selected tests (E1 text, A1 history, A2 span candidates, and
alignment regressions F1–F7 / R1–R2 / banded fuzzy DP). Earlier at `14178306f`,
nextest run `e27470ff-9fc8-4fdb-8d42-954f7becbcd2` passed 54 tests (26 text, 28
history). These checks cover in-memory components only and do not authorize
production integration or replace historical review evidence.

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)'
```

## Source and acceptance

Original packet source `d1799b41a48a895090f9a4d02b1d1b2d3a762a75` on
`change/bifrost-vortex-nextgen-search`. The approved packet is a working
tree overlay. The following SHA-256 values identify the contract and
design inputs. Preserve the reviewed working tree or snapshot it with
the task files when initiating review. The initial dirty files were
packet Markdown only. No production or harness changes.

```text
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
01b6c8bf3a6cf3c170228c1846093b026f1edac9f374fab39068c623dc690083  design/notes.md
e335824747fc96ce47284546c2c4625cc5e6a6d75d3d27334e2af033a77b299a  design/engine.md
0abc32733e74d547293cf9d0cc8d57e6ca579b71ab326a5db4d5b06f8d124d32  design/tokenization.md
bdcd959a48b77b309731ce42f8a3126c58c519f13bea1ac6b0dc9eb117ef3483  design/workloads.md
```

Task numbers are local to this packet. Relative Rust module paths
start in `crates/vala/vala-bifrost-redux/src/` unless otherwise specified.
Read each task with the cited design, its numbered [requirements](spec.md)
and the shared verification rules here. Preserve existing evidence. Match
the task's actual predecessors and source at each review. Record the
tested revision, selectors, findings and verdict alongside that task's
numbered cases and link the verdict in this register.

For new paths, independent review covers the scenarios. TDD
`NOT_APPLICABLE` means the implementer supplies tests with the capability.
For changed executable behavior, before review pin the actual starting
source and tests, exercise the real entry point, record exact selector,
behavioral RED, working controls and test-only delta. A missing input or
build failure is never RED. Preserve adequate existing assertions. Renew
affected acceptance if reviewed tests or observations change.
Only maintainer-initiated `$wyrd-task-review` in acceptance mode returning
`ACCEPTANCE_READY` releases the covered scope. Implementation records
actual evidence. Candidate review closes each task. Follow
[acceptance integrity](../../spec-driven-development.md#acceptance-integrity)
and [execution rules](../../implementation-execution.md).

### Review pins

These SHA-256 values identify current task contents including appended evidence.
Historical verdicts retain their own original pins.
For 004 case 1 also retain the reviewed comparison source and the exact
selection in [004](tasks/TASK-004-l1.md#acceptance-in-order).
Recompute affected pins if a task changes. These pins identify a proposal,
never a review verdict.

```text
d58502e857a3587fc0c5172a6e05ad148ab8320fca3a32cbe9a8832cf1c888fd  tasks/TASK-004-l1.md
ce89b712e1b31985fcbc3c7bbb8cd1bf1226d035fe74944f8f607aad730a2398  tasks/TASK-005-history-bytes.md
575e8d4cb004a0530935d274dd58349bdeee474fd13217af822edf6d82468236  tasks/TASK-006-file-indexes.md
f59da244ce669e145e643fecb0e1fb94953f71150390063e06daabfb6b17884c  tasks/TASK-007-ranking.md
6bc6048256470509fa968c58a1f93ab6b6c7ff31f39214e0455686622fa825ca  tasks/TASK-008-vortex-storage.md
c272fd69714ba53719148ddc561e64aeff7beef6e066030cc311a76060db717e  tasks/TASK-009-oracle-sql.md
4c94255e1598456159c434b86fe1e1de7b1e4707948bec2c5ca3e3e7b8d2fb36  tasks/TASK-010-index-lifecycle.md
77c58af55415371491193b389e33b48e1bb1859ce196d4dea8b358f12e771657  tasks/TASK-011-agent-telemetry.md
84a73be3f6a6cad3022295a382050bcd91ae11999ed1a38139f2081c59c04d56  tasks/TASK-012-discovery.md
5376bdfcf457c1c10c1221f9b2e5adee36ab132ea30e54c646820cdb3c95b0cc  tasks/TASK-013-log-search.md
702460bb50da5d2a4a5cd874ab3680d429eb2adf8c3655bb1db20215ad735a80  tasks/TASK-014-agent-qualification.md
```

## Workstream register

### Prior evidence and offline mapping

| ID | Status | Inputs and work to plan | Completion evidence | REQ | Task and evidence |
|---|---|---|---|---|---|
| E1 | Complete · `8d3176eaa6` | Build the shared [analyzer](design/tokenization.md), exact matcher, in-memory postings and BM25 over supplied statistics in Bifrost `vortex/text`. | Real log and custom batches agree on positions, source offsets, matches and scores. Detect corrupt positions, bounded work and release on refusal. | 002, 003, 005, 012, 016 | [TASK-001](tasks/TASK-001-e1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |
| A1 | Complete · `75262d687c` | Consume canonical span batches from trace projection and bulk input. Extract typed parts, encode local prefixes and reconstruct original evidence beside Variant. | Verify shared AB references, branch and retry provenance, byte-exact strings, typed values, grant boundaries and canonical fallback. | 016, 018 | [TASK-002](tasks/TASK-002-a1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |
| A2 | Complete · `75262d687c` | Feed actual occurrences into E1. Use supplied authorized field statistics and reduce to local span candidates. | Compare split and unsplit reduction, changed rarity, role and tool exclusions, provenance and zero filter scoring. Leave global statistics and limits to Oracle. | 005, 016, 017, 018 | [TASK-003](tasks/TASK-003-a2.md) · [acceptance](review/a2-acceptance-02/verdict.md) · [candidate PASS](review/a2-candidate-03/verdict.md) |
| L1 | Case 1 ACCEPTANCE_READY, case 2 held | Map all 92 pinned SearchBench queries once. Label independent expected answers, including Q13, Q24 and time endpoints. | Reconcile every operand, projection, ordering, limit and comparison rule. Check E1 selections and structured-only exceptions. Preserve full SQL verification for L2. | 003, 016, 020 | [TASK-004](tasks/TASK-004-l1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |

### Remaining sequence

Each row owns one building block. The input column and `depends_on`
identify starting inputs. Additional inputs apply only to the named
cases. Numbers order the acceptance record, not independent execution.
All releases require the acceptance rules above.

| Task | Delivered outcome | Inputs | Release dependency |
|---|---|---|---|
| [005](tasks/TASK-005-history-bytes.md) | Reopen lossless agent histories from independent bytes | 002 | Complete · maintainer approved |
| [006](tasks/TASK-006-file-indexes.md) | Encode and reopen text, identifier and shared-content indexes | 001 | Implemented per maintainer. Preserve prior review scope |
| [007](tasks/TASK-007-ranking.md) | Compute corpus statistics, rank matches and reduce results | 001, 002, 003 | Review all four cases together. Land lint gates before A, integrate A before B |
| [008](tasks/TASK-008-vortex-storage.md) | E3 — Integrate schema policy, Vortex readers and the single writer | 005, 006 | After G and all three layouts. Joint indexed proof with 009 |
| [009](tasks/TASK-009-oracle-sql.md) | E2 — Execute parameterized text SQL on one authorized view | 001, 006, 007 | After G. Start exact execution alongside 008 |
| [010](tasks/TASK-010-index-lifecycle.md) | Maintain index coverage and reindex through Forge | 008 | After reviewed file support |
| [011](tasks/TASK-011-agent-telemetry.md) | A3 storage and T1 — Store agent histories and retrieve traces and conversations | 005, 006, 008 | After reader rollout and the indexed log control. Independent of discovery |
| [012](tasks/TASK-012-discovery.md) | E4 and A3 discovery — Rank logs, custom records and spans across consumers | 007, 008, 009 | After indexed parity. Cases 3–4 add 003, 006 and 011 cases 1–2 |
| [013](tasks/TASK-013-log-search.md) | L2 — Optimize log search and qualify OLAP and SearchBench | 008, 009 | Cases 1–2 add both 004 cases and 012 cases 1–2. Timing held by case |
| [014](tasks/TASK-014-agent-qualification.md) | Optimize and qualify agent telemetry storage and retrieval | 011, 012 | Held. External comparison also needs participant and scoring agreement |

005 is complete. Serialize shared module declarations, writer registration
and Cargo changes through one integrator. Keep OLAP fork pins independent.
No overlapping Cargo work against the same target.

After G, develop 008 readers and 009 exact evaluation in parallel.
Use 009 on 008 files for the disable check. Prove filter and position
parity in both tasks’ third cases before distributed scoring or discovery.
Pin this first equally indexed log control before 011 enables physical
reuse. With reviewed file support and reader rollout, 011 can proceed
while 009 adds distributed scoring. Repeat parity including scores on
one revision to close 008 and 009. Record the initial control and the
first reuse commit even while timing is held.
010 and 011 need no ranked discovery. After 012 cases 1–2, run log
correctness and span discovery independently as their inputs land.
013 case 3 can be measured at the joint checkpoint once authorized.
No timing result gates functional development.

### Phase 2 — Integration prerequisite G

**Open.** 008–014 are forward scopes only. Before their acceptance,
pin the merged source, surviving owner symbols and actual prerequisite
outputs. Refresh affected cases against that base. Current path names
guide discovery and never authorize dependence on retiring code.
The following evidence belongs here under [REQ-016](spec.md#req-016--independent-components-and-integration).
Do not create substitute tasks for the other branches.

- Record the accepted [phase 5 retirement](../bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md)
  manifest and both reviewed executions of identical assertions on all
  13 families. Confirm legacy removal, cold planning, warm template
  rebinding, local and follower paths, resources, interruption, fallback
  and older reads. Pin the merged OLAP, verdict, citation and Vortex
  revisions. Obtain 43 correct answers for that exact base via accepted
  evidence or untimed correctness checks. No timing during the hold.
- Reuse the [verdict journeys](../verdict-response-mapping/tasks/TASK-001-jev-verdict-checks.md)
  for an inspectable verdict from one native invocation. On the same
  base use the citation branch's server integration harness
  `crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs` and
  corresponding mounted-PDF journey. Verify original page from one
  extraction across runs and restart and no unselected evidence or
  citations through a restricted mount. Pin the actual merged assertions
  and selectors. Skipped or missing proof keeps G open.
- Reconcile [edition rollout](../../../architecture/bifrost-design.md#vortex-write-editions),
  nested bindings, recovery, permissions, public and peer contracts and
  waits with the merged owners. A conflicting edition ID or changed
  boundary returns for specification approval. Verify the Forge schema
  assumption before 010. Do not edit applied migrations.
- Prepare the changed-path REDs for 008 and both 011 paths on their actual
  bases before those cases are released. Preserve current reads and
  supply the reviewed test source and controls. No such RED is claimed
  in this pre-merge packet. G leaves timed OLAP exit and Q outstanding.

## Component lane

For 005–007 use inline Rust tests with real in-memory inputs. Never read
a catalog, install a writer, change wire contracts or manufacture an
Oracle runtime. Record actual new test names after authoring. Run the
[named-test command](../../../TESTING.md#named-tests) for each case with
`-p vala-bifrost-redux --lib`, then the [component selection](#component-verification)
and the affected owner selection including new modules. Keep A1's
canonical occurrence walk and E1 exact evaluation independent of their
encoded readers. Assert known positives for allocation, byte, read and
work probes before relying on zeros. Observe release on error, refusal,
cancellation and success. Check that diffs stop before gated owners.
Apply [common checks](#common-checks).

## Integration proof

Use the repository Postgres lifecycle and real WyrdTestServer. No
credentialed service or benchmark substitutes for functional tests.
Follow [TESTING.md](../../../TESTING.md#bifrost) and use each confirmed
selector through its environment owner before the applicable capability
lane. `mise run test:bifrost:journey:<scope>` maps as follows.

| Scope | Existing proof and extension point |
|---|---|
| oracle | `crates/wyrd/wyrd-testing/tests/bifrost/oracle/` distributed, published, peer, prepared and analytical activation/lifecycle journeys |
| otlp, scribe, forge, server | Sibling targets under that directory's parent. Reuse logs_export, trace_export, claim/ack, live_rewrite, query and query_lifecycle harnesses. |
| sdk | `crates/shared/wyrd-client/tests/integration/pg_bifrost_e2e/` registration, Variant and timeline journeys |
| mcp, python, typescript | MCP server journeys and SDK language harnesses below. Use `mise run test:cli:journey` for CLI delivery. |

Use `mise run test:bifrost:integration:redux`, `test:bifrost:integration:server`
or `test:bifrost:integration:sql` through mise for affected real seams.
Inspect the same execution at source, worker, exchange and terminal.
Use positive controls for every zero, count each remote contribution once,
and compare independent labels and forced exact on the same capture.

**Resource proof for 009 and every added worker loop.** Use
[REQ-012](spec.md#req-012--bounded-work-and-cleanup). With fixed output
and admitted scratch increase block count and prove zero heap allocation
per block after setup. Vary hits at fixed chunks to expose per-hit polling
or synchronization. Interrupt just after a check, include oversized tokens
and dense lists, measure maximum deltas through exit for all four units.
Verify cancellation before each payload submission, no subsequent I/O,
release and successful reuse after refusal. Disabled diagnostics must
remove updates, allocation, clock and lock work. Check actual loop and
execution probes, never elapsed time alone.

**Wait proof.** List each added or moved PostgreSQL, Scribe, storage or
Vault wait against [REQ-015](spec.md#req-015--wait-and-durability-boundaries).
Observe unchanged WAL fsync and batch fence, nonblocking audit, permissions
before access and zero warm catalog statements with healthy listeners.
Trigger invalidation to prove a real coalesced reload. Check one authorized
cut, no new existence check on cache hits, no per-hit lookup, synchronous
recording or handler-side SQL. Maintain tenant separation through caches,
workers, spills and peer delivery.

### Surface owners

Keep typed wire schemas and stable errors in `crates/wyrd-spec/src/vala/api.rs`
and the existing catalog. Use `crates/shared/wyrd-client/src/bifrost/`
facade, table, query and blocking owners. Server paths under
`crates/wyrd/wyrd-server/src/` are `bifrost/{routes,service,convert}.rs`,
`query/{routes,service,collect}.rs` and `mcp/bifrost.rs`.
Reuse `crates/wyrd/wyrd-cli/src/{cli.rs,query/mod.rs}`.
Carry affected contracts through Rust, Python
`sdks/wyrd-sdk-python/src/bifrost/` and authored stubs, TypeScript
`sdks/wyrd-sdk-ts/native/src/client.rs` and `wyrd/src`, schemas, examples
and machine-readable docs. Use existing transports and exposed scopes.
For SQL and discovery test Rust, Python, TypeScript, HTTP, CLI and MCP
through the server. Exercise each new management operation on every
surface it ships. Check typed errors as well as success and denied access.
Reuse Python `tests/integration/bifrost/test_bifrost_e2e.py` and
TypeScript `wyrd/tests/integration/{query-bifrost,bifrost-write}.test.ts`.
Follow directory guidance. Never hand-edit generated artifacts.

### Common checks

Run focused tests and applicable owner lanes sequentially, then
`mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`
for Redux changes, and `mise exec -- git diff --check`. For changed
boundaries run applicable `mise run check:deps`, `mise run check:tenant-isolation`,
`mise run codegen:check`, Python `py:format:check`, `py:lints`,
`py:typecheck`, TypeScript `ts:format:check`, `ts:lints`, `ts:typecheck`,
`ts:napi:check`, `docs:check` and `check:examples` through mise.
Reserve aggregate journeys and `verify:bifrost` for integrated review.

## Benchmark hold

**Active.** While `wyrd-vortex` needs the host run no mini benchmarks,
full benchmarks or profiles. Implementation checkpoints, functional tests,
wait audits and review continue. Record the merged control before enabling
search and the first equivalent indexed log build before physical reuse.
Preserve tested revisions locally. In this register record each candidate,
control, build, hardware, dependencies, resources, coverage, input and
decision. No timing without separate authorization after release.

Follow [REQ-023](spec.md#req-023--milestone-checks-and-final-qualification).
Do not accumulate a backlog. Skip isolated changes. After the first
integrated check, combine related milestones. Repeat a short check only
for a named risk the workload exercises that could change the decision.
Use the most recent accepted equivalent control on a quiet host, or
measure the pinned control first. Keep the initial comparison for
cumulative drift. Preserve failures, correct, retest, commit, re-review
and repeat against the same control. Run full verified unprofiled work
before separate profiling and structural diagnosis. Repeat affected
full comparisons after fixes. Never infer qualification from a mini run.

## Qualification gate Q

013 cases 3–5 and 014 open per case. Keep separate evidence for the full OLAP
comparison, indexing cost, physical generalization, log leadership,
internal telemetry and independent agent standings. Missing comparable
runs leave the corresponding claim open. Record limitations and
repeat affected proof after later edits. Only the maintainer initiates
integrated change review.
