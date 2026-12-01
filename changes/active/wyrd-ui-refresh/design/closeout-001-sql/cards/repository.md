# Repository detail

Primary live route: /t/:tenant/repositories/:name?version=...
Status: page read contract agreed; implementation and verification pending.

## Existing page and reads

This is a dedicated Repository policy page, distinct from the generic
/cards/detail?kind=Repository route and from individual PR detail. It shows
exact policy bindings, selected-policy state, GitHub access/readiness,
YAML/projected TOML, and the latest 25 execution rows across Repository versions
over 30 days. Execution rows link to exact executions and PR review sets.

Current loadRepositoryPolicy reads exact cards.get_by_ref, then eagerly calls
listVersions (the rejected multi-page version crawl) and readConnection.
The host waits for policy before reading one RecordTable executions population,
then uses one batched cards.lookup via verifierLabels for listed Verifier UIDs.
No per-execution detail read. The activity table directs sorting/filtering/
paging to Verify rather than offering an expanding local list.

## Agreed activity decision

Approved by the maintainer ("Agree"): keep the existing latest-25 execution preview and View all in Verify link.
The preview answers which exact Verifiers recently ran for this Repository;
PR detail separately owns generations/members and their retained results.
Do not change this preview to a PR list or invent aggregate Repository charts.

Reuse the approved shared Verify execution source and list owner, not a second
lifecycle/result reducer. Apply the same 30d resolved time range and predicates:

```ts
[
  { column: 'subject_kind', value: 'Repository' },
  { column: 'subject_name', value: repositoryCardName }
]
```

Display recorded_at, pull_request, head, verifier_card_uid, policy, status,
verdict. Order newest recorded_at first with execution_id tie-breaking through
the existing shared owner. Limit the preview to 25; full pagination belongs to
Verify under the same filters/range. PR columns use the approved optional flat
PR-metadata join defined in ../verify/overview.md, on execution_id AND
verifier_card_uid; execution lifecycle remains independently owned.
Use one bounded cards.lookup for displayed Verifier labels, never one Card get
per row. Preserve independently denied/unavailable definitions and do not make
execution visibility depend on Verifier definition visibility. No full output,
report, invocation or publication read. Activity failure leaves policy readable.

The activity preview is approved. Policy/access simplification below is also approved. Apply already-approved shared lazy
SemVer pagination without an eager family crawl; do not infer a complete family
count from a page. Selection/readiness must remain server-owned, distinct from
merely viewing a version. No production changes or new SQL/EXPLAIN proof.

Sources inspected: repositories/[name]/+page.server.ts and +page.svelte;
repositories/github/[repositoryId]/+page.server.ts; packages/ui/src/lib/
repositories.ts loadRepositoryPolicy; RepositoryPolicy.svelte;
src/lib/repositories-host.ts activityWhere/ACTIVITY_LAST; architecture/
wyrd-design.md Repository and Repository selection. UI paths are under
crates/wyrd/wyrd-server/wyrd-ui.

## Agreed policy/access simplification

Approved by the maintainer ("Agree"): use the exact cards.get_by_ref response for policy bindings, YAML/TOML,
provider identity and status.repository (full_name, selected, selected_version,
selected_bindings). These fields are already the server-owned Repository
projection. Do not look up each referenced Verifier to display frozen bindings.

Remove github.get_connection from this retained-data page. It currently adds
installation_id and distinguishes why full_name is absent; connection inventory
requires separate GitHub-configuration permission that Repository readers may
lack. It does not establish Repository authority or change retained visibility.

When full_name is present, show the existing server-projected access state.
Otherwise say repository access is unavailable, without guessing disconnected,
suspended or removed. Missing status fields must show unavailable, not invent
zero bindings/healthy state. Preserve selected-policy distinctions; viewing a
version does not select it. Keep Manage connection navigation, with its existing
destination authorization; detailed installation/disconnection diagnosis belongs
there. No connection data or remote GitHub request is needed on this page.

Apply the agreed shared SemVer cursor chooser on open, replacing the eager
version crawl. Do not show a total version count inferred from a page or load
family history just to obtain a registration timestamp.

Agreed whole-page budget: one exact Card, one Bifrost
activity statement and at most one batched cards.lookup for labels: three UI
operations/three waves, zero connection requests. Empty activity skips lookup.
Policy renders after the root; activity/labels have independent loading/error
states. One on-demand version page is additional. The shared execution query's
PR metadata join is within that activity statement, not another per-row read.
Existing owner authorization/internal SQL counts remain separately captured.

Verify existing selected/unselected/empty-binding states, absent access/status,
Repository read without GitHub configuration grants, YAML/TOML reuse, root-denied
gating, activity failure isolation and constant counts at 1/25 activity rows.
No new endpoint, status field, per-row request or test harness is proposed.

Connection ownership clarification (approved by the maintainer, "Agree"): GitHub App installation/repository access
continues to be configured at /t/:tenant/settings/integrations/github, reached
by Manage connection. The server GitHub integration continues receiving and
validating webhooks, resolving installation/repository identity and selected
Repository policy, then submitting ordinary queued verification work. Removing
a detail-page github.get_connection read does not remove connection storage,
configuration, webhook handling or admission. Verification runs independently
of PR metadata/UI loading; PRs are one trigger source.
