# Gateway Overview

[Interactive mock](index.html) · [C](c.png) · [Inspect](inspect.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Partial data](partial.png) · [Styles](study.css) · [Interaction](study.js)

**C · Hybrid approved.** In the fictional seven-day window, hover over December 15 or focus a chart and use arrow keys. Failures and p95 latency rise together. Filter to support to investigate. The largest seven-day failure count belongs to support / gpt-4.1-mini. The full-window table alone cannot identify the cause of a spike. Select internal-chat to see why the known cost excludes 3,828 calls.

[Cloudflare](https://developers.cloudflare.com/ai-gateway/observability/analytics/) brings requests, tokens, errors and costs together. [Vercel](https://vercel.com/ai-gateway) breaks down usage by model, provider and project. [Portkey](https://portkey.ai/blog/analyze-your-llm-calls-2-0/) uses latency, cost and request filters for investigation. [LiteLLM](https://docs.litellm.ai/docs/proxy/ui/chat_ui) summarizes spend, requests, tokens and success over selectable periods. C adapts these conventions to Wyrd’s [Observe overview](../overview/review.md). The layouts are proposals.

## Rebuild boundaries

Follow [Gateway reads](../../product-reads.md#gateway), [independent panels](../../../spec.md#administration) and the [current Overview](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/gateway/Overview.tsx). Counts, known costs, outcomes, latency and the model page load independently. Split one outcome result into successful calls and a separate scale for failures and policy refusals. Keep the time axis when latency fails. Show p50 and p95 from the server for each bucket. Keep per-model p95 separate. Do not infer time to first token, cache savings or a cost series.

Keep the existing deployment filter, 24h, 7d and 30d windows, and fixed window during model paging. Preserve server order and the 50-pair page limit. Display known totals per currency, with unknown amounts identified separately. Do not derive headline values from a partial page. Recording counters refer to the serving process alone.

The offline study uses one complete eight-row fixture and a single currency. Each window and deployment selection illustrates a sample response. The panel selector simulates missing latency or cost summary independently. Production reads, paging, live traffic and navigation to other Gateway pages are outside this mock.
