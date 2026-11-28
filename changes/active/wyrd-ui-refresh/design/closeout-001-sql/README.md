# CLOSE-001 SQL source of truth

This folder owns the per-page SQL design used when preparing and executing
closeout-001. Organizing these contracts under CLOSE-001 does not silently
change the previously agreed three-task implementation sequence.

One section folder, one Markdown file per page. Read the page file before
changing its queries. Historical notes, branch drafts and current implementation
are evidence, not competing SQL contracts. No production code changed during
this organization.

## Sections

| Section | Page files | Status |
|---|---|---|
| [Observe](observe/README.md) | overview, traces, logs, metrics, dashboards | Settled direction migrated; exact SQL gaps remain explicitly marked |
| [Verify](verify/README.md) | overview, execution, pr | Existing agreements and researched proposals separated; review next |
| [Cards](cards/README.md) | Add each page as reviewed | Review pending |
| [Home](home/README.md) | Add homepage as reviewed | Review pending |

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

The inventory is not yet implementation-ready. Existing settled decisions stay
settled; pending material details need the maintainer's agreement page by page.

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
