# Platform → Workspaces → Resources

Approved layout C. [Interactive study](index.html) · [Offline fixtures and interaction](study.js) · [Styles](study.css) · [Approved delivery design §4](../usage/delivery-plan.md)

**Approved layout.** A platform administrator selects Northstar, sees 5 GiB accepted this month, selects monthly ingress and enters **8 GiB total**. The preview shows 3 GiB of headroom after propagation at current usage. Apply once. Counters, storage, pricing and plan stay unchanged. The override persists until removed. Opening an editor in production should start from the current value. For comparison the screenshots start after entering 8.

## Existing behavior and proposed presentation

[Resource semantics](../../../../../../architecture/wyrd-design.md#L1476) distinguish accepted logical ingress per UTC period and current standalone object capacity. [Platform routes](../../../../../../crates/wyrd/wyrd-server/src/components/tenant_policy/routes.rs#L181) require a platform session and tenants:read or tenants:write. The existing operator read returns operator rules. A combined view of usage, plan provenance and limiting tenant rules requires the approved platform projection. Never impersonate the tenant or expose files and evidence. Navigation is illustrative and confined to platform administration.

- [Workspace still blocks](blocked.png). Evaluate both policies. For two monthly reject rules the lower threshold binds. An 8 GiB platform limit cannot override a 5 GiB workspace budget. Show both numbers before saving. Preserve workspace autonomy. Evaluate other periods and actions independently through the server policy owner.
- [Storage](storage.png) uses current measured bytes and has no monthly reset. [Self-hosted](oss.png) uses a configured platform rule without plan or upgrade controls. Stale withholds headroom and never treats missing usage as zero.
- [Saved](saved.png) acknowledges policy persistence separately from [replica refresh](../../../../../../architecture/wyrd-design.md#L1541). Keep unrelated rules including retention intact on the revision-checked replacement. Conflict reloads the new policy and requires another review. [Removal](remove.png) previews the restored default and warns if future writes will be blocked. Existing content stays intact.
- The demo models manual increases and removal with independent synthetic fixtures. Its arithmetic illustrates the two matched reject rules only. Production uses authoritative server results and preserves operator restrictions separately from increases across plan changes. Cover both resources, tenant denial, stale and concurrent writes, budget precedence and unchanged counters in delivery step 2.

## Vendor evidence

| Public workflow | Application |
| --- | --- |
| [Datadog log indexes](https://docs.datadoghq.com/logs/log_configuration/indexes/) use a daily quota for each index. | State exactly which resource and period the limit controls. |
| [Grafana Cloud usage limits](https://grafana.com/docs/grafana-cloud/platform/pricing-and-usage/usage-limits/) distinguishes certain adjustable service limits from billed usage. | Show the operational impact separately from price changes. |
| [GitHub budgets](https://docs.github.com/en/billing/how-tos/set-up-budgets) explain overlapping budgets that can independently stop usage. | Identify the remaining blocker even after raising a limit. |
| [Sentry admin guide](https://docs.sentry.io/pdfs/Admin-quick-reference-guide.pdf#page=2) describes reserving event volume for specific projects. | Keep the receiving workspace and resource visible. Wyrd grants no pooled reservation here. |

These are public quota-management patterns. The vendors' internal support consoles are outside the comparison.
