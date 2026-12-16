# Wyrd platform console

Status: finalized

## Spike scope update · 2026-12-16

The [migration audit](react-runtime-audit.md) and maintainer's follow-up
supersede the original study on sequencing and spike coverage. Keep the
existing spike. Repair the audited workflows and add editable Verify WHERE
in parallel with matching the five approved dark renders and deriving
login, light mode and 1280px layouts. The current Verify population still
joins input, events and results. Execution detail loads by selection.
Compare the integrated host against the isolated repairs and the visual
references. Review it before expanding to other pages. Follow the
[specification](../spec.md) for milestone destinations, Settings in place
of Govern and approval of the companion login reference. At the spike checkpoint show a static tenant identity and keep switching
in Account. Defer a searchable sidebar switch and its read budget to the
wider refactor. No engine work
is part of this milestone.

Approved by the maintainer on 2026-12-16: the [tenant sign-in
companion](login.html). It is a derived reference, not an original: the
study's type, planes, rules, radii and control states applied to the
current tenant-login fields, methods and wording, in light and dark. It
draws method selection, password, SSO, pending, recovery and error states
without navigation or a raised panel, and governs tenant login composition
for this milestone.

## Problem

A maintainer heard that Wyrd offers the breadth of a platform but does not look like one. Dense controls, repeated headings and competing identifiers make it hard to see the current scope, the selected object and the cause of a failure. Each product also has to work for a team that uses only that product. The maintainer wants a visual and layout refactor across the tenant UI, with concrete proof on technical screens, and a shell that presents Wyrd as an enterprise platform of connected verticals.

## Desired outcome

At a glance a user can tell which product they are in, what population they are inspecting and what failed. A reviewer sees the exact revision, the finding and the proposed change together. An engineer follows a trace through the selected span and on to its judgment without rebuilding filters. A platform owner sees every vertical and how records hand off between them.

## Constraints and non-goals

Keep the current color scheme, fonts, APIs, authority boundaries, investigative controls and workflows. Every product keeps a direct, independent entry. No new server behavior is assumed; anything that would cost a read or a contract change is marked proposed. This covers the signed-in tenant app in dark mode at desktop width. Authentication, the platform administration plane, light mode and narrow layouts are not designed here. No production changes, plan, specification or approval.

## Proposed architecture and end-to-end flow

### Workstation, rail plus product sidebar

[Open the study](refactor/index.html) (keys [ and ]) · [Verify executions](refactor/verify.png) · [Cards](refactor/cards.png) · [Card detail](refactor/card.png) · [Service](refactor/service.png) · [Audit log](refactor/govern.png) · [Usage](refactor/usage.png) · [Experiment Runs](refactor/experiment.png) · [Compare Runs](refactor/compare.png) · [Gateway Controls](refactor/controls.png) · [People](refactor/people.png) · [Platform Workspaces](refactor/workspaces.png) · [Workspace overview](refactor/admin.png) · [Trace graph](refactor/tracegraph.png) · [Traces](refactor/traces.png) · [Trace detail](refactor/trace.png) · [Verification execution](refactor/execution.png) · [Code review](refactor/review.png) · [Query](refactor/query.png) · [Gateway deployments](refactor/gateway.png) · [Platform and shell anatomy](refactor/platform.png)

The maintainer asked for a premium, information-dense workstation: restrained type, dark surfaces, panes, contextual inspectors, and no SaaS-dashboard cards, large headings, gradients, decorative badges or needless borders, drawing on Inngest, Sentry and Linear. They also asked for a shell that presents Wyrd as an enterprise offering with many connected verticals. The maintainer chose this rail-plus-sidebar shell over the single grouped sidebar. The independent-products contract, navigation contract and ownership rules in prior studies carry forward unchanged.

**Shell.** Four fixed regions, edge to edge, divided by one-pixel hairlines with no inset frame.

| Region | Size | Holds |
|---|---|---|
| Product rail | 52px | The mark, eight products as icon over label, then Services, Settings and identity. Selecting a product changes the sidebar only. |
| Product sidebar | 212px | Tenant and environment switch, Jump to (⌘K), the active product's destinations, session recents. |
| Work area | rest | A 40px location row (breadcrumb, removable scope chip, time, actions), then panes: one dominant pane, an optional facet rail or navigator at 184–296px on its left, an inspector at 284–384px on its right. |
| Status line | 24px | Population, selection and the keys that work on this page. No decoration. |

Products: Registry (Services, Cards, Experiments), Verify (Executions, Verifiers), Review (Pull requests, Repositories), Observe (Overview, Traces, Logs, Metrics, Browser, Dashboards), Gateway (Overview, Deployments, Controls, Pricing), Bifrost (Query, Tables, Saved), Govern (Overview, Audit log, People, Roles, Service accounts, Secrets, Usage). These are navigation headings over existing routes, not new contracts or Card kinds. Review and Govern are new groupings: today pull requests sit under Repositories and the Govern destinations sit under Settings.

**The inspector is for a selection, not for the page.** A right pane appears only where the page is a list or tree and the pane shows the content of the selected item: the span in Trace detail, the finding's feedback in Code review, the row in Query, the deployment in Gateway, the decision in Audit log. A page about one record (Card, Service, Verification execution, Usage) has no right pane; its facts sit in the header strip and its relationships in the body. Lists (Traces, Verify, Cards) have no pane; the earlier peek panes repeated the row and are withdrawn. On pages without an inspector, Thread reduces to the header links that exist today (Open in Observe, Results in Verify).

**Waterfall.** Compared the host's `LiveTraceWaterfall` (28px rows, 9px bars, a Service column, a Duration column at the far right, tree connectors, child-count toggle, crosshair, 56/44 draggable split) with Sentry source, Inngest source ([TimelineBar](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/RunDetailsV4/TimelineBar.tsx), [TimeBrush](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/RunDetailsV4/TimeBrush.tsx), [README](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/RunDetailsV4/README.md)), Datadog and Logfire documentation (their interfaces are closed source), and brand/DESIGN.md. Keep: service colour from the series tokens, the end-capped line for an open parent, connectors, the count toggle, the crosshair and the draggable split. Recommended changes, all client-side over the spans already loaded:

| Change | Why | Source |
|---|---|---|
| Put the duration beside its bar and drop the far-right Duration column | The eye reads bar and number together; the column forces a 400px jump | Sentry `computeSpanTextPlacement` |
| Replace the Service column with a service label on the row where the service changes | A column that repeats one value on most rows; the label keeps colour from being the only signal, as DESIGN.md requires | Datadog colours by service with no column |
| 26px rows with a 12px bar for leaf spans | 9px bars are hard to hit and to compare | Sentry 24px row and 16px bar; Inngest 28px row and 16px bar |
| Token count at the right of a model-call row, summed (∑) on its parent | The cost of an agent step is visible without opening it. Deferred: it needs token columns on the waterfall statement | Logfire token badge |
| Search highlights matches in the tree instead of flattening it | A match without its parents loses the context that explains it | Datadog and Sentry |
| Arrow keys: up and down move, left and right collapse and expand | Today only Enter is handled | Sentry shortcuts |
| A minimap above the axis that brushes to zoom, with Inngest's rules: bars outside the window are hidden, bars crossing it are clipped, and a reset control appears once zoomed | Long agent traces have many sub-millisecond spans | Inngest TimeBrush, Datadog minimap |
| A hover card on the bar with duration and exact start and end times | The crosshair gives one instant; comparing two spans needs both ends | Inngest TimelineBar hover card |
| Span events drawn as 5px dots on the bar at their time | An exception is visible where it happened without opening the span. Deferred: it needs span events on the waterfall statement | Inngest bar markers, Sentry icons on the bar |
| Collapse repeated sibling calls into one row with a count and one segment per call | Agent loops repeat the same tool or model call | Sentry sibling autogroup |

Not adopted: Inngest's colour by run status and its duration beside the name (Wyrd traces cross services, and the name cell already carries the service label and token count); Inngest's compound queue-and-execution bars (the Gateway span already has child spans for those phases); Datadog's flame graph and span list (the tree tab and the new graph tab cover them), and Sentry's colour by operation (Wyrd's question is which service, and the series tokens are already assigned to it). The mock draws the first four, including the deferred token count; the rest are behaviour. Checked: `waterfallQuery` in `packages/ui/src/lib/observe.ts` selects only span id, parent id, name, service, start, duration and status. The token count and the event dots therefore need more columns on that one statement. They are deferred with the other read changes; the other eight need no read change and are accepted for the first change.

**Thread is the interconnection.** Every inspector ends with the same list: Declared, Observed, Called, Judged, Retained. Each row names the exact record and the product that owns it, and opens that product with the scope chip and fixed time range applied. It reuses the Evidence Thread glyphs and rules from brand/DESIGN.md: a rule joins only a relationship the server recorded, a missing relationship breaks the line, and nothing is inferred from a name or a nearby time. This is what makes eight products read as one platform without a shared dashboard.

**Visual system.** Every colour is an existing palette.json dark token; no palette change is proposed. The five planes are bg (window and rail), nav-surface (sidebar and inspector), surface (work), surface-2 (inputs) and surface-hover (hover and selection). Hairlines are border-soft and border. DM Sans 13px body, 12.5px controls, 11.5px labels in sentence case, one 17px title per page. JetBrains Mono only for ids, times, measurements and code. Rows are 30px in tables, 26px in the waterfall, 28px in navigation. Grouping comes from plane changes and hairlines. Status is always a glyph plus a word. Severity is a 3px bar plus a word. Selection is a plane change plus a 2px declare edge. Controls use a 4px radius.

**Pages.** Every label, column, tab and enum below exists in the host today unless marked proposed.

| Page | Composition | Proposed beyond today |
|---|---|---|
| Traces | WHERE token bar, three brushable charts, facet rail, traces/spans table with an inline duration bar. | Nothing. The peek pane was withdrawn. |
| Trace detail | A page, not a full-screen dialog. Minimap, 26px waterfall, span inspector with Messages, Attributes, Events, Exception, Raw and the existing footer actions. | Inspector docks right or below. Opens on trace context; the mock shows a selected span to exercise the inspector. "Wyrd lineage" renders as Thread. |
| Verification execution | Header facts, then Pipeline as a node list with a shared time axis, the selected node's Judgment in the centre, execution facts in the header strip and no right pane. | The node list is an alternative rendering of VerifierGraph, which stays one click away. Evidence shows the citation excerpt with its locator inline. |
| Code review | Severity filter row, findings navigator by file, finding with retained source and suggested change, feedback in the inspector. | Feedback keys c, x, n. Nothing else is new. |
| Query | Schema tree, tabbed editor, results grid, Details in the inspector. | Multiple query tabs. Thread on a selected row, offered only for a column the server marks as a Card reference. Both need a contract decision before spec. |
| Gateway deployments | The existing six columns plus Requests, Failed, p95 and Known cost, with adapter, credential, controls and fallback in the inspector. Read-only, as today. | The four usage columns reuse the Overview "By deployment and model" read summed per deployment: one statement for the page, not one per row. |
| Verify executions | The existing filter box, two stacked charts, Status and Verdict facets with the seven add-on facets, Group by, and the Time, Verifier, Card, Run, Status, Verdict table. Glyph-and-word status replaces boxed badges. | The Service column is hidden while a Service scope chip is applied. The peek pane was withdrawn. |
| Cards | Kind navigator, name filter, status and Prerelease controls, one row per version. | Nothing. The peek pane was withdrawn. |
| Card detail | Kind, name, version switch and status in the header; Overview, Files, YAML; server-derived Relationships, the Prompt and Metadata in the body. No right pane. | Nothing. |
| Service | The Card detail frame with Overview, Charts, Versions, Files, YAML; deployment facts as a strip; Components as Entry → Agents → Components; the Verification bindings table. No right pane. | Nothing. |
| Audit log | WHERE bar, Outcome, Principal kind and Operation facets, a Time, Principal, Operation, Resource, Outcome table, the permission decision in the inspector. | The whole page. It needs a bounded, paged read over `bifrost.system.audit_log` with its own budget and permission; a spec decision. |
| Usage | Govern → Usage. The existing page: billing period, Accepted ingress as Chart or Table, By source, Retained storage. | Nothing. |
| Experiment Runs | Registry → Experiments. The Card frame with Runs, Versions, YAML; search, status, selection count, Compare, Columns; one row per Run with a column per metric. No right pane. | Nothing. |
| Compare Runs | Run legend, Differs and Shared strip, one overlaid chart per metric with Step or Elapsed time, Latest metric values with Δ, Parameters, Inputs, outputs and source. | Nothing. |
| Gateway Controls | Limits, Budgets, Fallback and Capture as four sections divided by hairlines, each saving on its own, as today. Budget use is an inline bar. | Nothing. |
| People | Govern → People. Counts strip, Members and Invited, the people table; the selected person (roles, API keys, suspend) in the inspector, which replaces today's drawer. | A link from the person to their Audit log rows. |
| Platform Workspaces | The platform console in the same shell without the product rail: its seven destinations in the sidebar, the Workspaces table with Suspend and Resume. | Nothing. No tenant detail page exists today and none is drawn. |
| Workspace overview | Govern → Overview, where Govern opens. One read-only page for a workspace administrator: Needs attention, Access, Security, LLM Gateway, Usage, Data expiration, Integrations. Every figure links to the page that owns it. | The page is new; its data is not. It composes eight reads that existing Settings pages already make, issued in one wave, a count that does not grow with the workspace. Needs attention lists only states those reads return (budget reached, deployment not admitting, invitation not delivered). |

**What each reference contributed.**

| Source | Observed | Adopted |
|---|---|---|
| Sentry [navigation constants](https://github.com/getsentry/sentry/blob/c0423bd18878239ee93c4b86084435ef51bf36ad/static/app/views/navigation/constants.tsx#L9-L23) | 74px primary rail of icon over label, 190px resizable secondary sidebar, 49px header. | Rail plus product sidebar at 52 and 212. Sentry's stated reason for the change was that one sidebar was cramped and would not scale to new products ([changelog](https://sentry.io/changelog/new-nav-issue-views-ga)). |
| Sentry [trace preferences](https://github.com/getsentry/sentry/blob/c0423bd18878239ee93c4b86084435ef51bf36ad/static/app/views/performance/traceDetails/traceState/tracePreferences.tsx#L52-L69) and [trace rows](https://github.com/getsentry/sentry/blob/c0423bd18878239ee93c4b86084435ef51bf36ad/static/app/views/performance/traceDetails/trace.tsx#L1253-L1260) | 24px virtualized rows, a draggable list/timeline divider, a drawer that docks left, right or bottom. | 26px rows, a resizable inspector with a dock toggle. |
| Sentry [issue layout](https://github.com/getsentry/sentry/blob/c0423bd18878239ee93c4b86084435ef51bf36ad/static/app/views/issueDetails/groupDetailsLayout.tsx#L31-L45) | Content beside a 325px sidebar of collapsible sections. | Inspector sections separated by a hairline, each with one small heading. |
| Sentry [query builder](https://github.com/getsentry/sentry/blob/c0423bd18878239ee93c4b86084435ef51bf36ad/static/app/components/searchQueryBuilder/index.tsx#L433-L441) | A 36px token bar with 24px filter tokens above charts and tables. | Applied WHERE predicates render as 20px tokens inside the existing input. The grammar stays Wyrd's SQL predicate. |
| Inngest [RunDetailsV4](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/RunDetailsV4/RunDetailsV4.tsx#L295-L385) and [timing](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/RunDetailsV4/utils/timing.ts#L9-L27) | A 55/45 draggable split, 28px timeline rows, a sticky pane that shows the run until a step is selected. | The execution node list with a shared time axis and a detail pane that follows selection. |
| Inngest [Insights tabs](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/apps/dashboard/src/components/Insights/InsightsTabManager/InsightsTabPanel.tsx#L49-L92) | Query tabs, a vertical editor/results split, a right helper panel. | Query tabs, editor above results, Details in the inspector. |
| Inngest [Table](https://github.com/inngest/inngest/blob/f2ab3eb50e2db58d1833b1c07e40a70d1775ad2f/ui/packages/components/src/Table/Table.tsx#L122-L130) | 42px rows, 32px compact. | 30px rows. Wyrd's lists are investigation tables, so density wins. |
| Linear [redesign notes](https://linear.app/now/how-we-redesigned-the-linear-ui) | Filters and display options in the header, meta properties in a side panel, peek on Space. | The location row, the inspector as the home of properties. Peek was drawn and withdrawn. Linear has no public repository; this is from their writing. |

**Why this shell for an enterprise platform.** Vendor documentation shows four shell types. A single grouped sidebar ([Datadog](https://www.datadoghq.com/blog/datadog-navigation-redesign/), [Databricks](https://www.databricks.com/blog/find-what-you-seek-new-navigation-ui), Snowsight) lists everything and grows long. A rail plus product sidebar (Sentry) gives each product a direct entry and room for its own destinations. A sidebar that swaps with scope ([GitLab](https://docs.gitlab.com/tutorials/left_sidebar/), [Cloudflare](https://developers.cloudflare.com/fundamentals/concepts/accounts-and-zones/), [Vercel](https://vercel.com/changelog/new-dashboard-navigation-available)) hides what is outside the scope. A dock with typed hand-off ([Dynatrace intents](https://developer.dynatrace.com/develop/intents/about-intents)) passes entity, query and timeframe between apps. Wyrd has eight verticals and each must work alone, so the rail fits. Wyrd's differentiator is the recorded link between them, so it borrows the typed hand-off as Thread and the scope chip. It does not borrow the scope-swapping sidebar, because a Service is not an authorization boundary and unattributed telemetry must stay reachable. [Grafana correlations](https://grafana.com/docs/grafana/latest/administration/correlations/) and [Datadog's trace tabs](https://docs.datadoghq.com/tracing/trace_explorer/trace_view/) are the two other documented ways to link records; Thread is closer to the first, with the server rather than an admin rule deciding what is related.

**Cost.** The shell, Thread and status line add no HTTP request, statement or wave. Thread renders only fields the opened record already returns; a relationship the record does not carry is shown as missing, and adding it is a contract decision. Everything that costs a read or a contract change is listed as deferred under Scope. The Workspace overview composes reads the Settings pages already make; the spec pins their exact count, which must not grow with workspace size.

**Proof and limits.** Chrome rendered all twenty views at 1440×900 with no script errors and no overflowing header, toolbar or title row. This is a static dark desktop study with fixture data. Only view switching works. Light mode, widths below 1440px, keyboard behaviour, resizing and docking are described, not built. Volumes, ids, model names and prices are invented. No usability or performance result is implied.

## Evidence and rationale

The page inventory behind the mockups came from the host routes and components for Observe, Verify, repositories, Query and Gateway settings; the Sentry and Inngest facts came from source at the pinned commits linked above; the shell comparison came from vendor documentation. Prior studies keep the earlier evidence, including the current-versus-proposed component captures.

## Decisions and alternatives

Amended by the maintainer on 2026-12-15, after finalization: Govern is not a product. Workspace administration stays under one Settings entry at the foot of the rail, opening on the Workspace overview, following Sentry, Inngest, Linear and Datadog; the rail has seven products. Verifiers is the Cards inventory filtered to kind Verifier. The environment switch is dropped; Services and Docs are left out until they exist. The refactor covers the entire UI: every tenant page, every platform console page and the signed-out pages; the constraints line above that leaves the platform console and authentication out no longer applies. Review is code review as its own view, opening on a Pull requests list. Where the text below or the study still shows Govern, [the spec](../spec.md) governs.

Decided by the maintainer: the rail plus product sidebar is the shell, and colours stay on the existing dark palette. Resources and Operations as groupings were rejected earlier. Also decided: Govern is a product on the rail; rail navigation opens tenant-wide data and the Service chip is carried only by Thread and Service links. Also decided: the trace graph tab is included; the inspector appears only for a selection; trace detail is a page with its own URL and replaces the full-screen dialog; the eight client-side waterfall changes are accepted; a workspace administrator gets one overview page under Govern; radius stays at the brand's 2px.

Alternatives kept for reference:

- Single grouped sidebar with an inset frame, with its decision record. Its argument is that the evidence views already need three working panes, so a second navigation column costs width. Not chosen. Its route, state and responsive notes remain useful input where they do not depend on the shell.
- Neutral graphite planes. Drawn first, then withdrawn because it required a palette change.
- Earlier studies: one workstation with a grouped sidebar, three alternative starting points, the dark comparison viewer and the managed-services preview.

## Standards conflicts

Maintainer disposition: revise both. The revision is input to a later update of brand/DESIGN.md by its owner; that file is unchanged and this design does not edit it.

| Rule | Source | Revision |
|---|---|---|
| One full-height sidebar owns the mark, destinations, Settings and identity | brand/DESIGN.md, Workbench composition | A 52px product rail plus a 212px product sidebar, a location row and a status line. |
| Sidebar lists Home, Cards, Observe, Verify, Query | brand/DESIGN.md, Workbench composition | Eight products: Home, Registry, Verify, Review, Observe, Gateway, Bifrost, Govern. Routes and permissions stay where they are unless the spec moves them. |

## Scope

First change, no server work: the shell, the pane rule, page composition for every page drawn, trace detail as a page, the trace graph tab, the eight client-side waterfall changes, and the Workspace overview built from existing reads.

Deferred, each needing a read or contract decision of its own: the Audit log page; Gateway usage columns on Deployments; Query tabs and row Thread; token counts on model-call rows and event dots on bars. The last two add columns to the single waterfall statement. Token columns are null except on spans carrying gen_ai attributes; event dots apply to any span with events.

## Open questions

None that would change the design. Unproven in the study and carried to the spec as acceptance checks: light mode, widths below 1440px, and keyboard behaviour.

## Handoff

The workstation changes the shell and page composition. The palette, queries, routes, URL codecs, permissions, facets, enums and every existing control carry forward. Compare it against the current host on the journey Home → Verify → execution → trace → exact Card → original list at 1440 and 1280 CSS pixels, including keyboard navigation, long names and sparse data, and confirm request and statement counts are unchanged at two population sizes.

What changes for a user: Govern opens on the Workspace overview; every product has a rail entry and its own sidebar; a list row opens a page with its own URL, including trace detail; a right pane appears only for a selected item; the waterfall reads duration beside the bar and gains a graph tab. What a reviewer observes unchanged: every existing control, filter, enum and permission on each page, and the request and statement count of every existing read.

Left to implementation: component boundaries inside the host, how the rail and sidebar share route state, resize and dock persistence, and the graph layout routine.

Finalized by the maintainer on 2026-12-15. This makes the design ready for specification. It does not approve implementation, a production change, new storage or the brand/DESIGN.md revision, which the spec must carry.

## Combined spike visual comparison

Captured 2026-12-16 on ad503329d from `mise run dev:full`, tenant `dev`,
900px height, 100% zoom, after fonts (DM Sans 400/500/600, Caprasimo,
JetBrains Mono) and data settled. Each 1440 dark signed-in capture pairs
with its approved render in `refactor/`; the login pair uses the approved
companion. Every other capture is derived from `refactor/workstation.css`
and the companion. Root type is DM Sans 16px, mono JetBrains Mono 11px
throughout.

| Capture | Route, data | Reference | Body type | Rail / footer px | Overflow | Differences · disposition |
|---|---|---|---|---|---|---|
| `login-light-1440.png` (light, 1440) | `/t/dev/login`, signed out | `login.html` companion, derived | DM Sans 13px/17.55px | — / — | false | Warning notice, existing Show button and "Signing in…" pending text (no spinner) kept for the existing identity contract · accept |
| `login-dark-1440.png` (dark, 1440) | `/t/dev/login`, signed out | `login.html` companion (paired) | DM Sans 13px/17.55px | — / — | false | Warning notice, existing Show button and "Signing in…" pending text (no spinner) kept for the existing identity contract · accept |
| `login-light-1280.png` (light, 1280) | `/t/dev/login`, signed out | `login.html` companion, derived | DM Sans 13px/17.55px | — / — | false | Warning notice, existing Show button and "Signing in…" pending text (no spinner) kept for the existing identity contract · accept |
| `login-dark-1280.png` (dark, 1280) | `/t/dev/login`, signed out | `login.html` companion, derived | DM Sans 13px/17.55px | — / — | false | Warning notice, existing Show button and "Signing in…" pending text (no spinner) kept for the existing identity contract · accept |
| `verify-light-1440.png` (light, 1440) | `/t/dev/verify?at=<now>`, seeded executions | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `verify-dark-1440.png` (dark, 1440) | `/t/dev/verify?at=<now>`, seeded executions | `refactor/verify.png` (paired) | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `verify-light-1280.png` (light, 1280) | `/t/dev/verify?at=<now>`, seeded executions | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `verify-dark-1280.png` (dark, 1280) | `/t/dev/verify?at=<now>`, seeded executions | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `execution-light-1440.png` (light, 1440) | `/t/dev/verify/executions/<id>`, `follows-policy` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `execution-dark-1440.png` (dark, 1440) | `/t/dev/verify/executions/<id>`, `follows-policy` | `refactor/execution.png` (paired) | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `execution-light-1280.png` (light, 1280) | `/t/dev/verify/executions/<id>`, `follows-policy` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `execution-dark-1280.png` (dark, 1280) | `/t/dev/verify/executions/<id>`, `follows-policy` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `traces-light-1440.png` (light, 1440) | `/t/dev/observe?at=<now>`, seeded traces | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `traces-dark-1440.png` (dark, 1440) | `/t/dev/observe?at=<now>`, seeded traces | `refactor/traces.png` (paired) | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `traces-light-1280.png` (light, 1280) | `/t/dev/observe?at=<now>`, seeded traces | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links) · maintainer review |
| `traces-dark-1280.png` (dark, 1280) | `/t/dev/observe?at=<now>`, seeded traces | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 24 | false | Rail 44 vs study 52px column (44px links); F02 toolbar clear at 1280 (`f02ToolbarClear=true`) · maintainer review |
| `trace-light-1440.png` (light, 1440) | `/t/dev/observe/traces/<trace>?from&to&back`, `POST /ask` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `trace-dark-1440.png` (dark, 1440) | `/t/dev/observe/traces/<trace>?from&to&back`, `POST /ask` | `refactor/trace.png` (paired) | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `trace-light-1280.png` (light, 1280) | `/t/dev/observe/traces/<trace>?from&to&back`, `POST /ask` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `trace-dark-1280.png` (dark, 1280) | `/t/dev/observe/traces/<trace>?from&to&back`, `POST /ask` | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `tracegraph-light-1440.png` (light, 1440) | same trace, Graph view | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `tracegraph-dark-1440.png` (dark, 1440) | same trace, Graph view | `refactor/tracegraph.png` (paired) | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `tracegraph-light-1280.png` (light, 1280) | same trace, Graph view | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |
| `tracegraph-dark-1280.png` (dark, 1280) | same trace, Graph view | derived: study CSS + login companion | DM Sans 13px/17.55px | 44 / 49 | false | Rail 44 vs study 52px column (44px links); footer 49 vs study 24px status line · maintainer review |

Reach check, kept separate: Verify at 390×844 has no horizontal overflow (rail 0, footer 24).

Measured geometry differences for review: the probe reports a 44px rail
where the study grid draws a 52px column with 44px links, and trace and
graph pages report a 49px footer against the study's 24px status line.
Neither is decided; both go to the maintainer review of the combined
host with the browser errors and Service-scope gap recorded in TASK-002.
