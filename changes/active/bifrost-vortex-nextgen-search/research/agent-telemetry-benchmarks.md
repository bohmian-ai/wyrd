# Existing agent telemetry benchmarks

December 2026 background for the [workload design](../design/workloads.md).
Reviewed public documentation, query definitions, scorer and committed
results. The maintainer selected the full Exgentic traces-v2 corpus. No workload executed.

## Recommendation

Use documented production workflows to decide what to measure. I found no
widely adopted, cross-vendor agent telemetry database benchmark that
establishes leadership. Keep AgentLogsBench as a source of example queries.
Its scoreboard is outside the proposed targets. The [MatrixOne Q05 issue](https://github.com/matrixorigin/matrixone/issues/28716)
demonstrates some independent use. Six included adapters alone do not
demonstrate six independent submissions or broad adoption.

## Evidence of production use

| Source | What the team does | What to compare in Bifrost |
|---|---|---|
| [Lyft on LangSmith](https://www.langchain.com/blog/lyft-built-a-self-serve-ai-agent-platform-for-customer-support-with-langgraph-and-langsmith) | Locate a customer conversation, open its execution graph, inspect model and tool inputs and outputs to diagnose a complaint. | Time to find the right trace, display its tree, then retrieve the exact recorded payload. Also time full SDK delivery. |
| [Ramp on self-hosted Langfuse](https://langfuse.com/users/ramp) | Reflect reads and scores groups of traces to find recurrent agent failures. | Sustained retrieval of complete evidence for evaluation while interactive readers and writes continue. Exclude model inference from database timing. |
| [Langfuse engineering](https://langfuse.com/resources/engineering/clickhouse-at-agent-scale) | Handles bursty writes, filters and dashboard aggregates separately from retrieval of multi-megabyte content. | Measure time to visibility during bursts, payload bytes read for metadata views, and tail latency when opening one large span. |
| [Langfuse user report](https://github.com/orgs/langfuse/discussions/12868) | One user reported a trace load failure above 200,000 observations and questioned tool-definition retrieval. | Treat this as a failure case, not a typical trace size. Check explicit size limits, payload projection and absence of silent truncation. |

These are documented workloads, not shared comparative timings. Prioritize
Langfuse on ClickHouse as a self-hostable comparison and LangSmith as a
product reference. Require matching result contents and durability before
comparing performance.

[ClickHouse's ClickCannon](https://clickhouse.com/blog/building-clickcannon-a-tool-for-benchmark-clickhouse)
was used for ClickStack sizing with about 2 TiB of internal OpenTelemetry
traces. The [tool](https://github.com/ClickHouse/ClickCannon) is public.
It replays data while simulating user queries. Its ClickHouse-specific
driver and internal data cannot be assumed to supply a portable agent
benchmark. Reuse the concurrent replay method where Wyrd capacity already
supports it. Repetition of a small corpus can distort compression results.

## Self-hosted comparison audit

The maintainer agreed to avoid paid services, inference and proprietary
datasets. Treat published proprietary numbers as context only. This was
a source review of the following revisions. Local operation has not been
verified. No single portable head-to-head runner emerged.

- **Langfuse first.** Its [tau2-support experiment](https://github.com/langfuse/langfuse/blob/370bd76bf2/packages/mcp-bench/experiments/tau2-support/README.md)
  maps 4,448 recorded τ²-bench conversations into observations, including
  tool results, errors, model usage and outcome scores. It pins upstream
  files and checks digests. The full transcript is mapped to trace input.
  That mapping alone cannot establish per-call history compression.
  Reuse the fixtures and question definitions. The [MCP trials](https://github.com/langfuse/langfuse/blob/370bd76bf2/packages/mcp-bench/README.md)
  grade coding agents and use provider credentials in the documented jobs.
  Skip those trials. Compare the local OSS server via [OTLP and the
  observation API](https://langfuse.com/self-hosting/upgrade/versioning).
  Published production experience above is evidence for workloads, not
  a matched latency baseline.
- **MLflow second.** The [tracing microbenchmarks](https://github.com/mlflow/mlflow/blob/d937a21562/dev/benchmarks/tracing/test_trace_perf.py)
  use 100-span inserts, searches by tag, state, name and time, and a
  simulated agent workflow. The [fixture](https://github.com/mlflow/mlflow/blob/d937a21562/dev/benchmarks/tracing/conftest.py)
  uses SQLite and the direct store for insert/search. Reuse scenarios.
  For latency compare the [OTLP/HTTP server](https://mlflow.org/docs/latest/genai/tracing/opentelemetry/ingest)
  with a declared SQL backend and consume complete results over its API.
- **Phoenix as a separate optional comparison.** Its [load testing setup](https://github.com/Arize-ai/phoenix/blob/94df9a4395/scripts/devops/vignettes/online-eval-load-testing.md)
  includes a generator and mock provider for online evaluation. It does
  not supply comparable database rankings. The [license](https://github.com/Arize-ai/phoenix/blob/94df9a4395/LICENSE)
  is Elastic License 2.0. Keep it distinct from permissive OSS comparisons.
- **SpurDB for storage experiments.** Its [local sample loader](https://github.com/onehouseinc/SpurDB/blob/575bcb7c47/README.md#load-sample-traces)
  defaults to 100 synthetic traces. The [reported AWS tests](https://github.com/onehouseinc/SpurDB/blob/575bcb7c47/docs/benchmarks.md)
  use different inputs and infrastructure. The loader is useful for
  connectivity. It does not reproduce the published results.

## AgentLogsBench

VeloDB's [repository](https://github.com/velodb/agentlogsbench) supplies
synthesized observation records derived from agent workflows, downloadable
1M, 10M and 100M tiers, adapters and an Apache-2.0 benchmark harness.
The [main edition](https://github.com/velodb/agentlogsbench/blob/main/common/config/edition.json)
requires all 20 queries to succeed. The reference system is an AWS
m6i.8xlarge. All six 100M entries in the May 12 dashboard snapshot report
99,950,144 documents. Use the actual input count for correctness.

The [query catalog and data](https://github.com/velodb/agentlogsbench/blob/main/data.generated.js)
show what the public comparison can establish.

| Queries | Coverage | Limit |
|---|---|---|
| Q01–02 | Filtered lists and trace summaries | No time to visibility under ingest |
| Q03 | One trace ordered by sequence, including input and output | A bound target and selected columns, no full OTel envelope or latency distribution across many trace IDs |
| Q04 | Parent and child expansion within a trace | Different from Wyrd's one-hop inbound links across traces |
| Q05, Q08, Q11, Q13–15 | Tool failures, terms, phrase, structured filtering and substring retrieval | No proof of role or message-part boundaries |
| Q06–07, Q09–10, Q12, Q16–20 | Usage, latency, cost, provider and dynamic payload analytics | No controlled experiment varying history reuse |

Use the prescribed observation table, promoted fields and dynamic payload.
Native indexing is permitted. No hidden payload flattening or extra promoted
columns. Evaluate an ordinary Bifrost user table for the public workload.
The suite's string identifiers and row shape do not establish that the
built-in span table, OTLP collector, SDK timeline or verifier is fast.

**Protocol discrepancy.** The edition specifies serial execution, one
warmup and five measurements with median scoring. The [dashboard](https://github.com/velodb/agentlogsbench/blob/main/index.html)
and [raw Doris record](https://github.com/velodb/agentlogsbench/blob/main/doris/results/m6i.8xlarge_agentlog_100m.json)
use three timings. The first is cold and the minimum of the last two is
hot. For each mode I added 0.01 seconds to both query times, divided by
the corresponding shifted fastest time and took the geometric mean over
20 ratios. The combined score is the product of relative hot, cold, load
and data size raised to 0.6, 0.2, 0.1 and 0.1 respectively. The README
disclaims measuring load time but the dashboard includes values for all
six engines. With all queries and engines selected, Apache Doris leads
at 1.14 hot, 1.60 cold and 1.28 combined. For Q03 alone DuckDB's best
warm time was 3 ms versus 20 ms for Doris. A combined win and a trace
lookup win are different outcomes. Pin the exact upstream revision and
confirm the accepted runner and scoring protocol before claiming rank.

## Existing complementary evidence

- [Exgentic/traces-v2](https://huggingface.co/datasets/Exgentic/traces-v2)
  is an OTel-shaped Parquet corpus of recorded benchmark executions,
  10,573 sessions with 626,278 spans, about 469 MB compressed, licensed
  CDLA-Permissive-2.0 according to the card. It includes model calls,
  tools, agent roots, timing and JSON-string messages. The [chat subset](https://huggingface.co/datasets/Exgentic/agent-llm-traces-v2/blob/main/README.md)
  removes tool spans, roots and some repeated failures. Use the full version
  for repeated-history analysis. Inspect recorded fields before inferring
  link coverage, missing payloads or exact repeat rates. A replay through
  OTLP needs an audited mapping. Repeating the corpus verbatim would
  artificially reward deduplication.
- [SpurDB](https://github.com/onehouseinc/SpurDB/blob/main/docs/benchmarks.md)
  documents acknowledged OTLP/protobuf throughput to object storage and
  SQL trace reads at 12 GB and 250 GB, including 50-client throughput.
  Its writer persists files to S3 before acknowledging and publishes Iceberg
  asynchronously. Distinguish durable acknowledgement from visibility and
  compare equal projections, concurrency and cache states. This is a
  project-specific methodology, not a cross-engine leaderboard.
- [SmithDB](https://www.langchain.com/blog/introducing-smithdb) and
  [Brainstore](https://www.braintrust.dev/blog/brainstore) report useful
  product latencies. I found no shared run on the same fixtures, hardware
  and response contracts. Keep these as context.
- [Wyrd capacity cases](../../../../benchmarks/README.md) already cover
  concurrent span lookup, typed and long-tail attribute filters, OTLP
  writes and competing traffic. Check actual Vortex dispatch, projections
  and fixtures before treating a case as equivalent to the UI or SDK.

## Remaining evidence gaps

I found no single reusable suite that jointly verifies the linked SDK
timeline, exact verifier evidence, role-aware search, history sharing
across retention boundaries and full query latency while ingesting. Before
writing new scenarios, map existing cases to these outcomes and inspect a
sample of the full corpus for actual repetition within and across hours.
No new benchmark implementation, downloads of trace shards or runs are
part of this review.
