---
id: SPEC-platform-console
revision: 4
status: approved
---

# Platform console: one workstation shell for seven products

## Approval scope for revision 4

The maintainer approved the two parallel spike tasks in revision 3 and
approved revision 4’s Account-only switching exception on 2026-12-16.
This is the only change to the approved milestone behavior.
REQ-026–034 and INV-001–005 apply to the milestone journeys. Use the shell,
typography, layout, inspector and trace requirements in REQ-001–017 only
where REQ-034 applies them to those journeys. Its temporary destinations
take precedence. Check AC-020–028 and the corresponding shell and trace
cases, including AC-016 for changed milestone reads. Decisions 11 and 12
govern the parallel split and Verify search. This supersedes the sequential
revision 1 task.

The rest of this document describes the later product design. Approval here
does not authorize planning or shipping the remaining pages, changing brand
authority or replacing the PR drawer. Revisit the later Workspace budget
against the actual Usage and Gateway statements before that scope is
approved. None of those reads belongs to the spike.

## Problem and agreed outcome

Wyrd offers the breadth of a platform but the tenant UI does not show it. The
sidebar in the UI host lists eight destinations in two unlabeled groups
(`brand/DESIGN.md` still describes five), Gateway and people
administration sit inside Settings, a trace opens as a full-screen dialog over
the list, and several pages carry side panels that repeat the page. A user
cannot tell at a glance which product they are in, what population they are
looking at, or what is selected.

After this change the signed-in UI is a workstation with four fixed regions: a
product rail, a product sidebar, a work area and a status line. Each of seven
products has its own rail entry and its own destinations. A right pane appears
only when it shows the content of a selected item. A trace is a page with its
own URL, a graph tab and an easier-to-read waterfall. A workspace administrator
opens Settings and sees access, security, Gateway, usage, expiration and
integrations on one read-only page.

Example. Today an engineer opens Observe, clicks a trace, and gets a dialog
whose URL is the list plus `?trace=`. Duration sits in a column 400px from its
bar. After this change the same click opens
`/t/<tenant>/observe/traces/<traceId>`, the rail shows Observe, the breadcrumb
names the trace, each bar carries its duration beside it, and the status line
says how many spans are shown and which keys work.

This is a refactor of the entire UI: every page the UI host serves, in the
tenant app, the platform administration console and the signed-out pages
(REQ-013 lists them). No page is left in the old look. It adds no server endpoint,
migration, permission, Card kind, wire contract, CLI command, MCP tool or SDK
method. It restores omitted reads, changes execution filtering within existing
queries and adds the Pull requests list query (REQ-025). No new endpoint
is needed under the approved validation boundary in decision 12.

## Agreement, baseline and scope

This specification records the [finalized design](design/notes.md). The
[study](design/refactor/index.html) and its twenty renders in
`design/refactor/*.png` define layout, density and wording for the pages they
draw. Fixture names, counts, ids, prices and model names in the study define
nothing. Where the study draws something this specification excludes, the
specification wins.

In scope, in the order the design agreed:

0. Run the migration repairs and the visual spike in parallel. Review
   the combined result under REQ-034 before expanding the refactor.
1. The shell, the seven-product grouping and the `brand/DESIGN.md` revision.
2. The pane rule and the recomposition of every page the UI host serves.
3. Trace detail as a page, the graph tab and eight waterfall changes.
4. The Workspace overview.
5. Review: code review as its own view, and a Pull requests list.

Excluded, each needing its own read or contract decision:

- The Audit log page and its sidebar entry, and the People link to it.
- Requests, Failed, p95 and Known cost columns on Gateway Deployments, and
  per-deployment Requests and Known cost on the Workspace overview.
- Query tabs, and Thread on a Query row.
- Token counts on waterfall rows and span-event dots on bars.
- Secret counts on the Workspace overview. The Secrets page pages through four
  inventories; no bounded read returns the counts.
- Items the design and study draw that have no route or capability in the UI
  host today (decision 1): the environment switch (Wyrd has no environments),
  the Services (managed services) rail entry, the Docs and version footer, a
  Bifrost Tables and Saved as sidebar destinations, and the keyboard shortcuts `c`, `x`, `n` and
  `w`.
- A Govern product. Workspace administration stays in Settings (decision 9).
- Any change to light or dark palette tokens.

## Required behavior

### Migration repairs and intermediate milestone

- **REQ-026 — Workspace isolation.** Changing workspace discards the previous
  Metrics names, choices, grouping keys, series and chart, even with identical
  bounds and filters. The destination loads its own results. No previous
  result may appear during the transition or after a late reply.
- **REQ-027 — Open an execution.** Apply the actual URL selection and cursors.
  A completed direct execution with a readable Verifier and no selected node,
  PR or drift opens with status then the exact Verifier. Do not force outputs,
  details, publications or invocations. Preserve automatic first failure and
  Review selection. Load each needed detail on the first transition requiring
  it, including deep links. Visual changes alone cost no read. Keep evidence,
  attempts, provenance, downloads, approvals, cancellation, refresh and
  feedback. A failed optional read stays distinguishable from empty data.
- **REQ-028 — Review continuity.** Both the inline preview and execution
  report link explicitly request the report, loading details once and
  feedback for the selected finding without unrelated publications or
  attempts. Closing preview issues no read. Returning from a pinned review
  to latest reuses unchanged first-page history. Paging latest members
  reads members alone. Refresh and changed repository, pull or history
  cursor must still resolve the correct history. REQ-024 later replaces
  the drawer and retains these data and feedback semantics.
- **REQ-029 — Home.** Resolve the viewer's selection once. Execute starters
  for an unset selection or the chosen dashboard in one batch. A saved
  empty layout or refused selection executes neither. Show on Home,
  remove, revise, select, reset and retry preserve concurrent edits and
  never duplicate a creation. Render independent GET sections as ready.
  Distinguish loading, refusal, failure and a successful empty result in
  each section and its summary. Never report zero or all clear on failure.
  Label bounded recent failures and Services. Link exact failed executions,
  Service queries, Card kinds including prereleases and exact recently
  registered versions. Reuse inventory, batch Verifier labels and issue
  one trend query across populated Services, none for an empty set.
- **REQ-030 — Investigate without losing context.** Start initial Verify
  support alongside the list. Neither a slow support read nor hydration
  may delay or repeat that list. Keep subsequent support and list updates
  independent. For Verify and Observe, show each failed or refused facet
  beside successful siblings, even inside a successful outer response.
  Closed facets cost no reads. Logs starts without Level and Service
  facets. Page, sort and grouping changes reuse unchanged population
  support. Verifier facets offer both filtering and the exact record link.
  Verify Live holds rows during hover, focus or scroll, counts each new
  arrival once and shows current rows on Resume. Scope changes end the
  hold. Pause and departure stop polling.
- **REQ-031 — Follow a record.** Opening or switching logs reads only
  the selected detail. Closing reads nothing. Preserve list, cursor, fixed
  window and Live hold. Stale responses cannot replace a newer selection.
  From a span constrain Logs by both trace and span IDs and clear
  incompatible grouping and columns. Opposite include/exclude choices
  replace one another. Retain Logs sorting, grouping, wrapping, columns,
  CSV, keyboard resizing and explicit list failures. Open in Query carries
  the executed SQL, typed binds and return context from explorer tables and
  metric charts. Preserve Recorded points paging. Trace navigation follows
  REQ-014, without rebuilding the outgoing dialog.
- **REQ-032 — Independent reads.** Gateway Overview's four analytics panels
  and model page show independent progress and errors. Model paging reuses
  the frozen window without reloading siblings. Account never requests
  admin counts. Key paging does not repeat workspace discovery. Gateway
  More and expiration Set/Clear skip unrelated access counts. Preserve
  required session and access invalidation, sign-out and identity changes.
  Changing only a platform replica refreshes configured metrics alone,
  reusing status and unchanged slowest-trace results. Preserve unconfigured
  behavior, section and range changes and metrics-only polling.
- **REQ-033 — Editable Verify SQL search.** On `/t/:tenantKey/verify`
  accept one optional SQL WHERE expression alongside structured facets.
  Use the single-expression grammar, 8 KiB UTF-8 limit and rejection
  behavior of [the signal predicate contract](../wyrd-ui-main-integration/spec.md)
  (REQ-040). Support parentheses, AND/OR/NOT, scalar comparisons, null
  checks, IN, BETWEEN and LIKE/ILIKE with literals. Reject statements,
  subqueries, comments, supplied parameters and unsupported syntax.
  The allowed fields are the following columns of the authorized execution
  population, including computed status and nullable verdict.

  `execution_id`, `recorded_at`, `verifier_card_uid`, `binding_id`,
  `group_id`, `origin`, `run_id`, `subject_kind`, `subject_name`,
  `subject_version`, `subject_card_uid`, `workload_card_uid`, `repository`,
  `service_name`, `service_version`, `deployment_environment`, `result_id`,
  `verdict`, `started_at`, `ended_at`, `window_start`, `window_end`, `status`.

  Keep the authorized execution population of
  [verification discovery REQ-001–003](../verification-workflow-ui/spec.md).
  As in Svelte, start with the one input record per execution. Queued
  status and the selected result ID come from retained events. Join the
  selected summary for the verdict, or the direct execution's own result.
  Never pick the newest result or drop an input lacking a visible result.
  See [recording authority](../../../architecture/wyrd-design.md) and
  [the runtime audit](design/react-runtime-audit.md). Existing server
  checks on tenant, parent visibility and sensitive fields apply before
  user expressions and counts.

  Validate before dependent reads under decision 12. AND the parenthesized
  expression with the fixed range and structured constraints on the derived
  rows before grouping, aggregation and paging. Matching unfinished rows
  remain eligible. The list, both charts, groups and facet counts use the
  same predicate. Never filter just a downloaded page. Apply and Clear
  reset the cursor. Clearing SQL retains independent facets and range.
  Paging, Live, copied URLs, reload and Back use the applied expression.
  Invalid drafts remain unapplied with a visible error and preserve the
  last valid result for that scope. An invalid incoming URL issues no
  dependent read and never falls back to an unfiltered population.
- **REQ-034 — Two parallel spike tasks, one intermediate milestone.**
  Both start from the preserved `spike/platform-console` worktree
  at `2e3712c5b`. Neither task needs the other's implementation to start.
  TASK-001 restores the audited routes (REQ-026–032), adds mandatory
  editable Verify WHERE (REQ-033) and owns data loading, revalidation,
  selection, URL handoffs and their regression evidence. Use the existing
  execution projection and server. Do not depend on the deferred verification
  engine changes. TASK-002 owns presentation and theme fidelity, including
  the shell, login, Recent, page layouts, waterfall, tree and graph.
  It consumes loaded records and existing navigation actions. Presentation
  alone must never fetch a record. At integration check the restored flows
  in the styled host, including explicit report, SQL search and trace
  selection. Neither isolated result satisfies the milestone.

  Deliver the tenant shell, tenant login, Verify, execution,
  Traces, trace detail and graph for maintainer review. At this checkpoint
  only, Registry opens unfiltered Cards, Review opens Repositories,
  Observe opens Traces, Settings opens People and Logs and Metrics remain
  within the Traces destination. Exact Verifier details belong to Verify
  even without a kind filter. Apply AC-001 and AC-002 to these temporary
  destinations at the checkpoint and to REQ-002–004 at final review. The PR preview remains usable.
  At this checkpoint display the current tenant as static identity, also
  visible at 390px with navigation closed. Keep switching exclusively in
  Account. The shell does not discover sessions or expose a switch.
  Preserve Account’s protected switch to the destination home, refusal
  of stale sessions and independent tabs. Revisit sidebar switching and
  its read budget before the wider refactor. This milestone
  does not satisfy final navigation, Workspace overview, Review replacement,
  brand updates or remaining page coverage. REQ-001–025 define the final UI.

  Use [the study](design/refactor/index.html), [its styles](design/refactor/workstation.css)
  and `verify.png`, `execution.png`, `traces.png`, `trace.png` and
  `tracegraph.png` in that directory. REQ-033 replaces the study's static
  Filters treatment with editable WHERE alongside removable filters.
  Use DM Sans at 13px/1.35 with −0.005em tracking and tabular numbers at
  the root, JetBrains Mono for machine values and the existing palette.
  Login uses these surfaces without navigation or a raised panel. Obtain
  maintainer approval of the companion login design before implementing it.
  Preserve method choice, SSO, recovery, pending and error states, return
  URL and session safeguards. Compare all six views in light and dark at
  1440×900 and 1280×900 (24 captures). Label derived comparisons separately
  from the five original dark references.

### Shell

- **REQ-001 — Four regions.** Every page under the signed-in tenant layout
  renders a product rail, a product sidebar, a work area and a status line,
  divided by one-pixel hairlines with no inset frame. The work area starts with
  a location row holding the breadcrumb, the scope chip when one applies, the
  page's time control and the page's actions. At 1440px the rail is 52px, the
  sidebar 212px, the location row 40px and the status line 24px.
- **REQ-002 — Rail.** The rail lists, top to bottom: Home, Registry, Verify,
  Review, Observe, Gateway, Bifrost, then Settings and the identity menu at
  the foot. Each entry is an icon over a label. Each entry is a link:
  selecting a product opens that product's first destination tenant-wide, with
  no Service filter, and the sidebar changes with it. Settings opens
  Workspace overview under REQ-020. For the spike use REQ-034 instead.
  Exactly one entry is marked current on every page.
- **REQ-003 — Sidebar.** The sidebar shows the current tenant with the existing
  tenant switch (except at the REQ-034 checkpoint), the existing Jump to control (⌘K or Ctrl K), the current
  product's destinations, and Recents. Exactly one destination is marked
  current except on Home, which has no destination of its own. Destinations per product:

  | Product | Destinations | Existing route |
  |---|---|---|
  | Home | none; the sidebar lists the other six products | `/t/:tenantKey` |
  | Registry | Services, Cards, Experiments | `cards`, filtered by kind for Services and Experiments |
  | Verify | Executions, Verifiers | `verify`; `cards` filtered to kind Verifier |
  | Review | Pull requests, Repositories | new `pulls` (REQ-025); `repositories` |
  | Observe | Overview, Traces, Logs, Metrics, Browser, Dashboards | `observe/overview`, `observe` and its signal views, `rum`, `observe/dashboards` |
  | Gateway | Overview, Deployments, Controls, Pricing | `settings/gateway` and its four tabs |
  | Bifrost | Query | `query` |
  | Settings, heading Account | Account | `settings/account` |
  | Settings, heading Workspace | Overview, People, Roles, Service accounts, Sign-in, Secrets, Integrations, Usage, Data expiration | `settings` (REQ-020), then `settings/people`, `settings/roles`, `settings/service-accounts`, `settings/sign-in`, `settings/secrets`, `settings/integrations`, `settings/usage`, `settings/expiration` |

  Settings is current on every `settings` page except `settings/gateway`,
  which is current under Gateway, as today.

  A record page is current under the product that owns its list: a Card,
  Service or Experiment page under Registry, an execution under Verify, a
  repository or pull request under Review, a trace or dashboard under Observe.
  In Registry, Services is current while the inventory's kind filter is
  Service or a Service page is open, Experiments likewise for Experiment, and
  Cards otherwise. While the kind filter is Verifier or a Verifier Card page
  is open, the rail marks Verify and the sidebar marks Verifiers. This extends
  the rule Experiments follows today.
- **REQ-023 — One product list.** The rail and every product sidebar render
  from one declared list of products and their destinations. Adding a product
  or a destination, such as a later Services product or a Docs link, is an
  entry in that list and changes no shell component.
- **REQ-004 — URLs do not move.** Every existing URL keeps its path, query
  parameters and the corrected behavior in REQ-026–033, with two route exceptions: the trace dialog (REQ-014) and
  the Settings index, which now renders the Workspace overview instead of
  redirecting to People. The Settings section list is replaced by the Settings
  sidebar.
- **REQ-005 — Recents.** Recents lists the last five record pages (as named
  in REQ-003) the user opened, newest first. Keep up to five distinct links
  per signed-in viewer and tenant in the current tab. A changed node or span updates the destination of the same entry.
  Use recognizable loaded names and describe Recent as previously opened
  records. Hide the empty section. No request supplies its labels.
  It shows only entries opened in the current tenant: switching tenant hides
  the others and switching back shows them again. Sign-out empties it.
- **REQ-006 — Scope chip.** When the page's existing Service filter is set,
  the location row shows it as a chip naming the Service. Removing the chip
  removes that filter and nothing else. Only a link from a Service page or a
  Thread row sets the filter on arrival; a Thread row sets it to the Service
  its record names. While the chip is shown on Verify
  executions, the Service column is hidden.
- **REQ-007 — Status line.** The status line states the number of rows the
  page has loaded, the total only when the page's existing read returns one,
  the selection when there is one, and the keys bound on that page. It lists
  only keys that work. It never states a count the page did not load.
- **REQ-008 — Platform administration console.** Pages under `platform/ui`
  render the same shell without the product rail: sidebar, location row and
  status line. Recents is not shown, since the console opens no tenant
  records. The sidebar lists the console's seven existing destinations. Every
  console page is recomposed under REQ-010, REQ-012 and REQ-013 like a tenant
  page. Its trace page is the tenant trace page's component, with the graph
  tab and the waterfall changes of REQ-017. The re-authentication prompt keeps
  its behavior.
- **REQ-009 — Widths, themes and keys.** At 1440px and 1280px no page scrolls
  horizontally and nothing in the rail, sidebar, location row or status line is
  clipped or overlaps. At 390px every destination and the tenant identity
  stay reachable and no content is hidden, as `brand/DESIGN.md` Layout and
  responsiveness already requires; how the rail and sidebar fold is left to
  implementation. Every shell
  region renders in light and dark mode from existing palette tokens. Rail
  entries, destinations, the chip's remove control and inspector controls are
  reachable by Tab in visual order and show the existing focus ring.
- **REQ-010 — Visual system.** Corners use the brand's 2px radius; the
  maintainer's later decision replaces the 4px in the design's visual-system
  paragraph. Grouping
  comes from surface changes and hairlines, not cards or shadows. Status is a
  glyph plus a word; severity is a 3px bar plus a word; selection is a surface
  change plus a 2px edge. Table rows are 30px, navigation rows 28px. Each page
  has one title. Colours, fonts and tokens are unchanged.
- **REQ-011 — Design authority.** This change revises `brand/DESIGN.md`
  Workbench composition to describe the rail, product sidebar, location row,
  status line, the seven products and the pane rule, replacing the sentences
  that describe one full-height sidebar and the Home, Cards, Observe, Verify,
  Query list. `brand/components.json`, which that section cites for the
  topbar's status, is updated to match. The revision is
  part of the change, not a follow-up.

### Panes and pages

- **REQ-012 — Pane rule.** A right pane appears only when the page is a list or
  tree and the pane shows the content of the selected item. Any drawer that
  shows a selected item today becomes that pane; no such drawer remains on
  any page. Dialogs that hold a form or a confirmation stay dialogs. The
  pages drawn in the study with a pane are: the span on a trace page, the finding's feedback in code review,
  the row Details in Query, the deployment in Gateway Deployments, and the
  person in People, where it replaces today's drawer.
  With nothing selected the pane is absent, except on a trace page, where it
  shows the trace. Card, Service, Experiment, verification execution, Usage,
  Gateway Controls and Workspace overview pages have no right pane. Traces,
  Verify executions, Cards and Experiment Runs lists have no right pane.
- **REQ-013 — Every page is recomposed.** Every page in the inventory below
  takes the visual system of REQ-010 and the pane rule of REQ-012. A page
  drawn in the study takes that composition. A page not drawn follows the
  drawn page of the same type: a list follows Traces or Cards, a record page
  follows Card detail, a form page follows Gateway Controls, a chart page
  follows Usage. No page keeps a card grid, a boxed badge, a shadowed panel, a
  second title or a page-level side panel.

  | Area | Pages | Drawn in the study |
  |---|---|---|
  | Home | Home | yes |
  | Registry | Cards, Card detail for every kind, Service, Experiment with Runs, Run page and its seven tabs, Compare Runs | Cards, Card, Service, Experiment Runs, Compare |
  | Verify | Executions, execution | both |
  | Review | Pull requests, pull request (code review), Repositories, repository, GitHub repository | code review |
  | Observe | Overview, Traces, Spans, Logs, Metrics, trace, Browser and its explorer, Dashboards, dashboard | Traces, trace, graph |
  | Gateway | Overview, Deployments, Controls, Pricing | Deployments, Controls |
  | Bifrost | Query with schema browser, chart builder and profile | Query |
  | Settings | Workspace overview, Account, People, Roles, Service accounts, Sign-in, Secrets, Integrations, GitHub integration, Usage, Data expiration | overview, People, Usage |
  | Platform console | Overview, Workspaces, Admins, Sign-in providers, Mail, Stored secrets, Performance, trace | Workspaces |
  | Signed-out | landing, sign-up and its verify and workspace steps, workspace discovery and verify, tenant sign-in, API-key sign-in, tenant sign-up, reset, contact verify, platform sign-in and re-authentication | none |

  Signed-out pages have no shell; they take the visual system only. Every control, filter, facet, column, tab, enum
  value, action and permission refusal the page has today remains present and
  retains its behavior after REQ-026–033, except the columns REQ-006 and REQ-017 remove and
  the panes REQ-012 removes. A fact moved out of a removed side panel appears
  in the page's header strip or body. The verification execution page shows
  its pipeline as a node list on a shared time axis; the existing graph stays
  one click away.

### Trace page, graph and waterfall

- **REQ-014 — A trace is a page.** `/t/:tenantKey/observe/traces/:traceId`
  renders one trace in the shell. `?span=<spanId>` selects a span. Every link
  the UI renders to a trace uses this path. The full-screen trace dialog is
  removed and Observe no longer reads `?trace=`; no redirect or alias is added.
  A trace id that returns no spans shows the existing empty state. The page
  shows the same spans, span detail tabs and footer actions the dialog shows.
- **REQ-015 — Inspector.** The span inspector docks to the right or below, and
  the user can switch and resize it. An inspector ends with Thread when its
  record returns at least one recorded relationship; with today's reads that
  is the span inspector, where "Wyrd lineage" renders as Thread: the rows
  Declared, Observed, Called, Judged, Retained, each naming the exact record
  and its owning product. A row is drawn only from a relationship the span
  record returns; a relationship it does not return is shown as missing.
  Nothing is inferred from a name or a time. Opening a row carries the
  Service that row's record names, as the Service filter, and the trace's
  time range as a fixed range.
- **REQ-016 — Graph tab.** The trace view has three tabs: waterfall, tree and
  graph. The graph draws one node per span and one edge per parent-child link,
  from the spans the page already loaded. A node shows name, service colour
  with its label, and duration. Selecting a node selects that span in the
  inspector and in the URL, and the selection survives switching tabs.
- **REQ-017 — Waterfall.** The waterfall keeps service colour, the capped line
  for an open parent, tree connectors, the child-count toggle, the crosshair
  and the draggable split, and changes as follows:

  | # | Behavior |
  |---|---|
  | a | Each bar shows its duration beside it. There is no Duration column. |
  | b | A service label appears on a row whose service differs from its parent's, and on the root. There is no Service column. |
  | c | Rows are 26px. A leaf span's bar is 12px tall. Retain the 2px minimum visible bar width. |
  | d | Search highlights matching rows in place and keeps their ancestors visible. It no longer flattens the tree. |
  | e | With a row focused, Up and Down move focus, Left collapses or moves to the parent, Right expands or moves to the first child, Enter selects. |
  | f | A minimap above the axis shows the whole trace. Dragging across it zooms the timeline to that window: bars outside it are hidden, bars crossing it are clipped, and a reset control appears while zoomed. |
  | g | Hovering a bar shows a card with duration and exact start and end times. |
  | h | Five or more consecutive siblings with the same name and service collapse into one row showing the count and one segment per call. Expanding it shows the members. A search match or selected span inside a group expands it, because rows d and e and REQ-014 require that span to be visible. |

  All eight use only the spans already loaded.

### Review

Code review exists today in two places. The findings, their source and the
reader's feedback are a node output on the Verify execution page. The pull
request page (`repositories/:name/pulls/:number`) lists a pull request's
reviews and each review's Verifier executions, and opens one execution's
report in a read-only drawer. A reader reaches a pull request only through a
repository's activity table.

- **REQ-024 — Code review is the pull request page.** The pull request page
  takes the study's Code review composition: the review switch and the
  selected review's Verifier executions in the header, a severity filter row,
  the selected execution's findings grouped by file in a navigator on the
  left, the selected finding with its retained source and suggested change in
  the centre, and that finding's feedback in the right inspector. The reader
  gives feedback here with the action the execution page uses today; the
  read-only drawer is removed. With no finding selected the inspector is
  absent. The Verify execution page keeps its report and feedback unchanged.
  Allow at most four analytical statements for history and members.
  Account for the selected report separately under REQ-028 and INV-002.
- **REQ-025 — Pull requests list.** `/t/:tenantKey/pulls` lists reviews
  across every repository the caller can read, newest first, and the Review
  rail entry opens it. A row is one review of one pull request: repository,
  pull request number and title, reviewed commit, what started the review,
  when, how many Verifier executions it admitted and how many it refused. A
  pull request reviewed three times has three rows. A row opens that pull
  request's page pinned to that review. The list has a time range, defaulting
  to the 30 days the repository activity table uses, and pages 50 rows by the
  order the pull request page's history already uses. Every value comes from
  `bifrost.github.pull_request_reviews`; the list shows no verdict
  (decision 10). A caller who cannot read a repository's reviews sees none of
  its rows, as on the pull request page.

### Workspace overview

- **REQ-020 — Page.** `/t/:tenantKey/settings` renders a read-only page with
  these sections, and the Settings rail entry opens it:

  | Section | Shows | Read it reuses |
  |---|---|---|
  | Access | People active and suspended, service accounts, roles; invitations pending and not delivered | `/access/counts`, `/principals/users/invitations` |
  | Security | Company SSO state, whether it is required, password sign-in | `/identity/oidc/connections`, `/identity/login-policy` |
  | LLM Gateway | The totals the Gateway Overview tiles show today, at its 7-day range; the first page of deployments with status | Gateway Overview totals and costs reads, `/admin/gateway/views/deployments`, `/admin/gateway/views/controls` |
  | Usage | Accepted ingress and retained storage for the current billing period, by source | `/usage` |
  | Data expiration | The first page of tables with policy | `/bifrost/expiration` |
  | Integrations | GitHub connection state | `/integrations/github` |

  Every figure links to the page that owns it. The page has no form and no
  action.
- **REQ-021 — Needs attention.** Above the sections, the page lists only
  states the reads in REQ-020 returned: a budget that has reached its limit, a
  deployment that is not admitting calls, an invitation that was not
  delivered. Each item links to its owning page. With none, the list says so.
- **REQ-022 — Refusal and failure per section.** Each read uses the caller's
  own session. A section whose read is refused says which permission is
  needed, as the owning page does. A section whose read fails otherwise is
  marked unavailable. Neither is ever shown as zero or empty, neither hides
  another section, and neither contributes to Needs attention.

## Invariants

- **INV-001 — Presentation adds no reads.** Compare each repaired interaction
  in the combined host with the independently measured TASK-001 result
  under INV-005. For the isolated visual task compare unchanged interactions
  against the preserved spike and apply INV-002 to trace navigation. For
  unaffected interactions use pre-spike React. For equivalent work the
  browser and host requests, SQL and Bifrost statements and sequential waves
  cannot increase. The shell, status line, Recents, chip, Thread, graph and
  waterfall rendering issue none. New routes follow INV-002.
- **INV-002 — Bounded reads on new pages.** Budgets do not grow with the
  number of rows, spans, people or deployments.

  | Page | HTTP requests from the page loader | Bifrost statements | Waves |
  |---|---|---|---|
  | Trace page | one waterfall and only the explicitly selected span, concurrent when known | at most 2 | 1 when known, otherwise at most 2 |
  | Workspace overview | at most 11, the reads named in REQ-020 | at most 2 | 1 |
  | Pull requests list | 1 | 1 | 1 |
  | Pull request page | repaired history and members plus explicit report on demand | at most 4 for history and members, plus the repaired report budget | no increase over repaired journey |

  Count report status, definition, details and finding feedback at their
  actual owners. One host request is not one Bifrost statement. Preserve
  the repaired per-selection counts through REQ-024. On a trace page,
  changing span reads only the new detail. Clearing selection or changing
  tabs issues zero reads. Back restores the list URL and window.

  The trace page and the Workspace overview call server reads that exist
  today and change none, so AC-016 counts requests and statements at two
  sizes and no new EXPLAIN proof is written; the owning endpoints keep theirs
  (decision 6). The Pull requests list is a new statement and owes both
  proofs (AC-019).
- **INV-003 — Tenancy and permission.** No page shows a record, count or name
  the caller's session could not read on the owning page. Recents never shows
  a record of another tenant.
- **INV-004 — Server boundary.** The diff contains no change under `crates/`
  outside `crates/wyrd/wyrd-server/wyrd-ui`, and no change to `wyrd-spec`,
  generated types, migrations or SDKs.

- **INV-005 — Repair budgets and evidence.** Compare identical data,
  permissions, selections and windows from navigation or action through
  settled requests, including hydration, redirects, errors and speculative
  calls. Report browser requests, upstream calls including identity,
  PostgreSQL statements, Bifrost statements and sequential waves separately.
  Verify actual queued completion, natural Live arrivals, policy writes,
  real pagination and configured replica telemetry. Simulations alone do
  not close these gaps. Use [the paired audit](design/react-runtime-audit.md) to reproduce the
  Svelte workflows (`8f9c1e979`) and pre-spike React (`d7d81b501`).
  Restore only omitted work named in REQ-026–033. Preserve current
  authorization checks. A faster incomplete result fails.

  | Interaction | Allowed work |
  |---|---|
  | Completed direct Verify row click in REQ-027 | One route request, one session resolution, two domain calls in two successive waves, four Bifrost statements (three status, one exact Verifier). No other execution calls. |
  | Initial Verify at audit defaults and Logs with facets closed | For the paired audit defaults, Verify uses at most five analytical reads and Logs two. Opening one facet adds only its own support. |
  | Log open or switch, then close | One detail query per selection, zero on close. No list refresh. |
  | Home, review, settings and replica interactions | Count the named batches, changed sections and omissions in REQ-028–032 separately, retaining unrelated current limits. Do not use a lower total to hide a repeated operation. |
  | Verify predicate | No additional population query per panel or row. Preserve paging and the corresponding unfiltered operation bounds. |

  Measure useful results and counts at 1 and 50 rows where cardinality
  applies. Exercise a known read on the same probe. Missing samples,
  skipped cases or an inconclusive fixture cannot prove absence. Use
  StatementCapture and plan evidence for changed SQL at its owner.
  Request-scoped debug events and the observed 642 ms are diagnostic,
  never statement limits or a latency target.

## Authority and superseded clauses

`brand/DESIGN.md` owns the shell; REQ-011 updates it in this change, on the
maintainer's decision recorded in the design. On approval of the later full refactor this specification
replaces these shell clauses, and only these:
`wyrd-ui-main-integration` REQ-007 and REQ-021 (left rail and its destination
list) and the shell layout in the `verification-workflow-ui` approved mock.
`wyrd-ui-foundation` REQ-094 (tenant identity and switch) and REQ-098
(responsive behavior) carry forward except for the placement and
searchable switch behavior of REQ-094 during REQ-034. Account retains
its existing workspace controls. No new discovery read is authorized.
A later sidebar switch requires a separate approved read decision. Assertions in
`tenant-layout.dom.test.tsx` about the old sidebar are rewritten against
REQ-002 and REQ-003; the Experiments currency rule it protects is kept.

## Acceptance observations

Each observation runs against the real UI host and a real server with seeded
data unless it says otherwise. `mise run ui:check` is the lane for component
tests.

| ID | Covers | Situation and expected result | A wrong implementation this catches |
|---|---|---|---|
| AC-001 | REQ-001–003 | Visit each product entry and its list and record pages where available, each Registry kind filter, and Settings. The rail marks that product, the sidebar lists exactly the destinations in REQ-003, and one destination is current except on Home. | Gateway marked as Settings or People outside Settings; a destination with no route listed. |
| AC-002 | REQ-004 | Load every pre-existing tenant URL pattern with its existing query parameters. Each resolves to the same page with the same data and applied filters as on the applicable INV-001 baseline except the removed trace dialog (AC-011) and the final `/settings` overview. | A route moved or a parameter dropped while regrouping. |
| AC-003 | REQ-005, INV-003 | Open six records in tenant A: Recents lists the last five, newest first, with no request issued. Switch to tenant B without signing out: none of A's entries show. Switch back: they show. Sign out and in: empty. | An unfiltered list that only clears on sign-out; a list fetched from the server. |
| AC-004 | REQ-006 | Follow a Service page link to Verify: the chip shows, the Service column is hidden, the list is filtered. Remove the chip: the filter leaves the URL and the column returns. Click Verify on the rail: no chip. | A chip that is cosmetic, or a rail click that keeps the filter. |
| AC-005 | REQ-007 | On Traces with a loaded page of N rows the status line states that population; with a span selected on a trace page it names the selection and the arrow keys. Each listed key performs its action. | A hard-coded or invented count; a listed key that does nothing. |
| AC-006 | REQ-008 | Open each platform console page. Sidebar with seven destinations, location row and status line; no product rail, no Recents. Each page meets AC-010. The re-authentication prompt still appears and still gates the page. The console trace page shows the graph tab and the REQ-017 waterfall. The platform journey lane passes. | The tenant rail leaking into the platform plane; a console left in the old look. |
| AC-007 | REQ-009, REQ-010 | At 1440 and 1280, in light and dark, with a 60-character tenant, Card and trace name and with an empty list: no horizontal page scroll, no clipped or overlapping shell text. At 390 every destination is reachable. Tab reaches every shell control in order with a visible focus ring. | Truncated breadcrumbs, a dark-only surface, a rail unreachable by keyboard. |
| AC-008 | REQ-011 | `brand/DESIGN.md` and `components.json` describe the shell as built and no longer describe a single sidebar. | Code and design authority left in disagreement. |
| AC-009 | REQ-012 | On each page REQ-012 names, select an item: the pane shows that item. Clear the selection: the pane is gone (trace page: shows the trace). Card, Service, Experiment, execution, Usage, Controls, Workspace overview and the four lists have no right pane in any state. | A pane that repeats the page, or a drawer left in place on People. |
| AC-010 | REQ-010, REQ-013 | Every page in the REQ-013 inventory is visited, in light and dark. None shows a card grid, boxed badge, shadowed panel, second title, page-level side panel or item drawer. For each page, the set of controls, filters, facets, columns, tabs and actions matches the set on the repaired baseline less the exceptions REQ-013 names, and one action per page is exercised end to end. | A control dropped with its side panel. |
| AC-011 | REQ-014 | From each place the UI links to a trace (Traces, Spans, a verification execution, a Thread row), the link is the trace path; no rendered link carries `?trace=`. A reload renders the same trace. `?span=` selects that span after reload. Browser Back returns to the list with its filters. `observe?trace=<id>` renders the list with no dialog. An unknown trace id shows the empty state. | A dialog restyled as a page; a selection lost on reload. |
| AC-012 | REQ-015 | Select a span whose record returns some lineage relationships and not others. Thread shows the returned ones with links and marks the rest missing. Dock below, resize, select another span: dock and size hold. | A relationship guessed from a name. |
| AC-013 | REQ-016 | A 10-span, 3-service trace draws 10 nodes and 9 edges. Selecting a node updates the inspector and `?span=`; switching to waterfall shows the same row selected. Opening the tab issues no request. | A graph that issues its own read or loses selection. |
| AC-014 | REQ-017 | Component tests over fixed span fixtures, one per row a–h: duration text sits beside its bar and no Duration or Service column exists; a label appears only where the service changes; rows are 26px high and leaf bars are 12px tall and a sub-pixel duration still occupies 2px; a search match keeps its ancestors and nothing is flattened; each arrow key moves as stated; a brush hides, clips and offers reset; the hover card shows start and end; five identical siblings collapse and four do not, and a match inside a group expands it. | Each row implemented in name only. |
| AC-015 | REQ-020–022 | As a workspace administrator, open Settings. Six sections show values equal to those on the owning pages, and every figure's link opens that page. Seed a reached budget, a non-admitting deployment and an undelivered invitation: three Needs attention items. As a caller refused the invitations read while an undelivered invitation exists: Access names the missing permission as the People page does, the other sections render, and Needs attention does not list the invitation. With one read stubbed to fail at the component tier: that section is unavailable, not zero. | A zero shown for a refused read; one failure blanking the page. |
| AC-016 | INV-001, INV-002 | For every page REQ-012 and REQ-013 recompose, including People with a person selected, count requests and statements at 1 and 50 rows against the applicable INV-001 baseline and on the candidate. Enforce INV-005 for repairs and no growth with row count. Count them for the trace page at 10 and 500 spans and for the Workspace overview with 1 and 50 people and deployments: within INV-002 and equal at both sizes, in one wave for the overview. A probe that cannot observe requests fails the check. | A per-row read, or a shell region that fetches. |
| AC-018 | REQ-024 | Open a pull request with two reviews and a review with two Verifier executions. Switch review and execution: the navigator lists that execution's findings by file. Select a finding: source, suggested change and the feedback inspector show. Save feedback: it persists after reload and shows on the Verify execution page too. No drawer opens. Compare with the repaired REQ-028 flow under INV-002. | A restyled drawer; feedback that only works on the execution page. |
| AC-019 | REQ-025, INV-002 | Seed reviews in three repositories, one unreadable by the caller. The list shows the readable ones newest first, with three rows for a pull request reviewed three times; a row opens the pull request page pinned to that review; the second page continues without a gap or repeat. The page issues one statement at 1 and at 50 rows. EXPLAIN against a large seeded table shows the time range pruning partitions, with no scan outside the range. | A per-row read for counts; rows leaking from an unreadable repository; a full-table scan. |
| AC-017 | INV-004 | The change's diff touches only the UI tree, `brand/` and this packet. | Server or contract drift. |
| AC-020 | REQ-026, INV-003 | In one authenticated document navigate A → B → Back with equal bounds, distinct seeded metric names and selected series. Repeat holding A until B loads. Observe each render and the destination request. Only current names, choices and chart may appear. | A reload-only test misses retained or late A data. |
| AC-021 | REQ-027, INV-005 | Open a completed direct row and reload its URL. Observe the exact Verifier, usable pipeline and bounded calls. Exercise pass, failure, running, queued, missing definition, node and cursor links, evidence, downloads, approvals, cancellation, refresh, refusal and Back. Verify the first data-bearing transition and no repeat on visual changes. | Removing eager calls leaves an empty first selection or hides a speculative 404. |
| AC-022 | REQ-028 | Open a real completed review by preview and report URL, inspect a finding and feedback, close, pin and return to latest, page members, change scope, refresh and exercise empty history. Match identities and count history, details and feedback separately. | Preview depends on unselected details or silently reloads unchanged history. |
| AC-023 | REQ-029 | Exercise starters, a saved layout, saved empty and denied selection. Save from a dashboard, change and reset it, retry after failure and race a revision. Check persisted results after reload. Delay inventory, fail reads separately, verify independent results, exact links and batch counts with populated and empty Services. | Missing sections reduce reads or failed reads show a healthy summary. |
| AC-024 | REQ-030 | Delay Verify support through first list render and hydration. Page, sort, group, open and refuse a single facet on each board. Compare siblings and request order. Follow a Verifier link. Introduce distinct and repeated arrivals while held, Resume, change scope, pause and leave. | A successful envelope hides a failed facet, or polling replaces a held row. |
| AC-025 | REQ-031, REQ-014 | From two traces sharing a span ID open correlated Logs. Verify only matching records. Switch logs with a late reply and close. Assert list state and read counts. Exercise opposing filters, table controls, export, refusal, both query handoffs and metric paging through Next and Previous. | A span-only filter mixes traces, or an apparently stable list is fetched again. |
| AC-026 | REQ-032 | Hold one Gateway query and observe successful siblings before release. Refuse a panel. Page models and keys with real cursors, set and clear expiration, enter Account and change replica with and without telemetry. Verify changed data, retained scope and absence of unrelated calls. Exercise an actual access change to confirm invalidation. | Eliminating revalidation globally leaves stale permissions or frozen metrics. |
| AC-027 | REQ-033, INV-005 | Through Verify combine typed predicates, facets and a fixed range with matching and excluded records on multiple pages, including unfinished rows and a second tenant. Include a newer unselected result and a row without a result. Compare IDs, chart totals, groups and facets against seeded truth. Keep the last applied population on invalid edits. An invalid incoming URL must issue no dependent read. Exercise empty results, Clear, Live, copied URLs, reload and Back. Reject malformed, unknown, unauthorized and multi-statement input before dependent reads. | Client filtering passes page one, excludes unfinished rows, or silently falls back to unfiltered data. |
| AC-028 | REQ-034 | Exercise the milestone destinations, active state, static tenant identity, Account-only switching with one, multiple and expired sessions, no enumeration outside Account, viewer changes, sign-out, shortcuts, login methods, errors and return URL. Follow links from RUM, Logs and execution. Exercise repeated spans, missing parents and cycles without losing selection or inventing edges. Compare real captures and computed typography and geometry with each applicable reference. Record differences and maintainer disposition before expanding. | A static mock, missing graph, cached viewer history or unreviewed layout passes a typecheck. |

## Decisions by scope

Revision 4 covers only the decisions applicable to REQ-034. The later
product decisions remain outside this approval.

1. The shell lists only destinations with a route today. The design's
   environment switch, Services rail entry, Docs link, Tables and Saved are
   left out (Scope, REQ-002, REQ-003). Verifiers is kept as the Cards
   inventory filtered to kind Verifier. REQ-023 keeps later additions to one
   list entry. Decided by the maintainer on 2026-12-15.
2. Sibling groups form at five or more (REQ-017 h), the number Sentry's
   autogroup uses; the design set none. Recents holds five (REQ-005).
3. The Workspace overview costs at most 11 requests, not the eight the design
   estimated, and omits secret counts and per-deployment usage (REQ-020).
4. `observe?trace=` stops opening a trace and gets no redirect (REQ-014), under
   the repository rule against compatibility routes.
5. The refactor covers the entire UI: every tenant page, every platform
   console page and the signed-out pages (REQ-008, REQ-013). Pages the study
   did not draw follow the drawn page of the same type. Required by the
   maintainer on 2026-12-15; it replaces the design's constraints line that
   left the platform console and authentication pages out.
6. The trace page and Workspace overview reuse existing server reads, so
   their proof is the request and statement count at two sizes (AC-016), with
   no new EXPLAIN test. The Pull requests list owes both (AC-019).
7. Thread appears only where the selected record returns a recorded
   relationship, which today is the span inspector (REQ-015). The design
   says every inspector ends with it.
8. A rail entry navigates to its product's first destination (REQ-002). The
   design's shell table says it changes the sidebar only; its decisions say
   the rail opens tenant-wide data.
9. There is no Govern product. Workspace administration stays under one
   Settings entry at the foot of the rail, with Account and Workspace
   headings, opening on the Workspace overview. This follows Sentry, Inngest,
   Linear and Datadog and reverses the design's Govern decision. Decided by
   the maintainer on 2026-12-15. The new paths are
   `observe/traces/:traceId` and `pulls`; every other URL stays.
10. Review is code review as its own view: the pull request page becomes
    the code review page with feedback (REQ-024), and Review opens on a Pull
    requests list (REQ-025). Required by the maintainer on 2026-12-15. Two
    choices inside it are the spec's and open to change: a row is one review,
    not one pull request, and the list shows no verdict. Both avoid a second
    statement; verdicts live in the verification tables, and one row per pull
    request needs "latest review" paging the table's sort order does not
    serve.

11. The maintainer requested parallel work. Preserve separate evidence for
    the starting spike, repaired routes and combined console. Integrate the
    visual changes with the repaired route owners and rerun AC-020–028 and
    the applicable shell and trace checks. Verify the actual loaded fonts,
    measured geometry, keyboard behavior and read counts on the combined
    candidate. Only that candidate supplies the 24 acceptance captures.
    The old single-task sequence is superseded. The wider refactor remains
    outside these two tasks.
12. Keep the server boundary in
    INV-004. Unlike a stored signal, an execution joins inputs, events and
    results. The server's table predicate validator cannot validate the
    combined row. For Verify only, the shared UI query owner must accept
    only the restricted grammar in REQ-033, resolve identifiers against
    that projection, validate types and bind literal values. Never insert
    raw input into SQL or accept a replacement query. Every resulting
    query retains server-side authorization and validation for all sources.
    Other signals keep the existing server validator. This costs a shared
    execution-specific grammar check and avoids changing public APIs.
    Extending the server validator instead would require revising INV-004
    and the affected surface contracts before planning.

## Revision history

- 4, 2026-12-16. Approved Account-only switching at the spike milestone.
  Keep identity visible and existing read budgets. No later sidebar
  discovery contract is approved by this exception.

- 3, 2026-12-16: split the intermediate milestone into two independent
  tasks with a combined acceptance check. Preserve the current three-source
  Verify query and apply decision 12 without waiting for engine changes.

- 2, 2026-12-15: draft for approval. Added the migration repairs, mandatory
  Verify WHERE, the intermediate spike and measured read baselines.

- 1, 2026-12-15: first draft from the finalized design.
