# Data detail

Route: /t/:tenant/cards/detail?kind=Data&name=...&version=...&uid=...
Status: page read contract agreed; implementation and verification pending. No production changes
or new runtime/physical-plan proof from this inspection.

## Live functionality and current reads

The page displays declared schema/column types, splits/target columns/SQL,
declared stats and artifact names, metadata/relationships and version/YAML tabs.
It additionally annotates schema columns with drift judgments and renders
feature-score plots from Verifiers referencing this Data Card.

| View | Source/read |
|---|---|
| Schema, declared stats, splits, SQL, metadata/YAML | One shared exact Data Card |
| Artifact names in metadata | One existing cards.list_artifacts manifest read |
| Outbound references | Already-returned refs |
| Generic inbound relationships | One cards.related page |
| Drift annotations/plots | baselineReaders crawls every inbound Verifier page, then readDrift queries one batch per 50 UIDs |
| Open in Query | Reuses the first drift batch's SQL/params, not declared Data SQL or a dataset preview |
| Version chooser/table | Shared Card owner, subject to the agreed server-SemVer paging change |

Current baselineReaders follows cursors until exhaustion before rendering; the
number of Card and Bifrost reads therefore grows with referencing Verifier
count. readDrift additionally filters result/output JSON with a drift substring
and returns only 30 output rows after batching/merging. The shared query does not
prove accepted-result selection or exact baseline role merely from an incoming
Verifier reference. This is inspected behavior, not the approved Data contract.

## Data is a baseline, not automatically the judged subject

A Verifier can use this exact Data version as a drift baseline while judging
observed Model/Service behavior. Those verification results may have the Model
as subject_card_uid, not the Data UID. Do not clone Model's Verify link with
subject_card_uid=Data and claim it finds all baseline-related executions.
Do not treat an incoming Verifier reference as proof that every result/check
of that Verifier is a judgment on this Data or even a baseline-only reference.

## Agreed declaration and ordinary relationships

Approved by the maintainer ("Agree"): keep declared schema/types/stats and
artifacts. Remove inline drift judgments/plots and the all-Verifier crawl and
result/output reads that populate them. Do not introduce a dedicated Verifier
list. Referencing Verifiers appear in the existing paginated Relationships
section alongside other referencing Cards, with normal links to their exact
Card definitions. The Verifier definition already provides Results in Verify
navigation; Data needs no custom result query or Verifier-specific related read.

The user journey is Data declaration → referencing Verifier → Verify/results.
A Data baseline is not automatically the judged subject, so do not add a
subject_card_uid=Data result link claiming to cover baseline usage. No synthetic
Data-wide verdict, drift-only filter or per-Verifier execution hydration.

Remove the automatic drift Open in Query action with its removed source query.
Do not execute spec.sql or invent a dataset preview as part of this cleanup.

## Agreed retained read set

Approved by the maintainer ("Agree"): retain these existing operations, matching Model's registry/file read pattern:

```ts
{ op: 'cards.get_by_ref', card_ref: exactDataRef }
{ op: 'cards.list_artifacts', card_ref: exactDataRef }
{
  op: 'cards.related', card_ref: exactDataRef,
  direction: 'inbound', cursor: inboundCursor ?? null
}
```

Share the exact Card across header/schema/stats/metadata/YAML. The manifest
supplies artifact names already displayed on Overview; contents load only on
selected open/download. Outbound references reuse the Card. Inbound relationships
show 50 rows with the existing opaque cursor; no automatic cursor crawl, specs,
nested referrers or per-related-Card get. No separate kinds-filtered Verifier
request. Existing registry/File/relationship owners retain permissions and
identity checks; no frontend SQL replacement or new API.

Version chooser/Versions table reuse the approved shared cards.list
version_desc with kind Data, exact family, include_prerelease true, limit 50
and opaque cursor. No eager 500-row crawl. YAML uses the exact returned Card.
Missing/unreadable root stops dependencies. Preserve existing permissions,
selected-tab boundaries and the common SvelteKit loading/hover policy.

Agreed Overview budget: three UI operations/two waves: shared exact Data,
then manifest and one inbound related page concurrently. No Bifrost reads.
Version choices add one page on demand; YAML reuses the Card. Internal SQL
statement budgets belong to the existing registry/File owners and must not be
confused with UI operation counts. Implementation and verification remain pending.

Use existing related/registry/File owners and Data caller integration tests for
schema/artifacts, exact references, relationship pagination without auto-crawl,
missing/denied states, fixed budgets at 1/50 related rows and
hover reuse. No raw-baseline scan, new table/API, benchmark or harness.

Sources inspected: subject-host.ts baselineReaders/loadSubjectSections;
overview.ts driftQuery/readDrift; SubjectOverview.svelte Data branch;
cards/detail/+page.server.ts Data branch and +page.svelte openInQuery/metadata.
UI paths are under crates/wyrd/wyrd-server/wyrd-ui. Removing Data's result reader
would remove the remaining inspected production caller of the duplicate drift
helper after Model changes; confirm all callers before deleting shared code.
