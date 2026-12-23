# Operator detail

Route: /t/:tenant/cards/detail?kind=Operator&name=...&version=...&uid=...
Status: generic page/read scope agreed; dedicated Operator runtime UX deferred.
Implementation and verification pending.

## Agreed visibility and purpose

The maintainer approved keeping Operators visible in the Card inventory and
kind filter, with the existing generic metadata, Relationships, Files and YAML
page. No dedicated navigation, dashboards, runtime controls or action-history
UI is added in this SQL closeout. Dedicated Operator UX remains a product design
gap; the generic page does not settle it or change execution behavior.

## Agreed generic reads

```ts
{ op: 'cards.get_by_ref', card_ref: exactOperatorRef }
{
  op: 'cards.related', card_ref: exactOperatorRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

The existing generic Card route shares the exact Card for header, metadata,
YAML and outbound references. One inbound Relationships page returns 50 readable
Cards using the existing opaque cursor. No auto-crawl, nested referrer specs,
per-related-Card hydration, Bifrost query or new custom frontend SQL/API.
Overview costs two UI operations/two waves; missing/unreadable root stops
related reads. Registry authorization and internal SQL budgets stay at their
existing owners; UI operations are not internal statement counts.

The Files tab uses cards.list_artifacts for the exact Operator only when
selected, then existing authorized content/download operations on explicit
selection. YAML reuses the Card. The shared SemVer-descending version chooser
loads 50-row cursor pages on demand; no new Versions tab. Apply the common
SvelteKit authenticated load/real-link hover-preload policy.

## Verification and evidence

Source: previously inspected generic cards/detail/+page.server.ts fallback and
selected tabs, +page.svelte metadata/relationships rendering, cards-host.ts
CARD_TABS and packages/ui/src/lib/cards.ts shared registry/File loaders, under
crates/wyrd/wyrd-server/wyrd-ui. No Operator-specific runtime behavior was audited
or changed here. Reuse shared owner tests; caller verification protects generic
selected-tab reads, exact identity, denied-root gating and fixed counts at 1/50
relationship rows. No runtime SQL/EXPLAIN proof, new harness or benchmark.
