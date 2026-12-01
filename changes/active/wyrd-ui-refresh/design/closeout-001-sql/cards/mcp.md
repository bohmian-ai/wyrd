# Mcp detail

Route: /t/:tenant/cards/detail?kind=Mcp&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending.

## Page purpose and existing behavior

Inspect an exact MCP server registration and navigate to referencing Cards.
The current route uses the generic Card facts/relationships branch, with no
Mcp-specific telemetry/chart/result read or remote tool enumeration. The
architecture owns server_name, transport, scopes, details and description;
the MCP server enumerates its own tools at runtime. Tool discovery is not a
registry detail-page read and tools are not shadow Cards.

## Agreed reads

```ts
{ op: 'cards.get_by_ref', card_ref: exactMcpRef }
{
  op: 'cards.related', card_ref: exactMcpRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

Approved by the maintainer ("Agree"). Reuse the shared exact Card for header, existing declared facts, metadata,
YAML and outbound references. Read one inbound Relationships page, 50 rows
using the existing opaque cursor; never auto-crawl or hydrate related Cards.
No custom frontend SQL, new API, Bifrost read, health probe or MCP connection.

Agreed Overview budget: two UI operations/two dependent waves. A missing or
unreadable exact Card stops related reads. Registry permissions and SQL remain
at existing owners; UI operation counts are not internal statement counts.

The shared highest-SemVer chooser reads one 50-row cursor page on demand.
Mcp has no Versions tab today; this contract does not add one; YAML reuses the exact Card. Files, when selected through the existing
generic Files tab, use one cards.list_artifacts operation and selected content
open/download. No Overview manifest read for a file list it does not display.
Use existing authenticated SvelteKit loads, real navigation links and approved
hover preload reuse. No automatic remote tool discovery or new charts.

## Implementation verification

Existing owner tests protect registry/File/relationship mechanics. Mcp caller
coverage protects the selected-tab read set, exact identity, missing/denied
root gating, fixed read count at 1/50 relationship rows and cursor navigation.
Shared SemVer and hover mechanics are tested once at their owners. No new
harness or benchmark. No new SQL execution or physical-plan proof occurred in
this design inspection.

Sources: cards/detail/+page.server.ts generic fallback and selected-tab branches;
+page.svelte generic CardFacts/RelationshipList rendering; packages/ui/src/lib/
cards.ts readCard/loadCardFacts/loadRelationshipList/loadArtifactTable; owning
architecture/wyrd-design.md Mcp section. UI paths are under
crates/wyrd/wyrd-server/wyrd-ui.
