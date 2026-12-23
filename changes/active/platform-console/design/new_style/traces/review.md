# Trace detail review

[Interactive mock](index.html) · [Without messages](metadata.png) · [Tree](tree.png) · [Graph](graph.png)

## One trace, different kinds of work

In the checkout example a payment call times out and a second attempt succeeds. The client span records an error even though the checkout returns HTTP 200. In the support example, select the SQL read, policy tool and chat call in turn. The chat span reports OK. The separate linked verification fails two requirements. Neither the trace error count nor the model call status changes because of that judgment.

The maintainer selected A as the default and C as the resizable bottom dock. Preserve the [26px rows](../../../spec.md#investigation) in both positions. At 1440 × 900 both selected examples fit in the right inspector. At 1280 × 800 the inspector scrolls independently. The study switch is for review only.

## Rendering rules

- Preserve the [waterfall](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/TraceWaterfall.tsx) and [TraceGraph](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/trace/TraceGraph.tsx). Keep one span selection across waterfall, tree, graph and docking. Use the recorded parent for edges. A span link is a separate relationship. Keep missing parents disconnected. Keep the existing grouped sibling behavior and local minimap zoom.
- Use a shared time axis, capped lines for expanded parents, 12px leaf bars, a 2px minimum and durations beside the bars. Preserve explicit service labels at roots and service transitions. Use service colors consistently across views, reserving red and an error icon for an error span. Show Unset, OK and Error distinctly.
- Preserve the [existing record renderer](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/RecordDetail.tsx#L485). All spans retain kind, service, IDs, timing, status, attributes, events and raw inspection. Show exception data and links when authorized and present. Use typed GenAI operation attributes to identify inference, agent and tool work. Preserve actual span names and underlying OTel kind. Never infer GenAI behavior from names.
- Use returned response model with request model fallback. Show input and output token counts separately when recorded. Missing counts remain absent. Show role-aware system instructions, input and output only from authorized content. When absent, default to Overview and keep available metadata. Do not infer whether content was withheld or never captured. Preserve the current fallback for unfamiliar message parts and independent generic input/output payloads.
- Keep Thread separate from OTel span links. Only recorded Wyrd relationships can link to a judgment. Preserve exact result selection and filter context. Keep prompts, responses and large attributes out of summary reads. Use the [existing read plan](../../backend-reads.md#trace-detail) for selected detail. The icons in the mock assume bounded kind and operation summaries. Confirm these fields in the typed projection. Never fetch per-row detail to draw a badge.

## Evidence

[OpenTelemetry’s Trace API](https://opentelemetry.io/docs/specs/otel/trace/api/) defines span identity, kind, events, links and status. The [GenAI inference convention](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/registry/spans/gen_ai.client.inference.md) is in development. Its [content guidance](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/README.md#capturing-instructions-inputs-and-outputs) treats instructions and messages as sensitive. The styling decision does not change instrumentation or enable capture.

[Inngest](https://www.inngest.com/docs/platform-and-operations/traces) puts application spans and workflow steps on a shared timeline. [OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/traces/traces/) combines waterfall and graph with span details. [Logfire](https://pydantic.dev/docs/logfire/observe/live/) supports changing the inspector orientation. [Sentry’s AI conversation contract](https://docs.sentry.io/api/explore/retrieve-an-organizations-ai-conversation/) distinguishes recorded content and token usage. These support one workspace with contextual details. The density choice is Wyrd’s.

## Mock scope

Use the OTel and OTel + GenAI controls, switch themes, try Metadata only, select spans, drag across the minimap and resize or move the inspector. The mock uses two local 11-span fixtures. Graph is a visual approximation of the existing React Flow view. It does not exercise large-trace paging, repeated-sibling grouping, access control or real instrumentation. The Thread example illustrates only the judgment relationship. Copy link points to a local sample.
