# Gateway Deployments

[Interactive mock](index.html) · [C](c.png) · [No selection](none.png) · [Revoked credential](revoked.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interactions](study.js)

**C · Hybrid approved.** Find code-review. The credential is active. Five consecutive qualifying failures start a 30-second cooldown on the serving replica by default. Another qualifying failure can extend it and a success clears it. Read the configured fallback candidates in order. Select eval-judge to see why an inactive credential requires a different response. Close the pane to compare credential names across deployments.

[Cloudflare](https://developers.cloudflare.com/ai-gateway/features/routing/multi-provider-routing/) distinguishes models and their serving providers. [Vercel](https://vercel.com/docs/ai-gateway/models-and-providers/provider-options) separates provider selection from model failover. [Portkey](https://portkey.ai/features/model-catalog) centralizes provider connections and model access. [LiteLLM](https://docs.litellm.ai/docs/router/learn/concepts) documents deployment cooldown and fallback routing. These inform the information hierarchy. Wyrd's own rules determine status and access.

## Design boundaries

- Follow the [current page](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/gateway/Deployments.tsx) and [pane rule](../../../spec.md). The pane exists only for a selection. At narrow widths, closing the detail returns to the list. Preserve URL selection and cursor paging in production. The sample fits one page.
- The [administration view](../../../../../../architecture/wyrd-design.md#L1412) supplies configuration, credential state and fallback rules. Opening a row uses that page. Display only credential names and state. Roles, Secrets and Controls own changes. Open still requires a covering invoke grant. Admitting calls conveys no uptime guarantee. The ordered list describes configuration, never an observed attempt sequence.
- C uses configuration alone. The approved design keeps usage in Overview and removes the extra deployment usage read from the [read design](../../product-reads.md#gateway). B and its unavailable state remain comparison artifacts only.
- The offline study uses eight fictional deployments. Overview and Controls open the adjacent studies. Other destination links explain their target without performing actions. The current Observe link scopes to Gateway service traces. No deployment editor or provider health check is implied.
