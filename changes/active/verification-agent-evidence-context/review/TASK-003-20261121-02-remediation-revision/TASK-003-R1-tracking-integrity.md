---
id: TASK-003-R1
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 7
original_task: TASK-003
remediation_revision: 2
findings: [FIND-TASK-003-1, FIND-TASK-003-2, FIND-TASK-003-3, FIND-TASK-003-4, FIND-TASK-003-5, FIND-TASK-003-6, FIND-TASK-003-7, FIND-TASK-003-8, FIND-TASK-003-9]
---

# Restore Bifrost ownership of tracking reads and close TASK-003 findings

A scientist records trials, then finds and compares their recorded results through
one Bifrost read path. PostgreSQL coordinates writes; it never chooses search
candidates or supplies recorded-result metadata/completeness. A successful end
drains recording, while Bifrost independently proves when that recording is visible.

## Authority and preserved review history

Implement [approved spec revision 7](../../spec.md), especially REQ-001–005,
REQ-007, REQ-009 and the public/read/schema appendices. The maintainer explicitly
approved retaining `wyrd.experiment_runs` for write coordination, assigning all
recorded-result reads/search/completeness to Bifrost, adding terminal expected
counts and testing the connected flow on 2026-11-21. These are approved scope
revisions, not newly discovered review findings.

Original task: [TASK-003](../../tasks/TASK-003-experiment-tracking-core.md).
Reviewed base: `9ab076082308055da7bba61f51460350adfdb175`; candidate:
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`; actual original review is their
three-dot diff. The original review audited spec revision 6 at that commit.

Retain its [nine validated findings](../TASK-003-20261121-01/findings-validation.md),
[verdict and acceptance matrix](../TASK-003-20261121-01/verdict.md),
[execution evidence](../TASK-003-20261121-01/verification.md), and
[first R1 packet](../TASK-003-20261121-01/TASK-003-R1-tracking-integrity.md).
This document supersedes that R1 packet's correction scope and closure scenarios;
it is revision 2 of the same remediation task, not a second implementation round.
Unchanged valid evidence carries forward, but cannot prove the new ownership/schema
boundary. No finding is closed by this document. TDD remains VIOLATED for the
original scenarios 2–4 and parts of 5; do not manufacture historical RED.

## Diagnosed gaps and correction owners

The original ledger defines each finding once. Apply these correction boundaries:

| Finding | Gap and obligation | Existing owner and affected consumers |
|---|---|---|
| FIND-TASK-003-1 | SQL's 1,000 newest starts exclude older matches/winners; REQ-007 requires discoverable eligible history. | Remove SQL Run candidate selection and application-side evidence filtering/ranking. The server's Bifrost recorded-read owner executes the full comparison query. |
| FIND-TASK-003-2 | Named continuation re-resolves Experiment instead of retaining its identity; REQ-007. | Existing cursor/resolution owner binds exact Experiment/query and actual ordering position across pages. |
| FIND-TASK-003-3 | Only the first same-name metric context is compared; REQ-007's any-context predicate. | Existing Bifrost query projection tests all qualifying latest series, preserving AND across predicates. |
| FIND-TASK-003-4 | Invalid contexts/descriptions enter the queue and poison valid records; REQ-003/004/005. | Shared Rust writer/common validation, seeded from authoritative start/resume write state. |
| FIND-TASK-003-5 | Supplied contradictory UID is ignored; REQ-003/007 exact identity. | Existing registry resolution and recorded association/context owner enforce optional-UID consistency. |
| FIND-TASK-003-6 | A split multirow write can acknowledge before later refusal; REQ-002/005/009. | Existing Scribe outbox acknowledgement accounting; preserve stable identities and all fence users. |
| FIND-TASK-003-7 | Approved Rust accessors/metadata/borrowed batches absent; public appendix. | Existing WyrdClient/Experiments/ExperimentRun and Rust SDK exports. |
| FIND-TASK-003-8 | OpenAPI and terminal-error descriptions disagree with runtime; task-owned public contract/proof. | Existing routes/OpenAPI suite, MCP/client descriptions, CLI reference and generated docs. |
| FIND-TASK-003-9 | New redundant path attribute violates TESTING. | Delete only the newly added attribute in the existing CLI test target. |

All Rust, HTTP, MCP and CLI recorded-result consumers use the same server read
owner. Python/TypeScript recording wrappers remain TASK-004; mechanical projections
change here only if a shared public contract actually changes.

## Approved ownership and schema correction

1. **PostgreSQL coordinates writes.** Retain the approved Run table for start/resume/
   record/end decisions, immutable-parameter/context validation, retry identity,
   lifecycle and expected accepted counts. Retain only state serving that workflow
   or constructing its revisions. Card definitions/listing and exact Card resolution
   remain registry operations. Do not add a new SQL table, analytical history copy,
   ledger or search index.
2. **Bifrost owns recorded reads.** Reuse `HistoryReader`, `ScheduledQueryCaller`
   and the existing query admission/tenant-authority path. Search, `get_run`,
   `get_metric_history` and `list_artifacts` derive their recorded data and
   completeness from the four history tables. Remove tracking-row reads/fallbacks,
   SQL candidate selection and overlays of SQL status/labels/source. Registry
   lookups for exact Card identity remain allowed. Do not introduce another query
   engine or treat Bifrost and its DataFusion execution as separate owners.
3. **Terminal history is self-describing.** Add to the existing
   `bifrost.experiments.runs` schema only the revision-7 nullable Int64 fields:
   `expected_parameter_count`, `expected_metric_rows`, `expected_association_rows`.
   They are null for running revisions; terminal revisions carry all three
   nonnegative values, including zero. Capture them with `closed_sequence` from
   the accepted terminal coordination snapshot. They mean distinct fixed parameter
   names, all metric observation rows (not summaries), and all accepted association
   rows (not just current outputs). Preserve them on same-status end replay.
4. **Completeness is queried in Bifrost.** For the exact Experiment/Run, select
   its latest recorded revision, restrict history to its terminal closed sequence,
   and compare visible accepted counts with that revision's expected totals.
   Missing/inconsistent completion evidence stays pending. Do not infer complete
   history from status, maximum sequence, latest summaries or the presence of one
   terminal row. Apply complete-only selection before final result ordering/limit.
   Failed/truncated query execution cannot return a successful tracking result;
   degraded visibility cannot certify completeness.
5. **The complete query determines the page.** Evaluate latest revisions, typed
   parameter equality, exact associations, labels/source/parent, per-series latest
   metric predicates and required ordering inside the existing Bifrost query path.
   Preserve the entire supported RunQuery and missing-metric semantics. Bound
   output and execution using existing admission/resources/deadlines; never use a
   total-history cutoff, client materialization of all Runs, or resource exhaustion
   disguised as an empty/exhausted page. Cursors bind the selected exact Experiment,
   unchanged query and ordering key with the stable Run-ID tie-breaker. Keep the
   approved live/eventual behavior; no frozen cross-request snapshot is added.
6. **Acknowledgement and visibility remain distinct.** Write-operation responses
   may acknowledge coordination state before Bifrost visibility. Until the first
   Run revision is visible, search omits it and `get_run` uses the existing Run-not-
   found response; no SQL fallback manufactures a recorded result. Document this
   bounded visibility expectation and use public reads to observe it. Do not add
   public flush or writer-coordination protocols.

Schema ownership is `vala-bifrost-redux/src/tables/experiments.rs`; terminal row
construction/decoding is the existing server experiment history owner. Apply the
same field/type/nullability definitions in staged rows and readers. Built-ins are
creation-only: rebuild affected disposable test warehouses; no nullable-upgrade
compatibility path, schema migration, backfill or alias is permitted. This packet
does not authorize deleting a deployed warehouse or its evidence.

Keep the original admission/outbox/public-contract corrections: validate before
mutating the bounded writer; queued/delivered/resumed associations remain usable;
reject contradictory optional UIDs; acknowledge a split write only after every
part succeeds; expose permanent failure and retain transient retry identities;
preserve nonblocking audit. Complete the approved Rust API at existing owners,
correct factual refusals without changing runtime error semantics, and remove
only the new redundant CLI path attribute. No new recording or delivery subsystem.

Non-goals: multi-writer coordination, leases, takeovers, new SQL history, sampling,
publication helpers, UI implementation, new guides, new dependencies, unrelated
cleanup, or retroactive TDD repair. Internal completion totals do not require a new
public Run shape or error code merely because they exist in the stored schema.

## Observable closure scenarios, in implementation order

Use real producer outputs and the owning consumer path. Record each actual new
test's exact selector and expected missing behavior before RED. Preserve the
original working assertions; update those that assert the superseded SQL read or
late-validation behavior. These scenarios extend existing requirements and the
approved revision; they do not define a second product contract.

1. **Terminal evidence proves completion** — approved revision 7, REQ-002/005/009,
   and FIND-TASK-003-6. Extend canonical schema proof and server projection tests
   using rows constructed by the production writer and decoded by the production
   reader. Cover running null totals, terminal zero totals, expected parameter/
   metric/association counts, repeated metric samples, historical associations,
   and same-status end replay. Expose a terminal revision while separately omitting
   each expected record type: it stays pending and complete-only search excludes
   it. Make the missing row visible: it becomes complete. Later-than-closed rows
   cannot satisfy a missing earlier row. Missing/invalid completion evidence cannot
   certify completeness. Tier 2 production projection/query seam with all four
   canonical staged schemas; a lone terminal status/max-sequence unit test is
   insufficient.
2. **Scientist records and compares results** — approved revision 7, original
   scenarios 1/2/5, REQ-001/003/005/007/009 and FIND-TASK-003-1/3/5/7. Extend the
   existing Rust `experiment_tracking` story: real SDK → WyrdTestServer + repository
   Postgres/Bifrost → SDK. Register realistic shared Card fixtures; record distinct
   trials, typed parameters, repeated step metrics with multiple exact Model/Data
   contexts, associations, labels/metadata revisions and producing source. Finish
   trials, then search/read their exact identities and values through public APIs.
   Assert latest recorded metadata defeats old revisions, all supported AND filters,
   parameter Int64/JSON preservation, role/context, parent/source, every finite metric
   comparison, qualified/unqualified contexts, missing metric including `ne`, latest
   versus best in both directions, and finished-complete versus pending. A sparse
   active metric is discoverable before end. Compare live-tail and published results
   using the existing sanctioned `flush_bifrost` test control; no public flush API.
   Keep the small journey readable; split focused outcomes in the same story rather
   than hiding assertions in a generic framework.
3. **History exceeds the old search boundary** — FIND-TASK-003-1, REQ-007. In a
   focused real Rust SDK journey create 1,001 trial identities under one Experiment
   through the public recording path; reuse the Card setup, avoid unrelated records.
   An older-started trial is the only parameter match, a winning best result and a
   later-finishing result. It remains discoverable/ranked correctly, and bounded
   pages enumerate every eligible result with no duplicate/skipped stable IDs or
   false exhaustion. Assert completion exclusion before page selection. A cheap
   production-query fixture may additionally pin the scale case but cannot replace
   this connected search/recording journey with fabricated SQL registration rows.
4. **Exact cursor and deterministic pages** — FIND-TASK-003-2, REQ-007. Search
   Active V1 by name with multiple stable results and one-item pages; publish V2
   between pages. Continue V1 to exhaustion, then show a fresh search selects V2.
   Tied ordering values use stable Run IDs; no result is repeated or skipped for
   unchanged data. Changed query/cursor use is refused. Preserve exact Card UID
   checks and tenant authority; do not claim snapshot isolation for changing Runs.
   Tier 1 Rust journey plus pure cursor/query-position tests where useful.
5. **Recorded reads survive missing coordination rows** — approved revision 7,
   REQ-007/009 and the owner correction for FIND-TASK-003-1. In the server integration
   tier, use the public recording client to produce accepted complete Bifrost data,
   establish its readable result, then remove only that completed Run's coordination
   row through a scoped internal fixture. Search, `get_run`, metric history and
   artifact associations still return the same recorded result/completeness. Keep
   registry, authorization, Oracle catalog and Bifrost operational; do not take down
   PostgreSQL globally. The fixture is new bounded test work, not an existing SDK
   control. Raw SQL stays out of SDK journeys. Also inspect that the recorded-read
   owner has no tracking registration-query dependency or fallback. This proves
   executable independence rather than merely documenting it.
6. **One owner on every shipped surface** — approved revision 7, REQ-007/009,
   FIND-TASK-003-1/2/3/5/8. Extend existing HTTP, MCP and CLI tracking journeys with
   filtered/ranked search, complete-only exclusion and cursor continuation using
   recorded results. Keep exact identity/read-only behavior and stable error
   assertions. Preserve foreign-tenant empty/not-found and denied-operation behavior
   through the shared owner. Do not duplicate the entire predicate matrix on every
   adapter or add new binaries. Schema/catalog assertions prove dispatch uses the
   same typed request and result contracts.
7. **Query failures remain honest** — approved revision 7, REQ-005/007/009. At
   the existing server/Oracle test tier, force failure after schema or a result batch:
   tracking does not return a successful truncated page or complete Run. Exercise
   degraded source visibility: it cannot certify recording-complete. Reuse existing
   server query fault controls at their owning tier; no SQL/history fallback or
   silent retry with another engine. A selective missing-row fixture belongs at the
   projection/server seam; `hold_publications` controls verification Artifact
   publication and must not be presented as tracking/Scribe visibility control.
8. **Admission and exact reference integrity** — FIND-TASK-003-4/5, REQ-003/004/005.
   Queue valid work, then refuse unassociated contexts, empty/oversized descriptions
   and contradictory UIDs immediately with exact catalog errors and unchanged queue.
   Valid work still delivers and ends. Valid associations queued earlier, already
   delivered and preserved through resume remain usable. Direct HTTP/MCP/CLI input
   retains server validation. Update the current journey that expects bad-context
   enqueue success. Tier 2/in-process writer tests plus real recording/readback.
9. **Split writes do not succeed early** — FIND-TASK-003-6, REQ-002/005/009. At the
   existing outbox seam force one multirow FencedRows write into multiple streams:
   first success followed by terminal refusal must fail the waiter/drain; later
   transient refusal retains retry and cannot acknowledge early. After recovery,
   all accepted rows appear once under stable identity. One focused real recording
   seam/journey proves permanent partial rejection cannot return successful end.
   Keep nonblocking audit/fence users intact and terminal expected counts unchanged
   on idempotent replay. No synthetic host load or broad fault campaign.
10. **Approved Rust calls and public contract** — FIND-TASK-003-7/8/9. Exercise
    `client.experiments()`, specified read-only handle metadata and borrowed typed
    parameter/metric batches through the Rust journey. Fetch served OpenAPI and
    connect actual 400 closed-shape refusal to its declared operation status/code.
    Verify same-status end success and different-status conflict agree with MCP,
    client and CLI descriptions; document eventual first-read visibility. Regenerate
    machine-readable docs. Remove only the new redundant CLI path attribute and
    rerun the exact existing CLI journey. No historical RED or new guide required.

## Test owners, runners and evidence

Use the existing task owners in `mise.toml` and `TESTING.md`, scoped to the affected
behavior. No new integration target is needed:

| Boundary | Existing owner / runner |
|---|---|
| Canonical schema | `vala-bifrost-redux` inline table test; `test:bifrost:integration:redux` owner |
| Recorded query/projection and outbox | `wyrd-server` owning inline modules; `test:wyrd` owner with exact focused `--lib` nextest selection. `test:bifrost:integration:server` applies only if a selected existing integration target actually owns a new seam, not to inline tests. |
| Scientist and >1,000 history journeys | `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs`; `test:rust-sdk:journey` owner, package `wyrd-ai` |
| Missing coordination row / HTTP / query fault seam | Existing `wyrd-testing` server/Oracle targets and scoped server fixtures; `test:bifrost:journey:server` / `test:bifrost:journey:oracle` owners |
| MCP | Existing `wyrd-mcp` `mcp` target; `test:bifrost:journey:mcp` owner |
| CLI | Existing `wyrd-cli` `cli` target; `test:cli:journey` owner |
| OpenAPI | Existing served-document suite; `test:principals:integration` owner |
| Client admission | `wyrd-client` owning inline tests; exact focused selector with no external credentials |

Reuse the exact current selectors and managed Postgres/migration wrapper recorded
in the [original execution report](../TASK-003-20261121-01/verification.md).
Confirm and record new selectors before RED; do not invent test names here.
Repository-managed Postgres has distinct platform/tenant roles; server-tier SQL
fixture work uses its proper capability. Cargo commands run sequentially.

Run Rust format/lints, dependency and tenant-isolation checks, schema/projection
checks, generated contract checks and affected documentation/SDK checks. Preserve
valid unchanged evidence; the original GREEN results do not prove revision-7
behavior. Keep full integrated journey suites and broad `gate` for change review.

Record representative query plans, bounded result/memory behavior and latency for
the corrected search with increasing history; inspect that relational filters and
limits execute in Bifrost without a whole-history client collection. Do not invent
a throughput target. If Oracle/Scribe hot-path code changes, list every moved/added
PostgreSQL/Scribe/storage/Vault wait against its sanctioned boundary and provide
the required full clean `mise run bench:l1:bifrost` VALID comparison against the
newest compatible experiment/host history; smoke/subset/dirty runs are not that
evidence. No new wait or tracking-specific benchmark subsystem is authorized.

Append actual RED/GREEN/assertion locations and limits to these scenarios during
implementation. Return implementation evidence to the maintainer; do not launch
another review, commit, push, merge or deploy from this task.
