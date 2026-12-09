# Prompt detail

Route: /t/:tenant/cards/detail?kind=Prompt&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending.
All decisions below were agreed individually. No production code changed during
design and no new runtime proof is claimed.

## Purpose and views

Inspect an exact Prompt definition and its variables, find Agents using it,
follow other Card relationships, inspect Files/YAML, and explicitly compare
two exact versions. No runtime charts or Bifrost data queries belong to this
page's current functionality.

## Overview reads

### One shared exact Prompt

```ts
{ op: 'cards.get_by_ref', card_ref: exactPromptRef }
```

Reuse existing readCard/readPrompt sharing within the load context for header,
messages or native body, variables, metadata, outbound refs and YAML. Variables
are server-derived status values, not re-extracted by another service/read.
Missing/unreadable exact root stops dependent reads; never substitute latest.
No fetch per message/variable or a new memo/cache owner.

### Used by: Agents only

```ts
{
  op: 'cards.related', card_ref: exactPromptRef,
  direction: 'inbound', kinds: ['Agent'],
  cursor: usedByCursor ?? null
}
```

Show exact Agent name/version/link. Remove Route and Service columns; omit
include_spec and include_inbound. No per-Agent/Service gets or second-hop
relationship expansion. Retain the standard 50-row opaque cursor and readable
root/related grants. Follow a specific Agent link for deeper inspection.

### Other relationships

```ts
{
  op: 'cards.related', card_ref: exactPromptRef,
  direction: 'inbound',
  kinds: CARD_KINDS.filter((kind) => kind !== 'Agent'),
  cursor: inboundCursor ?? null
}
```

Approved by the maintainer: keep non-Agent inbound Cards here so Used by does
not duplicate the generic Relationships panel. CARD_KINDS is the existing
canonical kind list. Outbound References reuse the Prompt Card's returned refs
without another query. Used by and other inbound collections have independent
cursors. Do not request specs/nested inbound refs for these labels.

Reuse the server's existing kinds filter. Extend the existing RelationshipList
loader input with optional inbound-kind selection, leaving other callers'
default unchanged; do not add a relationship endpoint or parallel helper.

## SQL responsibility

These are PostgreSQL registry operations, not Bifrost queries. Keep the exact
Card owner and wyrd-sql::queries::cards::lookup::related_statement: visible exact
root, indexed incoming edge range, readable live related Card join, existing
keyset order (kind, name, version, UID), LIMIT 51/show 50. Visibility applies
before pagination. Do not duplicate that SQL in the UI.

Removing include_inbound removes its nested referrer lookup. Omitting
include_spec reduces response data but the current low-level lookup still
materializes CardRow internally. Any summary-only storage optimization belongs
once at that owner using the agreed summary projection, preserving Service
descriptions and include_spec=true callers. Do not claim wire flags alone have
already eliminated internal JSON decoding.

## Explicit version comparison

Remove the automatic Overview Changed from note and its diff/version crawl.
Comparison stays on the existing Versions tab and starts only after the user
chooses another exact version. Initial Versions displays choices rather than
inferring a predecessor from a truncated page.

Use the [agreed shared version listing](service.md#agreed-existing-list-api-extension):

```ts
cards.list({
  kind: 'Prompt', name,
  order: 'version_desc', include_prerelease: true,
  limit: 50, cursor
})
```

Read 51/show 50 through the server; never load/sort 500 versions in the browser.
The current exact Prompt is already shared. Load only the selected counterpart:

```ts
{
  op: 'cards.get_by_ref',
  card_ref: { kind: 'Prompt', name, version: selectedOtherVersion }
}
```

If supplying a UID, use the counterpart's UID, not the current Prompt's UID.
Then reuse existing pure authored-field diffPrompts. No new predecessor endpoint,
workflow, Card write or automatic reads of every comparison target. The selected
version/compare/cursors live in existing URL state and survive Back/reload.

## Files and YAML

```ts
{ op: 'cards.list_artifacts', card_ref: exactPromptRef }
```

Read manifests only on Files. Contents/downloads use existing File/Card owners
and permissions; never Bifrost. YAML renders the exact returned Card. Do not
load Overview relationships or diff while Files/YAML is selected.

## SvelteKit and budgets

Follow the [shared hover contract](../README.md#sveltekit-loading-and-hover-preloading):
real links preload the hovered exact Card/page/selected comparison destination;
no eager target reads. Server loads own credentials. Independent section
loading/errors stay local. The version chooser loads on open and does not block
ordinary Prompt content. Version/filter changes reset relevant cursors.

Overview: three UI operations in two waves, shared exact Prompt then two distinct
related pages. No version list until chooser/Versions opens; no counterpart
until explicit comparison. Versions: exact current read, one choice page and
one counterpart only when selected; these are bounded operations, not per-row
reads. Files: exact Card plus one manifest read; YAML: exact Card only. Internal
registry auth/transaction/SQL counts remain owned and captured by those APIs.

Use existing shared-read/registry/related tests for dependency behavior. Prompt
caller checks cover exact content/variables, disjoint inbound kinds, removed
nested expansion and automatic diff, explicit comparison, 1/50-row budgets,
permissions, independent cursors and hover reuse. No new harness or benchmark.

Sources inspected: cards/detail/+page.server.ts/+page.svelte Prompt branches;
cards.ts readPrompt/loadPromptMessages/loadPromptVariables/loadUsedBy/
loadVersionDiff; UsedBy.svelte; lookup.rs related_statement. Implementation
changes use these existing owners and update catalog/SDK contracts where needed.
