# CLOSE-001 SQL source of truth

This folder owns the per-page SQL design used when preparing and executing
closeout-001. Organizing these contracts under CLOSE-001 does not silently
change the previously agreed three-task implementation sequence.

Scope extension approved 2026-11-29: the shared OSS tenant usage, generic pricing,
budgets/limits, policy activation/enforcement and retention foundation is
explicitly in CLOSE-001. See [the versioned policy contract](../closeout-001-tenant-policy.md).
The later page tasks consume those typed server projections; this does not
create a fourth task. Approved enforcement mechanics live in that owning contract.

One section folder, one Markdown file per page. Read the page file before
changing its queries. Historical notes, branch drafts and current implementation
are evidence, not competing SQL contracts. No production code changed during
this organization.

## Sections

| Section | Page files | Status |
|---|---|---|
| [Observe](observe/README.md) | overview, traces, logs, metrics, dashboards | Distinct-Service count approved; other recorded decisions retained; implementation/native proof pending |
| [Verify](verify/README.md) | overview, execution, pr | Requirement filtering excluded; main Verify Repository facet and read ceilings approved in overview.md; implementation/verification pending |
| [Cards](cards/README.md) | overview and per-kind details | Agreed contracts; generic Trigger/Operator/Audit scope retained; Experiment deferred |
| [Home](home/README.md) | overview | Content, SQL, personal selection and budgets agreed; implementation/verification pending |
| [RUM](rum/README.md) | performance, sessions, errors | Visuals, SQL, HTTP/UI scope, fixed bounds and budgets agreed; implementation/verification pending |
| [Usage](usage/overview.md) | Settings Usage | Layout, ingress/storage SQL, authority and budget approved; implementation/verification pending |
| [Gateway Overview](gateway/overview.md) | Monitoring panels/model table | Seven-query foundation, tile/chart/table SQL, paging and complete bounds approved; implementation/proof pending |
| [Gateway Deployments](gateway/deployments.md) | Configuration/status list | Two flat queries/budget approved; authority update and implementation/proof pending |
| [Gateway Controls](gateway/controls.md) | Policy forms, target choices, monthly unpriced count | Three flat metadata queries/budget and monthly unpriced aggregate approved; implementation/proof pending |
| [Gateway Pricing](gateway/pricing.md) | Current prices and selected version history | Four reads plus optional history and budget amendment approved; index-backed seeks retained; implementation/proof pending |
| [Administration](settings/administration.md) | Roles/pickers, account access, compact Settings counts and retained directory reads | CLOSE-003 contract/SQL completion agreed; implementation/native proof pending |
| [Analytics collections](analytics/collections.md) | Existing revision/reference APIs, no new UI | CLOSE-003 exact visibility/count/pagination completion agreed; implementation/native proof pending |

## What each page must define

1. What the user sees and does.
2. For each view: source tables/API, agreed SQL, parameters and returned columns.
3. Which range, WHERE and facets apply; what reloads after each interaction.
4. Ordering, pagination, limits and maximum requests/statements/sequential waves.
5. Exact changes from the implementation and focused behavior verification.

Mark each unresolved query or behavior **Proposed — not approved**. Do not
interpret a sketch, SQL placeholder or broad direction as permission to invent
the missing SQL. After discussion, update the page in place so it contains the
agreed contract, not a transcript of alternatives. Shared execution-source SQL
lives once in verify/README.md and page files link it; no copied reducers.

## Approved scope and implementation status

These page contracts supply the approved page behavior, source/query foundations,
filters, pagination and fixed read ceilings. Later in-file approvals supersede
older implementation snapshots and intermediate proposals. Do not repeat page
reviews or ask for approval of individual SQL expressions already covered by
those decisions. Private composition/bind corrections must preserve that contract.

The folder name does not move every page implementation into CLOSE-001:

| Task | Uses these records for |
|---|---|
| CLOSE-001 | Shared server/storage/contracts, usage/policy foundation, adapted PR source and selected Oracle/Bifrost fixes |
| CLOSE-002 | Observe and Verify page wiring, complete approved-query composition and native/integrated evidence |
| CLOSE-003 | Cards, Home and settings page wiring, then integrated verification |

[CLOSE-003's finalized design](../closeout-003/README.md) also retains RUM,
supporting analytics collection and Query/platform reconciliation. The two
new owner files above adopt the supplied historical SQL with the later agreed
contract completions; historical CLOSE-13/14/CLOSE-3 sketches are not competing
contracts for those reads.

See [CLOSE-002 completeness](../closeout-002/README.md) for actual consumers,
predecessor dependencies and the finalized Verify implementation extension. The
distinct-Service count is now agreed; other approved page decisions stay closed.

Experiment remains deferred. Usage and all four Gateway tabs have already been
reviewed in their page files; the former instruction to review them next is
removed. Recorded Cards, Home, Verify and RUM decisions remain closed. No PromQL,
new metric server functions or StatStrip rewrite is introduced.

What remains is execution: apply the recorded owner/authority changes, connect
approved statements and typed inputs, and prove native correctness, statement
budgets and actual partition/file pruning. Metrics' complete composed statements
are native-unverified implementations of the approved calculations, not a new
mathematical-design phase. Observe Overview must follow its settled vendor/layout
and population direction; historical read-201 limits are not another approval.
Only an evidenced departure from approved observable behavior returns to the
maintainer. No runtime proof is implied by this documentation cleanup.

## SvelteKit loading and hover preloading

Approved by the maintainer: follow SvelteKit loading conventions and preload
navigation data on hover. This applies to the per-page contracts in this folder.

- Use real internal anchors for route navigation, inheriting the existing
  `data-sveltekit-preload-data="hover"` on src/app.html's body. Navigation
  currently implemented only as a button/goto does not inherit link preloading;
  connect navigational rows/member links through the existing host/component
  boundary. Keep operation buttons as actions.
- Use the existing authenticated +page.server.ts/load owners, URL-selected
  state and framework preload reuse. Do not add a prefetch API, custom cache,
  or duplicate browser/server fetch path. SvelteKit starts the target route's
  load before navigation; on touch devices hover mode uses touchstart.
- Preload only the hovered link's exact destination, including its selection
  and pagination parameters. Rendering a list does not fetch every row's detail,
  every graph input or all reports/output contents. On-demand reads may start
  on intentional hover of that destination instead of waiting for its click.
- Preserve page read ceilings, tenant authorization, independent sections and
  range/filter invalidation. A speculative load costs the destination's normal
  bounded reads; count it separately from the current page, not as zero work.
  Reuse a valid framework preload on navigation rather than adding another
  explicit fetch. Subsequent invalidation or changed URLs may require reload.
- Verify one representative hover-to-navigation journey using the existing
  browser test owner: no detail read on list render, hovered destination starts
  its load before click, and click reuses that valid preload without a duplicate
  application fetch. No standalone prefetch test harness.

Verified source: src/app.html already sets hover preloading. The session-member
component currently uses a button for execution navigation, so adding the body
attribute again would not fix that path. Production code has not changed.

Framework reference: [SvelteKit link options](https://svelte.dev/docs/kit/link-options)
and [loading data](https://svelte.dev/docs/kit/load). These describe framework
behavior; the bullets above record Wyrd's application contract.
