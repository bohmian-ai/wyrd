# Verifier Card detail

Route: /t/:tenant/cards/detail?kind=Verifier&name=...&version=...&uid=...
Status: page read/display contract agreed; implementation and verification pending.
This is definition/binding inspection, not Verify execution detail.
No production code changed or new runtime proof claimed.

## Existing functionality and reads

| View | Current source/read | Recommendation |
|---|---|---|
| Definition graph, requirements, description | Shared exact cards.get_by_ref and definitionGraph(spec) | Keep; render declaration, no per-node read |
| Metadata/YAML | Same exact Card | Reuse |
| Runs on | One inbound cards.related filtered Agent/Service, include_spec true | Keep if the declared subject/when fields are retained |
| Other relationships | Returned outbound refs and another inbound related page | Exclude duplicate Agent/Service entries from the latter |
| Results in Verify | Link filtering verifier_card_uid | Keep navigation; no eager execution/result query |
| Version chooser/newer-version note | Shared listVersions currently crawls up to 500 versions | Apply agreed lazy SemVer pages; do not retain eager crawl solely for the note |
| Files tab | cards.list_artifacts for exact Verifier | Keep on selected tab |

There is no runtime chart on this Card page. Definition graph nodes describe
what the Verifier declares; they are not execution states. Keep no automatic
charts here; use the execution/result destination for recorded outcomes.

## Agreed bounded read set

Approved by the maintainer ("Agree"): keep shared exact definition, one Runs on
owner-spec page and disjoint other relationships; retain Results in Verify,
no runtime charts/result reads; apply shared lazy version paging and remove
the eager newer-version banner.

```ts
{ op: 'cards.get_by_ref', card_ref: exactVerifierRef }
```

Reuse readCard/readVerifier/loadVerifierDefinition so header, graph and facts
share this one request. Invalid/missing/unreadable exact reference stops dependent
reads; never replace the version a binding pins with latest. Definition graph
building is existing presentation logic, not verifier execution in the browser.

```ts
{
  op: 'cards.related', card_ref: exactVerifierRef,
  direction: 'inbound', kinds: ['Agent', 'Service'],
  include_spec: true, cursor: runsOnCursor ?? null
}
```

Runs on needs the returned owner spec to show declared verified_by bindings,
including component alias and runs_on trigger. This is configuration evidence,
not a claim that the owner ran recently. Keep one bounded page (50 owners) and
no per-owner Card get or include_inbound expansion. Existing bindingsOf reads
only declarations matching the exact Verifier name/version; don't recompute
admission or invent a combined status. A referrer without such a declaration
retains the existing references-without-binding display.

```ts
{
  op: 'cards.related', card_ref: exactVerifierRef,
  direction: 'inbound',
  kinds: CARD_KINDS.filter((kind) => !['Agent', 'Service'].includes(kind)),
  cursor: inboundCursor ?? null
}
```

Other inbound kinds remain discoverable without repeating Runs on owners.
Outbound refs are already in the Verifier Card. Reuse the same optional inbound-
kind selection proposed/approved for Prompt Relationships and existing related
API filter, not another loader/endpoint. Current generic relationships are not
filtered this way yet; the display change is approved but not yet implemented.

## PostgreSQL owners and pagination

All three are existing registry operations. Keep cards.get_by_ref and
wyrd-sql::queries::cards::lookup::related_statement with its indexed edge range,
root/related visibility before LIMIT and standard opaque 50-row pages. The
owner spec is necessary for Runs on's declared fields; it is not needed for
Other relationships. Do not copy relationship SQL into frontend components.
No Bifrost query or invocation-history fetch is needed for Card inspection.

## Versions, results, files and YAML

Use the [shared version_desc paging contract](service.md#agreed-existing-list-api-extension)
with kind Verifier and exact family name. Load the chooser only on open. Remove the eager newer-version banner rather than querying version history
on every definition view; the chooser still exposes highest versions first.
The banner removal is included in the approved page contract.

Results in Verify remains an exact-verifier-UID filter in the existing URL state;
opening or hovering that link loads the destination under its own budget.
There is no time selection on this Card page today, so retain the destination's
time default rather than inventing an extra local data read/range control.

```ts
{ op: 'cards.list_artifacts', card_ref: exactVerifierRef }
```

Files loads its existing manifest/read owner on selection. YAML reuses the exact
Card. Keep only selected-tab dependencies; use real navigation links under the
[shared SvelteKit contract](../README.md#sveltekit-loading-and-hover-preloading).

## Agreed budget and required verification

Definition/Overview: one shared Card followed by two distinct related pages,
three UI operations/two waves; no Bifrost, per-node or per-owner reads. Chooser
adds one page on open. Files adds one selected manifest operation; YAML reuses
Card. Existing API auth/SQL is measured at its owner, not equated to UI calls.

Reuse existing definitionGraph/related tests; caller checks cover exact graph,
declared binding subjects/triggers, disjoint lists, permissions/cursors, absent
newer-banner crawl, 1/50 owner budgets and hover reuse. Runtime states belong to
execution pages. No new benchmark/harness. The contract is agreed; required verification remains pending.

Sources inspected: verifier.ts loadVerifierDefinition/loadRunsOn/bindingsOf;
components VerifierDefinition.svelte and RunsOn.svelte; cards/detail route
Verifier branch/newer-note/results link; shared cards.ts/readCard/related owners.
