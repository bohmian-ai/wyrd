# Experiment UI query proposal

Status: superseded by the maintainer-locked
[UI journey and performance requirements](experiment-ui-performance.md).

The earlier SQL proposal is withdrawn. Its separate completeness workflow,
16-table cutoff, query/latency budgets and proposed API are not agreed
requirements and must not be reused in specification or implementation.

The locked journey determines the reads:

| Screen | Bifrost sources |
|---|---|
| Runs and selected metadata | `bifrost.experiments.runs`; displayed cells use `parameters` and `metrics` in the same namespace |
| Metrics | `bifrost.experiments.metrics` |
| Parameters | `bifrost.experiments.parameters` |
| Artifacts and Plots | `bifrost.experiments.associations` joined to `bifrost.storage.objects` |
| Hardware | Loaded Run metadata plus `bifrost.experiments.hardware` |
| Lineage | Loaded Run metadata, `bifrost.experiments.associations` and Bifrost verification records |
| Native outputs within Run inspection | Recorded Run table bindings, then the selected Bifrost table |

Registry identity/definition/version reads use PostgreSQL. Upload coordination
is never UI data. Object bytes use existing authorized storage/readers. Loaded
metadata and applicable values are reused across pages; listings reuse existing
pagination. Query tests must prove correct values/counts, continuation and actual
statement counts at small and large data sizes, plus bounded results and source
scan evidence.

Any replacement SQL proposal must derive from that locked journey and existing
shared owners. It must not reintroduce the rejected workflow or invent numerical
limits before the concrete read plan establishes their need.
