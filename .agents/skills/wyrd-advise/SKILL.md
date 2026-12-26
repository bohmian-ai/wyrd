---
name: wyrd-advise
description: Recommend Wyrd product and architecture decisions, including SDK, Vala, Bifrost and operational tradeoffs. Use for advice, research or critique.
---

# Wyrd Advise

Lead with a recommendation, the outcome it serves and the strongest reason.
Check the premise against the current owner and actual consumer. Explain
when the existing path is enough. For a consequential choice compare
viable options on the same criteria, including cost, failure modes,
security and tenancy where relevant. Name the evidence that would change
the recommendation. Distinguish observation from inference.

Answer bounded questions directly. Consult only relevant authority sections
and current implementation evidence. Verify changing external claims with
primary sources and link them beside the claim. Use delegated research
only when authorized and useful for independent questions. Keep ownership
of the recommendation. Ask only about a material unknown that would change it.

Respect Wyrd's protocol vocabulary and ownership. Clients and the UI do
not own durable behavior. Wyrd reads external systems through `Source`.
Advice alone grants no changes. For an explicit, decision-complete edit,
follow [bounded execution](../../../changes/implementation-execution.md#change-contract)
without manufacturing a packet.

## Route knowledge progressively

Select the smallest relevant set. Follow specialist references to their
sources when they affect the decision.

| Reference | Select when the advice touches |
|---|---|
| [Wyrd protocol authority](../../../architecture/wyrd-design.md) | Card contracts, identity, doctrine, cross-service boundaries, or public surfaces |
| [Bifrost authority](../../../architecture/bifrost-design.md) | Scribe, Oracle, Forge, analytical storage, resources, or public query/ingest behavior |
| [Security posture](../../../architecture/wyrd-security-posture.md) | Authentication, authorization, credentials, tenant security, audit integrity, or external-network trust |
| [Operations authority](../../../architecture/operations/README.md) | Deployment, release, capacity, backup, recovery, SLOs, or incidents |
| [Repository rules](../../../AGENTS.md) | Card vocabulary, locked boundaries, ownership, dependency direction, or contract placement |
| [Implementation execution](../../../changes/implementation-execution.md) | Execution authority, adaptation, verification recovery, or completion evidence |
| [Rust](../../../agent_docs/rust.md) | Rust ownership, async, traits, allocation, or API shape |
| [Python SDK](../../../sdks/wyrd-sdk-python/AGENTS.md) | PyO3 classes, GIL, lifetimes, conversion, module registration, exports, stubs, or typing |
| [TypeScript guide](../../../sdks/wyrd-sdk-ts/AGENTS.md) | TypeScript SDK, declarations, or napi boundaries |
| [Testing](../../../TESTING.md) | User journeys, integration tests, unit tests, or repository verification |
| [Agent surfaces](../../../agent_docs/agent-surfaces.md) | MCP, agent-facing contracts, structured validation, or audit |
| [Errors](../../../agent_docs/errors.md) | Stable errors and Rust/Python/TypeScript/HTTP/CLI mapping |
| [Vala architecture](references/vala-architecture.md) | Broad Vala ownership, Bifrost orientation, or cross-domain choices |
| [Telemetry observations](references/telemetry-observations.md) | OpenTelemetry signals, correlation, observation identity, or payload sensitivity |
| [Evaluation](references/evaluation.md) | Verifiers, judge quality, scoring, or evidence |
| [Drift monitoring](references/drift-monitoring.md) | Drift signals, baselines, thresholds, alert noise, or monitoring policy |
| [OLAP serving](references/olap-serving.md) | Bifrost tables, ingest/query serving, admission, tenant safety, or analytical APIs |
| [Iceberg](references/iceberg.md) | Snapshots, catalogs, schemas, partitions, object storage, or compaction |
| [DataFusion](references/datafusion.md) | Logical/physical plans, provider pushdown, pruning, statistics, memory, or spills |
| [Arrow analytical interop](references/arrow-analytical-interop.md) | Arrow, RecordBatch, Parquet, PyArrow, FFI, or Python analytical boundaries |
| [Analytical operations reliability](references/analytical-operations-reliability.md) | Backpressure, durability, leases, repair, retention, SLOs, or failure recovery |
