# Agent detail

Route: /t/:tenant/cards/detail?kind=Agent&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending.
No production changes or new runtime evidence from this inspection.

## What the user sees

An exact Agent version, its referenced Prompt definitions, metadata/relationships,
Files and YAML tabs. Its version chooser uses the shared Card-header owner.
There is no Agent Charts tab, runtime chart or verification-result aggregate
in the current page. Do not add Service starters or model-usage charts here
without a separate user requirement.

## Agreed reads

| View | Existing read | Recommendation |
|---|---|---|
| Header, Agent facts, declaration and YAML | One shared cards.get_by_ref | Keep; reuse readCard context sharing |
| Referenced Prompt content | One outbound cards.related, kind Prompt, include_spec true | Keep; one bounded page already supplies every displayed definition |
| References | Agent Card's outbound_refs | Keep; no extra read |
| Referenced by | One inbound cards.related page | Keep; no per-related-Card fetch |
| Version chooser | Existing shared listVersions currently crawls up to 500 | Apply the already-agreed shared version_desc cursor paging on chooser open |
| Files tab | Existing cards.list_artifacts for exact Card | Keep on selected tab; file listing owner/permission remains authoritative |

Approved by the maintainer ("Agree"): retain the three bounded Overview reads,
selected Files/YAML behavior and no automatic Agent charts; apply the already-
agreed shared SemVer chooser pagination and hover policy.

Overview's three operations:

```ts
{ op: 'cards.get_by_ref', card_ref: exactAgentRef }
```

```ts
{
  op: 'cards.related',
  card_ref: exactAgentRef,
  direction: 'outbound',
  kinds: ['Prompt'],
  include_spec: true,
  cursor: promptCursor ?? null
}
```

```ts
{
  op: 'cards.related',
  card_ref: exactAgentRef,
  direction: 'inbound',
  cursor: inboundCursor ?? null
}
```

Prompt content (provider/model settings, system/messages or native body, response
format) requires the returned stored spec. Do not replace the bounded batch with
one get request per Prompt. A Prompt the viewer cannot read is omitted under
the existing related-Card contract. Keep exact Prompt references; never hydrate
latest versions by name. A refused/missing root stops dependent reads.

## SQL owner and current shape

These reads are PostgreSQL registry operations, not Bifrost SQL. Existing
cards.related uses wyrd-sql::queries::cards::lookup::related_statement: exact
readable root CTE, indexed card_relationships edge range and live/readable Card
join, ORDER BY the stored related kind/name/version/UID and LIMIT 51. Root and
related-row visibility are checked within that one statement. The outward
Prompt request adds a bound target-kind predicate; the inward request reads
source keys. Continue with the existing opaque cursor, 50 shown per page.

Keep that tested owner and its edge indexes; no new UI SQL or replacement
relationship query is proposed. Prompt specs are intentional payload in this
view. Full payloads are not required for the separate inbound labels, but any
shared lookup projection optimization must preserve all other callers and the
Service-description contract, rather than invent a page-only query owner.

The shared version query/precedence column/API change is defined once in
[Service version navigation](service.md#agreed-existing-list-api-extension).
For Agent use kind Agent and the exact family name, order version_desc,
include_prerelease true, limit 50 and the existing new-mode opaque cursor.
No Agent Versions tab is added merely to change the chooser read.

Files selection uses:

```ts
{ op: 'cards.list_artifacts', card_ref: exactAgentRef }
```

YAML uses the already-returned exact Card. Do not run Prompt/relationship panels
on Files/YAML just because those panels exist on Overview. Downloads use the
existing File/Card paths and authorization; never query Bifrost for Card files.

## State, pagination and loading

Use the existing related/inbound URL fields independently, preserving the exact
Agent ref. Prompt continuation reloads only the requested bounded page, without
walking earlier pages; inbound continuation preserves Prompt cursor state.
Version changes reset dependent cursors. Use the existing host URL builder
rather than a new navigation grammar.

Apply the [shared hover-loading contract](../README.md#sveltekit-loading-and-hover-preloading):
real exact-Card/Prompt/page links preload that destination; no eager per-row
fetches on list render. Keep credential/transport work in authenticated server
loads and independent section states. A slow versions chooser does not hold up
the Agent or its Prompt content. Respect existing denied/empty/error states.

## Budget and verification

Overview: one exact Card operation, then two independent related-page operations,
three UI reads in two waves; no Bifrost query or per-Prompt read. The Card is
shared across facts/header/relationships, not re-read for each component.
Opening the chooser adds one version list page. Files/YAML load only their own
selected-tab dependencies. Underlying registry auth/metadata/SQL is captured at
its server owner; three UI operations are not a claim of three total statements.

Use existing readCard/related owner tests for shared mechanics. Agent caller
checks protect its exact Prompt content, selected-tab reads, cursors, missing/
unreadable Prompt behavior, and fixed operation count at 1/50 Prompts. Reuse
existing native/browser integration owners; no new harness or benchmark.

Sources: cards/detail/+page.server.ts Agent branch, +page.svelte data.prompts;
packages/ui/src/lib/cards.ts::loadAgentPrompts, readCard, loadRelationshipList;
registry lookup.rs::related_statement and owning Related Cards architecture.
All UI paths are under crates/wyrd/wyrd-server/wyrd-ui; the SQL owner is under
crates/wyrd/wyrd-sql. This proposal mostly retains existing correct reads; it is
not a claim that every page requires a new SQL rewrite.
