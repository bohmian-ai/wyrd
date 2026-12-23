# CLOSE-001 runtime SQL proof — 2026-11-28

Status: approved RUM SQL executed; implementation/integration and published-file
pruning evidence remain pending. This report replaces blanket "not executed"
wording for RUM only. [Machine evidence](closeout-001-rum-sql-proof.json).

## Environment and method

Used existing built wyrd-server 0.4.2 and TypeScript Bifrost query transport,
repository scripts/postgres/dev-server.sh + with-test-postgres.sh, isolated
working/config directories and a separately owned Postgres Compose project.
No development data/config was reset. No production code/test fixture framework
or new dependency was added. Collection/setup used existing Service declaration,
principal/application registration and RUM ingest producer methods.

Cargo.lock pins DataFusion 55.1.0 at fork revision
1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a. The experiment used existing binaries,
not a fresh server rebuild or proof of an embedded binary revision. Repeatable
integration evidence must use the normal locked build/owner test lane.

Seeded applications with 1, 50 and 51 observed views (63, 455 and 463 events).
Each view has an old LCP=10000 then a final LCP=100+i, INP=20+i, CLS=i/1000,
a resource and shared/unique error groups. First session has 55 additional
actions to exercise timeline continuation. Two page names expose view grouping;
independent app IDs expose application isolation. Batches use recorded session
sampling 100% or 25%. This is a small correctness fixture, not a benchmark.

Read SQL was extracted from the agreed page documents and passed with actual
bound parameters through Bifrost.stream/collect, not rewritten into another SQL
engine or counted as verified because unrelated old tests passed. Temporary
setup/run scripts and raw outputs are under /tmp/wyrd-closeout-sql-proof-h_g5icf7;
this report retains assertions/query hashes/plans, not credentials or row payloads.

## Results

- 33 base executions succeeded: eleven base statement variants at all three
  sizes (seven Performance reads, session list, groups, occurrences, timeline).
- Exact selected-error query and five cursor/page-filter variants succeeded;
  an outside-window measurement query returned no fabricated measurements.
- All 53 result checks passed: one latest vital per view, updated LCP excluded
  old outliers, page counts, normalized-resource failures/rates, sampling/app
  isolation, approximate affected-session tolerance, complete session/group/
  occurrence/timeline continuation and page membership retaining non-page events.
- Cursor checks retrieved 51 sessions, 52 error groups, 51 shared occurrences
  and 63 timeline events without duplicate/omitted displayed identities on the
  unchanged fixture. Group/occurrence receipt-time ties were exercised.
- Eleven EXPLAINs and three EXPLAIN ANALYZEs succeeded. Bound time/application
  predicates appear in TableScan partial filters and physical scan predicates.
  Ordered reductions/aggregates/TopK sorts remain; pages has its expected hash
  join and a pushed dynamic view-ID filter. These are real costs, not defects
  to conceal or proof that output LIMIT bounds memory or scanning.
- Retained PostgreSQL mapper test passed, including its newest/tombstone and
  history-index plan proof against the existing owner fixture. Exact command:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh --   cargo nextest run --locked -p wyrd-sql --lib   -E 'test(=queries::rum::pg_tests::current_artifacts_probe_one_newest_row_per_identity)'
```

## What is still pending

EXPLAIN ANALYZE reported Parquet files_opened=0; event rows came from live Scribe.
Therefore this proves native SQL/bind correctness, filter propagation and live
execution, not measured published-file/Bloom skipping, large retained-table
behavior or terabyte latency. Those need the existing published-data fixture/
scan-evidence lane when integration is implemented. No new benchmark is required.

The seven-query Performance endpoint/DTO, cursor/filter request changes, new
panels, HTTP/UI ownership cleanup and source authority updates are not implemented.
Run page/endpoint StatementCapture at two sizes after wiring them: invoking seven
SQL statements directly is not an automated proof that the production page
issues exactly seven or avoids accidental per-row followups. Exercise current
permissions, cancellation/stale responses and independent panel failures there.

Other Home/Verify/Observe proposed SQL and future PR/Home-selection schemas are
not verified by this RUM run. SQL contracts remain at their per-page owners.
These named remaining checks belong in CLOSE-001 acceptance/evidence, not an
unspecified instruction to an implementor to invent another review framework.
