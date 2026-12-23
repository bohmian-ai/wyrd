# Trigger detail

Route: /t/:tenant/cards/detail?kind=Trigger&name=...&version=...&uid=...
Status: generic page/read scope agreed; dedicated Trigger runtime UX deferred.
Implementation and verification pending.

## Existing page and purpose

Inspect an exact reusable Trigger declaration and navigate to Cards referencing
it. This is the generic Overview/Files/YAML route: metadata and Relationships
on Overview, full declaration in YAML. No Trigger-specific history/chart query
exists here. The owning architecture defines a closed activation (schedule,
group_end or pull_request); a Trigger runs only through a verification binding,
never simply because its Card was declared. Do not invent Trigger executions
or a Trigger-wide verdict to populate this definition page.

## Agreed generic reads

```ts
{ op: 'cards.get_by_ref', card_ref: exactTriggerRef }
{
  op: 'cards.related', card_ref: exactTriggerRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

Reuse the exact Card for header, existing metadata, YAML and outbound refs.
One inbound Relationships page returns 50 readable referencing Cards through
the existing opaque cursor. No auto-crawl, include_spec/include_inbound,
per-referrer hydration or execution/result lookup. This list represents stored
references; it does not enumerate inline activations or all active bindings.

Agreed Overview budget: two UI operations/two waves. Missing/unreadable root
stops related reads. Existing registry SQL/permissions remain authoritative;
UI operation counts do not replace internal statement budgets. No new table,
API, custom frontend SQL or Bifrost query.

The shared SemVer-descending chooser loads 50-row cursor pages only on demand.
No new Versions tab. YAML reuses the exact Card. The existing Files tab adds
cards.list_artifacts for this exact Card only when selected; content loads on
explicit open/download. Use authenticated SvelteKit loads and real internal
links with the agreed hover preload policy.

## Verification and evidence

Reuse registry/File/relationship owner tests. Caller checks protect the exact
identity, selected-tab read set, root denial/missing gating, relationship cursor
navigation and fixed counts at 1/50 returned rows. Shared SemVer/preload behavior
is tested once at its owner. No new harness, benchmark, SQL execution or EXPLAIN
proof in this inspection; implementation and verification remain pending.

Sources: architecture/wyrd-design.md Trigger; cards/detail/+page.server.ts
generic fallback/selected tabs and +page.svelte CardFacts/RelationshipList;
packages/ui/src/lib/cards.ts shared loaders; src/lib/cards-host.ts CARD_TABS.
UI paths are under crates/wyrd/wyrd-server/wyrd-ui.

## Agreed visibility and scope

The maintainer explicitly approved retaining Trigger in the Card inventory and
kind filter and keeping its generic metadata, Relationships, Files and YAML
page. Add no dedicated navigation, dashboard or runtime controls in this SQL
closeout. Dedicated schedule/binding/activation UX is deferred, not declared
complete by this generic read contract. The shared lazy SemVer chooser remains
in scope. Trigger runtime behavior and execution semantics are unchanged.
