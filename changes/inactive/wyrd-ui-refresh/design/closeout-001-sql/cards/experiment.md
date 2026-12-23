# Experiment detail

Route: /t/:tenant/cards/detail?kind=Experiment&name=...&version=...&uid=...
Status: deferred by the maintainer; excluded from the current closeout SQL
review. Work is expected in verdict-response-mapping. The local worktree and
change/verdict-response-mapping branch were confirmed present; ownership/content
was not audited by this inspection. No Experiment-specific implementation or
query approval is established here.

The inspection below is evidence only, not a closeout implementation contract.
No production changes or new runtime verification.

## Existing page and sources

Experiment currently uses the generic exact-Card detail route, not a dedicated
run-comparison page. Its live Overview displays Card header, metadata and
relationships. Files and YAML are selected tabs. ExperimentSpec contains target
refs, run refs, summary metrics, best run, artifact refs and details, but there
is no Experiment-specific live run list, metric chart or Bifrost read in these
route branches. Do not describe those schema fields as implemented panels.
The full declaration is available through YAML.

| View | Current source | Recommendation |
|---|---|---|
| Header/metadata | Shared exact cards.get_by_ref | Keep |
| Referenced Cards | Returned outbound_refs | Keep; no separate read |
| Cards referencing the Experiment | One inbound cards.related page | Keep 50-row standard cursor pages |
| Version chooser | Shared Card-header list owner | Apply agreed semantic-version-descending pagination on open |
| Files tab | cards.list_artifacts for the exact Experiment | Keep selected-tab read through Card/File owner |
| YAML tab | Already-returned exact Card | Reuse; no second read |

## Overview reads

```ts
{ op: 'cards.get_by_ref', card_ref: exactExperimentRef }
```

```ts
{
  op: 'cards.related',
  card_ref: exactExperimentRef,
  direction: 'inbound',
  cursor: inboundCursor ?? null
}
```

Use existing readCard/loadCardFacts/loadRelationshipList owners. A missing or
unreadable exact root stops dependent reads. Returned outbound references need
no get per target. Preserve exact versions and existing missing/denied states.

These are PostgreSQL registry operations: existing exact Card resolution and
lookup.rs::related_statement. The latter resolves an exact readable root,
walks the indexed incoming relationship range, joins readable live Cards and
applies the existing keyset cursor before LIMIT 51, returning at most 50.
No replacement SQL, new table or endpoint is proposed for this already-bounded
path. Related kind/name/version/UID ordering remains unchanged; it is not the
SemVer order of the version chooser.

## Version, files and YAML reads

Use the [agreed shared version list](service.md#agreed-existing-list-api-extension)
with kind Experiment, exact family name, order version_desc,
include_prerelease true, limit 50 and the opaque cursor. Preserve registration
order for the separate Cards overview. No Experiment Versions tab or comparison
workflow is invented as part of fixing the shared chooser.

```ts
{ op: 'cards.list_artifacts', card_ref: exactExperimentRef }
```

Run the file-manifest read only for Files. Retain existing File/download paths
and permissions; do not query Bifrost for declared Card files or eagerly fetch
file contents. YAML renders the exact Card already read by the selected route.
Do not load Overview relationships while the selected tab is Files/YAML.

## Chart justification

There is no chart in the implemented Experiment page. Keep none by default in
this SQL remediation. Summary metrics are declared values, not automatically a
time series. Run comparisons or learning curves would require an explicit
page purpose, recorded measurement sources and a separately approved query;
do not fabricate them from run refs or add per-run fetches to this page.
This retains existing behavior rather than claiming full experiment exploration
has been implemented. Experiment's schema role is grouping/comparison context;
that does not authorize building a new comparison surface during read cleanup.

## SvelteKit, budgets and verification

Follow [shared loading/preloading](../README.md#sveltekit-loading-and-hover-preloading):
exact Card/relationship/page navigation links can preload the hovered destination;
no per-target loads on render. Keep URL state, exact identity, selected-tab reads
and existing server authentication. A slow version chooser does not block the
Card content. Reset dependent cursors when the exact version changes.

Overview costs two UI operations in two waves: exact Card, then one inbound
page. No Bifrost or per-run/related-Card reads. Chooser open adds one list page;
Files adds its one selected manifest operation; YAML reuses the exact Card.
Registry internal SQL/auth/commit behavior is measured at its owner, not equated
to the UI-operation count. No statement count grows with run_refs or related
rows. Reuse existing registry/related tests and Card-detail integration owners;
caller checks cover exact Experiment routing, 1/50 related-row budgets, cursors,
selected tabs, permissions and hover reuse. No new harness or benchmark.

Sources: cards/detail/+page.server.ts generic non-Prompt branch and +page.svelte;
CardFacts.svelte; cards.ts readCard/loadRelationshipList/loadArtifactTable;
wyrd-spec/src/card/experiment.rs; architecture/wyrd-design.md Experiment and
Related Cards sections. UI paths are relative to crates/wyrd/wyrd-server/wyrd-ui.
