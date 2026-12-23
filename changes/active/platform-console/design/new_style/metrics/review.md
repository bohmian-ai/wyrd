# Metrics explorer review

[Interactive mock](index.html) · [Narrow screen](narrow.png)

## Which metric changed?

The sample checkout service slows down near 14:41 UTC. Find the HTTP server duration chart and drag across the spike. Switch to client duration, then database duration, and compare the same interval. Select GenAI to see input and output token counts per operation at p95. Select the GenAI duration histogram to inspect inference latency. These are independent signals. A shared time window does not establish causation.

**Approved layout.** In C, eight complete entries fit at 1440 × 900. Long names wrap at separators. The metric title opens the picker when the sidebar is collapsed. Keep the time window, service, environment and applicable predicate when switching metrics. Drop incompatible grouping or aggregation choices. The mock opens on examples to compare layouts. Do not select an arbitrary metric on first visit.

## Evidence and scope

[OpenObserve Metrics Explorer](https://openobserve.ai/docs/user-guide/data-exploration/metrics/explorer/) uses a card grid with preview charts and a query builder. [Grafana Metrics Drilldown](https://grafana.com/docs/grafana/latest/visualizations/simplified-exploration/metrics/drill-down-metrics/) moves from discovery to individual metric breakdowns. C combines these patterns within Wyrd’s approved shell. [OpenTelemetry instrumentation](https://explorer.opentelemetry.io/java-agent/instrumentation/openai-java-1.1) illustrates the GenAI duration and token histograms.

Reuse [Wyrd’s metric selection](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1251) and [read budgets](../../backend-reads.md#observe). Retain instrument identity, unit, temporality, reset handling and histogram semantics. Histogram percentile estimates come from buckets. Show ≥ when only a lower bound is known. Latest, minimum and maximum summarize the displayed intervals. A maximum p95 is the highest interval p95 and does not represent a full-window percentile.

- With no selection, names and recorded points together cost two parallel HTTP requests and two Bifrost statements. Discovery returns names and identity metadata. A would need a separate bounded preview design. Avoid one request per card.
- One selected chart costs one HTTP request and one Bifrost statement for an ungrouped numeric series, two for grouping or a histogram, or three with individual labels. Group keys and cadence are separate on-demand reads. Keep the existing series and plot size limits.
- Recorded points opens a separate page of instrument records. The Series table uses chart values already returned. No per-series requests.

The study uses local synthetic examples. It illustrates searching, selecting, zooming, toggling series, grouping, alternate histogram views and paging. Points and distributions are illustrative fixtures, independent of plotted series. The scope controls simulate changes, WHERE offers a sample expression and Live changes button state. No telemetry is queried or streamed.
