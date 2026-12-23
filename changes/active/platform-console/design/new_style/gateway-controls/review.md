# Gateway Controls

[Interactive mock](index.html) · [Hybrid](c.png) · [Dark](dark.png) · [Narrow](narrow.png) · [CSS](study.css) · [Interaction](study.js)

**C · Hybrid approved.** Open [Budgets](c.png), [edit review-bot](edit.png), apply to the draft, then visit [Fallback](fallback.png). The unsaved marker stays with Budgets. Reorder two candidates and save only Fallback. Return to Budgets to discard the amount change. Try Limits and [Capture](capture.png). All changes are local fictional examples. Reset sample restores the original values.

[Cloudflare](https://developers.cloudflare.com/ai-gateway/features/routing/dynamic-routing/json-configuration/) composes routing and limit conditions. [Vercel](https://vercel.com/docs/ai-gateway/observability-and-spend/budgets) ties budgets to specific scopes and periods. [Portkey](https://portkey.ai/features/model-catalog) exposes workspace spending and rate limits. [LiteLLM](https://docs.litellm.ai/docs/proxy/fail_closed_budgets) distinguishes spend controls from request and token limits. These precedents inform the controls. The accordion is a Wyrd proposal.

## Boundaries for the rebuild

- Preserve [independent saves](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/gateway/Controls.tsx). No right inspector. Keep caller and deployment paging, role lookup, links to Pricing, Usage and Roles, permission states and server validation in the rebuild. The mock uses fixed options and exercises only local interactions.
- Limits apply to the workspace or a principal, across all deployments, one deployment or an exact model. Use requests per minute, tokens per minute and concurrent calls.
- Budgets show known spend, UTC reset, scope and exhaustion behavior. Show remaining amount and freshness where available. Keep unavailable enforcement distinct from zero. The original mock shows scope and exhaustion read-only. The [budget editor study](../budget-editor/review.md) supersedes that limitation by exposing both fields. New budgets default to all targets and report only. Unknown cost is saved alongside budgets. A rejecting budget still excludes covered unpriced candidates even when the workspace generally allows them. See [budget semantics](../../../../../../architecture/wyrd-design.md#L1438).
- Fallback scope may be global, an operation or an exact model. Preserve candidate order and reject duplicate scopes, repeated candidates and self-reference.
- [Capture policy](../../../../../../crates/wyrd-spec/src/gateway/policy.rs#L511) records call metadata in all modes. Disabled and Metadata retain no payload. See the [Capture study](../gateway-capture/review.md) for the proposed simplification. Payload requires at least one redacted field and reading content requires permission.
- Preserve the [read budget](../../product-reads.md#gateway). Opening a policy or editing a draft needs no extra analytics query. Percentage bars are derived from available amounts. The separate month-to-date count excludes unpriced calls from known spending.
