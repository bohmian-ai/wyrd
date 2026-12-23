# Gateway Pricing

[Interactive mock](index.html) · [Price editor](edit.png) · [Unpriced model](unknown.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Inline history approved.** Select the code-review deployment. Its reporting price changed on December 12. Budget enforcement still uses the October version. Open the price editor or select internal-chat to inspect a model with no rate. All dates, IDs, prices and mutations are local examples. Reload to reset.

Approved layout C. Start collapsed unless a model is linked. Open one history at a time. The screenshots show that selection. Keep the editor and retirement confirmation in dialogs.

## What the four gateways establish

- [Vercel](https://vercel.com/docs/ai-gateway/pricing) exposes model prices through its model list and dashboard. Put rates in the inventory.
- [Portkey](https://portkey.ai/models/calculator) separates input and output in its model comparison. Keep those units visible. A usage calculator is outside this study.
- [LiteLLM](https://docs.litellm.ai/docs/providers/strands_decider) supports deployment-specific pricing over its cost map. Keep deployment identity beside each model.
- [Cloudflare](https://developers.cloudflare.com/ai-gateway/configuration/custom-costs/) allows request-level custom costs. Wyrd already owns negotiated rates centrally. Keep tenant changes in Pricing.

The inline arrangement is a Wyrd design proposal. These products establish pricing conventions independently of row layout.

## Rebuild handoff

Follow [Gateway administration](../../../../../../architecture/wyrd-design.md#L1422), the [Pricing view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/gateway/Pricing.tsx) and the [read budget](../../product-reads.md#gateway). One page including optional selected history costs one HTTP request and one PostgreSQL metadata statement. Keep model and version pagination. No per-row reads or usage queries.

Preserve catalog source, revision, last attempt, refresh schedule and stale or unavailable notices. Label threshold prices as the lowest tier. Show unknown cost separately from an unbilled dimension and explicit zero. Show budget differences only when the server supplies an enforcement version. Preserve the deployment usage link. The study illustrates a current catalog and a single page.

Require gateway:write to change prices. Add one server-named version in the workspace currency with a UTC start date. Preserve decimal precision, conflicting date feedback and refused drafts. Removing an override retires all its versions and retains history. Earlier calls keep their original pricing. Saving a price never silently saves a budget policy.
