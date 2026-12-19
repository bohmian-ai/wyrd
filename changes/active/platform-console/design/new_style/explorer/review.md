# Observe · Trace explorer

[Try the explorer](index.html)

## Which layout helps explain a spike?

At 14:41 UTC, errors cluster as traffic rises and the slowest traces take longer. Drag over the cluster to narrow the window. Select Error, switch between Traces and Spans, then open a result. Back returns to the list. The graphs continue to describe the same search in either tab.

The maintainer selected B. On narrow screens keep the shared axis and scroll the results table horizontally.

## Same search, two questions

- **Which requests were affected?** Traces shows one row per qualifying trace. The root service, start, duration, span count and errors describe the available authorized trace. Matched counts only spans satisfying every filter together. A failed child can coexist with a successful retry.
- **Which calls were affected?** [Spans](ai.png) shows each matching operation. The sample GenAI predicate finds 927 spans in 309 traces. Open the first chat timeout to see all seven spans, three marked matches and the selected chat call. Switch to All OTel to investigate HTTP, database and messaging operations alongside GenAI.
- The GenAI example shows request model and token counts where [span fields](../../../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs#L106) are present. A dash means unreported. [Gateway call charges](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L259) stay out of span rows. The mock assumes no cost attribution.

## Evidence and boundaries

[Sentry Trace Explorer](https://docs.sentry.io/product/trace-explorer/) pairs trace and span samples with configurable columns. [OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/traces/traces/) presents traffic, errors and duration with trace results. [Logfire Live](https://pydantic.dev/docs/logfire/observe/live/) connects matching records to a timeline. Wyrd uses a shared horizontal time axis to compare all three series.

Follow [trace matching](../../ui-architecture.md#agreed-trace-matching) and the [Observe read budgets](../../backend-reads.md#observe). Bucket matching spans and their errors by span start. Compute p95 from whole durations once per qualifying trace. The mock places trace durations by trace start. The full-window percentile uses individual traces. Empty latency buckets stay blank.

The page and shared summary use two HTTP requests in parallel. The proposed ceilings are five Bifrost statements in two engine waves for Traces and four in one for Spans. Reuse the summary when switching tabs with the same search. The screenshots show already opened facets, which cost separate reads on demand. No per-row reads.

This standalone study uses synthetic telemetry, local filters and sample WHERE choices. Live only changes the control state. The explorer reuses the [trace detail study](../traces/review.md) for the waterfall, tree, graph and resizable inspector. The first visit opens on the right. Move the inspector below and the next selection remembers that choice in the browser. The screenshots show the same chat span in both positions. Back restores the previous list. Use the same operation symbols on span rows and in trace detail. Keep model and token information separate from the operation symbol. Shell navigation, durable URLs and backend execution are outside the mock.
