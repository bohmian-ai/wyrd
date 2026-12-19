# Observe overview

[Interactive study](index.html) · [Narrow screen](narrow.png)

## What happened around 14:30 UTC?

The sample shows rising request volume, error rate and latency. Drag over 14:20–14:45 on any chart. Billing has the highest error rate during that interval, while checkout has more failed entries. Select billing to narrow the overview by service. Open a recent failure to inspect the exact failed root and its child call. Browser Back restores the filtered board. Ranking tells you where to investigate. It cannot establish which service caused a failure.

## Layouts

The maintainer selected **C**. Keep the five-minute buckets in this two-hour example, with request count, error rate and p50/p95 latency on the same time axis. The compact charts trade vertical detail for immediate access to both lists. Counts above are from 1440 × 900 screenshots with study controls hidden. At 1280 × 800 with study controls visible, C fits seven service rows and five failures. On narrow screens the lists stack.

[OpenObserve Service Catalog](https://openobserve.ai/docs/user-guide/data-exploration/traces/service-catalog/) compares services using trace-derived request, error and latency data. [Grafana Application Observability](https://grafana.com/docs/grafana-cloud/observe-and-act/monitor-applications/application-observability-kg/services/) opens on a service catalog. C combines this convention with Wyrd’s approved aligned charts.

## Data boundaries

Follow the [existing query definitions](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1530) and [Observe read budgets](../../backend-reads.md#observe). The eight independent sections are requests, error rate, latency, trace totals, log totals, services, distinct service count and recent failures. Each has one HTTP request and one Bifrost statement. Launch them in parallel. Load selector choices on demand. No per-service preview queries or invented health scores.

- Charts, request totals and recent failures use trace roots. Service rows use server, consumer and root spans grouped by service, version and environment. One request can enter several services. Never total service rows to derive requests. The mock uses one version per service and a single selected environment.
- Show up to 12 service rows ranked by error rate and the six latest failed roots. The service count covers distinct names. Sorting in this study rearranges just the displayed rows. An error log is independent of a failed root.
- The example uses deterministic synthetic telemetry. The layout, selectors, chart selection and trace navigation are local. Refresh redraws the sample. The trace illustrates the existing inspector and does not establish a production dependency. No backend reads, durable links or production changes are included.
