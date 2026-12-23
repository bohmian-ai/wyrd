# Gateway Controls · Budget editor

[Interactive mock](index.html) · B scope, spending, [C](c.png) · [Dark](dark.png) · [Narrow](narrow.png) · [CSS](study.css) · [Interaction](study.js)

**C · Identity-first editor approved.** The opening example is a filled draft for support-agent-prod with USD 1,000 per UTC month across all deployments. Reject is an explicit choice in this scenario. New blank budgets retain the [Report only](report.png) default. Choose [Model](model.png) to see the effect of a narrower target. Apply to draft returns to the existing Budgets section, where Save budgets commits that section. All interactions here affect local sample data only.

## Evidence

- [Cloudflare](https://developers.cloudflare.com/ai-gateway/features/spend-limits/) can split spending by request metadata or authenticated user. Wyrd uses the effective authenticated principal.
- [Vercel](https://vercel.com/docs/ai-gateway/observability-and-spend/budgets) pairs explicit budget scope with reset periods and supports OIDC project attribution.
- [Portkey](https://portkey.ai/for/enterprise) documents provider and key limits. Wyrd budgets remain independent of which credential authenticates the same principal.
- [LiteLLM](https://docs.litellm.ai/docs/proxy/fail_closed_budgets) exposes budget windows. Its [service accounts](https://docs.litellm.ai/docs/proxy/identities_and_budgets) use team keys without a user owner. Wyrd already has Service accounts.

These are behavioral precedents. The dialog layouts are Wyrd proposals.

## Rebuild boundaries

Keep existing [budget semantics](../../../../../../architecture/wyrd-design.md#L1438) and [principal matching](../../../../../../crates/wyrd/wyrd-server/src/components/gateway/ledger.rs#L841). A budget grants no invocation permission. Direct Service account calls share the account budget across credentials. A delegated call is matched to its effective subject. A role budget is pooled across its members. Currency comes from workspace pricing.

Workspace and Role map to their existing subjects. User and Service account both serialize as principal IDs. The existing [choice projection](../../../../../../crates/wyrd-spec/src/auth/tenant_principals.rs#L582) supplies only ID and label. Proposed change for the split picker: include the existing principal kind in the same authorized page and missing-ID batch, preserving assignability, paging and [read ceilings](../../product-reads.md#gateway). Never infer type from display text. Keep missing identities unresolved until available. Sample labels stand in for IDs here.

Expose existing budget target and exhaustion fields in the editor. Check [duplicates](duplicate.png) by subject ID, target and UTC period, including exact deployment/model pairs. The current editor checks only subject and period. Keep the existing section write, validation and discard boundaries. Scope changes must never grant access or mint a key.

Every chargeable matching attempt counts, including failed or fallback attempts. Reject blocks unpriced attempts within its scope even before exhaustion. Other eligible fallback candidates can still run. Report only leaves other applicable restrictions intact. Enforcement is approximate across replicas. Preserve the separate unknown-cost choice in Budgets.
