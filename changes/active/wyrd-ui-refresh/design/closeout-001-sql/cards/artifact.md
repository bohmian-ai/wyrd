# Artifact detail

Route: /t/:tenant/cards/detail?kind=Artifact&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending.

## Agreed page and reads

Artifact uses the generic Overview/Files/YAML route, not Model/Data's subject
panels. Overview shows header, registry metadata and Relationships. Its full
stored declaration is available in YAML. No telemetry, chart, result query or
external artifact-URI inspection runs. Approved by the maintainer ("Agree"): keep this read scope; no new panels.

```ts
{ op: 'cards.get_by_ref', card_ref: exactArtifactRef }
{
  op: 'cards.related', card_ref: exactArtifactRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

One exact Card supplies header, metadata, YAML and outbound references. One
inbound Relationships page returns 50 readable Cards with the existing opaque
cursor. No automatic page crawl, nested referrers or per-related-Card read.
Agreed Overview budget: two UI operations/two waves. Missing/unreadable root
stops dependent reads. Existing registry permissions and SQL owners apply;
these UI counts do not replace their internal statement budgets.

Files selection uses the exact Card plus the existing operation:

```ts
{ op: 'cards.list_artifacts', card_ref: exactArtifactRef }
```

The returned registered manifest is not a scan of arbitrary spec.artifact_uris
or external_uri. File content/download uses the existing authorized owner only
when selected, never all contents on page load. No new external fetch workflow.
YAML requires only the exact Card. Shared highest-SemVer version chooser loads
one 50-row page on demand; Artifact has no Versions tab today and this contract
does not add one. Common authenticated SvelteKit loads and real-link hover
preloading apply. No Bifrost queries or new endpoint/table/helper.

## Verification and evidence

Reuse owner registry/File/relationship tests. Caller coverage protects exact
identity, selected-tab reads, missing/denied gating, relationship cursors and
fixed counts at 1/50 returned rows. Shared version/preload behavior is tested
at its owner. Implementation and runtime verification are pending; no SQL or
EXPLAIN was executed during this inspection.

Sources: architecture/wyrd-design.md Artifact; cards/detail/+page.server.ts
and +page.svelte generic branches; cards-host.ts CARD_TABS; CardFacts.svelte;
packages/ui/src/lib/cards.ts shared Card, relationships and artifact loaders.
UI paths are under crates/wyrd/wyrd-server/wyrd-ui.
