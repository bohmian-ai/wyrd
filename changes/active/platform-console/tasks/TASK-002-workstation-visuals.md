---
id: TASK-002
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-009, REQ-010, REQ-012, REQ-013, REQ-014, REQ-015, REQ-016, REQ-017, REQ-023, REQ-034, INV-001, INV-002, INV-003, INV-004, INV-005, AC-001, AC-002, AC-003, AC-004, AC-005, AC-007, AC-009, AC-010, AC-011, AC-012, AC-013, AC-014, AC-016, AC-028]
depends_on: []
---

# Bring the live workstation spike to visual review

Apply these requirements only to [the milestone](../spec.md#migration-repairs-and-intermediate-milestone).
Follow [parallel ownership](../spike-checks.md) from the preserved commit.
Use existing spike data and callbacks immediately. The only design approval
still needed is for the login companion before changing login. Work on
other steps while awaiting it. No platform conversion, full inventory
rollout, new product, brand revision or PR drawer removal.

Use the [study](../design/refactor/index.html), [CSS](../design/refactor/workstation.css)
and linked PNGs together. Record the baseline before editing each page.
Behavior changes below use TDD. Read each step's finding subsections
first. Run the URL characterization in step 9 on the unmodified spike,
the Account control before step 1 edits, both logout paths before step
2 edits and the real graph fixture before adding Graph. Visual edits are measured before/after
in the live browser. Use React act, createRoot and jsdom as in the existing
tenant-layout DOM test. All new selectors are planned. Run each again
after simplifying the owner. Keep a single evidence record per step.

## 1. Navigate the tenant workstation · REQ-001–004, REQ-007, REQ-009–010, REQ-023, AC-001–002, AC-005, AC-007

**Characterize before edits** · Extend `app/routes/tenant-layout.dom.test.tsx` with
`exact Verifier stays current without an inventory filter`. In its
memory router open /t/acme/cards/detail?kind=Verifier&name=check&version=1
directly without visiting inventory. Keep the required CardRef kind.
Return router and container from the mount helper. Query the product
rail and current product navigation separately, replacing the obsolete
Destinations and title selectors. Preserve every existing link assertion
in its correct region (Verify rail, Executions destination).
Require exactly one current rail item Verify and destination Verifiers.
Navigate to an Experiment and plain Cards, then Gateway. Assert their
respective active states and unfiltered rail links. The current kind check should pass. The first failing behavioral
check is step 2. Never use an invalid CardRef to force a failure.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/routes/tenant-layout.dom.test.tsx -t '^exact Verifier stays current without an inventory filter$'
```

**Refactor** · In `app/routes/tenant-layout.tsx` use the exact CardRef
kind for a record and the inventory kind for the list.
Consolidate productOf and products into one ordered descriptor list
with destination matchers. Resolve the most specific destination first.
Keep the current paths and the settings counts owner. Render the same
list in both desktop and narrow navigation.
Use these destinations under `/t/:tenantKey`.

| Product | Icon | Link | Sidebar destinations (label → route under `/t/:tenantKey`) |
|---|---|---|---|
| Home | `Home` | tenant root | none; list the other six products as links |
| Registry | `Layers` | `cards` | Services → `cards` with kind Service; Cards → `cards`; Experiments → `cards` with kind Experiment |
| Verify | `ShieldCheck` | `verify` | Executions → `verify`; Verifiers → `cards` with kind Verifier |
| Review | `GitPullRequest` | `repositories` | Repositories → `repositories` |
| Observe | `Activity` | `observe` | Overview → `observe/overview`; Traces → `observe`; Browser → `rum`; Dashboards → `observe/dashboards` |
| Gateway | `Cpu` | `settings/gateway` | Overview, Deployments, Controls, Pricing → `settings/gateway?tab=overview`, `deployments`, `controls`, `pricing` |
| Bifrost | `Database` | `query` | Query → `query` |
| Settings (foot) | `Settings` | `settings/people` | heading Account: Account → `settings/account`; heading Workspace: People, Roles, Service accounts, Sign-in, Secrets, Integrations, Usage, Data expiration → their existing `settings/*` routes |

Build kind-filtered links with the existing `writeInventory` helper, as the
Experiments link does today.

Which product is current, first match wins:

1. path starts with `settings/gateway` → Gateway;
2. path starts with `settings` → Settings;
3. path starts with `cards` and the resolved kind is `Verifier` → Verify;
4. path starts with `cards` → Registry;
5. `verify` → Verify; `repositories` → Review; `observe` or `rum` → Observe;
   `query` → Bifrost; otherwise Home.

The current product's rail entry and the matching sidebar destination carry
`aria-current="page"`, shown as `--surface-hover` plus a 2px `--declare` left
edge. Logs and Metrics are views inside the Traces page today and get no
sidebar row in the spike.

**Visual baseline → edit → check** · With `mise run dev:full` enter
/t/dev/login and open Verify. Inspect root, body, table and identifier
computed styles after document.fonts.ready. Check actual loaded faces
in browser font inspection, including weights. Keep app/root.tsx's
fontsource imports and theme bootstrap. Correct the cascade in app/app.css
and inherited host controls to DM Sans 13px/1.35, −0.005em tracking and
tabular figures. Use JetBrains Mono on IDs, SQL and machine values.
Apply study weights and sizes per element. Keep both palettes. Remove
conflicting body resets, extra borders, raised cards and boxed statuses.
Use 1px dividers, 2px radii, 28px nav, 30px data rows, glyph and status
word, severity word and 3px bar, selected surface with 2px edge.

Keep `app/components/Shell.tsx::ShellFrame` and OWN_FRAME. Place one
52px rail beside the 212px sidebar and flexible work area. Extend the
24px status row beneath sidebar and work area. Put breadcrumb, chip, time
and actions in the 40px location row. Use the page's real loaded count,
returned total if available, selection and working shortcuts. Allow
content panes to shrink and scroll internally. Fold rail and sidebar
into one accessible toggle at narrow widths. Escape closes and returns
focus. Keep Jump to, theme, Account and sign-out. Render the current
tenant name from tenant-layout's existing loader as static text. At
390px put it beside the closed navigation toggle. No shell switch,
session enumeration, cookie inference or change to Account discovery.

**Refactor and verify** · Remove duplicated destinations and nested frames.
Repeat the full tenant-layout file. In Chromium exercise every listed link,
record page and keyboard shortcut. At both desktop widths and 390px check
empty lists and 60-character names, no horizontal document overflow,
overlap or inaccessible text. Tab in visual order, verify visible focus
and both themes. Compare dimensions to the study, including the status
line under the sidebar. No navigation label, count or theme fetch.

### Account-only switching · FIND-TASK-002-1

**Characterize before step 1 edits** · Append this case to
`app/lib/board.integration.test.ts`. Start with only the A human login
from humanInA. At desktop and 390px with navigation closed require the
current tenant visible as text, no shell switch, one selected session
lookup and zero unscoped session enumerations on Home. In Account expect
one enumeration and no Switch workspace form with one session. Add B via
the existing API-key sign-in, reload A and repeat Home checks. Open A
in a second tab. From A's Account click B. Require the protected
Account POST with intent=switch and tenantKey=B, B Home and unchanged
A identity and URL in the other tab.

Keep A’s Account form open in the original context. Initialize an
isolated Chromium context from the original storageState in memory
only. In that copy sign out of B through Account, await B login and
close the copy. In the original require B's cookie still present by
name only. Never log or persist session material. A second tab alone
would remove that cookie and bypass server validation.

Mark recordingProxy after revocation. On this branch capture reply.statusCode
on the existing Upstream entry in the forward callback. At integration
use TASK-001's same field, not a second recorder. Submit the original
A form's B choice. Observe the upstream selected GET
`/auth/browser/session?tenant=<B.key>` during the action before the
redirect. Require 401 on that GET, B cookie deletion, navigation to B
login without B records, A still authenticated and no B choice on A
Account reload. An absent-cookie redirect with zero selected B reads
fails. Keep origin checks and the ordinary live switch as controls.

Pair this with the actual database expiry test below. Revocation
and expiry reach the same rejected session lookup. Only the Rust
control advances past the deadline. Do not report browser revocation
as independently exercising the database clock.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable)"'
```

Never alter
the origin or session guards. Do not add a shell lookup for this case.

```sh
WYRD_UI_BOARD_FILTER='^only Account switches live workspaces$' mise run test:board:ui
```

Fix only failing presentation in tenant-layout. Preserve the existing
tenant-settings-account action and browserSessions.switch. Rerun this
selector and the Home/Account document control after integration.

**Evidence · 2026-12-16, ad503329d · combined milestone** · The selector
`^only Account switches live workspaces$` passes inside the combined
`mise run test:board:ui` run (29/29), including one selected session
lookup and zero unscoped enumerations on Home. Rust Postgres controls:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable)"'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count)"'
```

| Test | Result |
|---|---|
| `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` | PASS (2.500s) |
| `pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count` | PASS (2.774s) |

The first is the only check that advances the database expiry clock;
browser revocation is not claimed as exercising it.

## 2. Return to a recent record · REQ-005, INV-003, AC-003

**RED** · In the same file add `recent follows viewer tenant and record`.
Visit six distinct records, revisit one execution with a new node and one
trace with another span. Require five newest distinct labeled links and
the updated destinations. Switch A → B → A, change viewer in A and sign
out then in. Observe every render. Today tenant-only storage can expose
another viewer's entries. Empty means no heading.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/routes/tenant-layout.dom.test.tsx -t '^recent follows viewer tenant and record$'
```

**GREEN and verify** · Use tenant-layout loader's authenticated
session.principalId and tenant key, never credentials or display names.
Partition sessionStorage by both and render only the active key. Replace
the existing Recent effect's path labels with recognized record names
from loaded route data via useMatches. Key by tenant-relative path plus identity query fields (Card
kind/name/version, repository_id for pulls, run ID for Run routes).
Exclude selection, tabs, filters and cursors from that key. For one record
retain the last full same-tenant href including query, move to front and
trim to five. Admit only successfully opened record routes from REQ-003.
Explain Recent as previously opened records in this tab. Clear the entire
Recent namespace on sign-out. Ignore malformed entries and unavailable
storage without crashing or leaking the prior scope. Remove tenant-only
fallback. Repeat with reload and another viewer sharing a display name.
Compare proxy counts before and after. No label request.

### Sign out through either form · FIND-TASK-002-2

**RED before changing Recent** · Append this authenticated board test.
In humanInA open one real execution per tenant and return to A. Use
Account switching to show each retained entry in turn without signing
out. Run separate trials for the identity menu's Sign out and Account's
Session form. Both must POST intent=logout to A's Account. Follow the
redirect and re-enter as the same A user in the same tab. Before opening
any new record require no Recent heading in A or after switching to the
still-live B. A shell-only clear leaves the Account trial stale today.

```sh
WYRD_UI_BOARD_FILTER='^either sign out clears all tab recents$' mise run test:board:ui
```

**GREEN and repeat** · In the common mounted tenant-layout observe both
React Router form submissions via useNavigation, matching POST to this
tenant's Account with intent=logout. Clear tab Recent storage and state
before the redirect and suppress re-adding the outgoing record during
that navigation. Do not touch other sessionStorage keys. Ordinary switches
must retain both scopes. Keep the single server logout action. Recheck
both forms and the viewer-change DOM test after simplifying the effect.

## 3. Investigate Verify and Traces · REQ-006–007, REQ-010, REQ-012–013, AC-004–005, AC-009–010

**Visual characterization** · Open the same fixed range and populated
Service in [Verify](../design/refactor/verify.png) and
[Traces](../design/refactor/traces.png) on the running spike. Record
current column visibility, URL, row ID, filters, actions, totals and
geometry. Run the existing board file before and after layout changes.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/board.dom.test.tsx
```

**RED** · Append `service scope hides only the Verify service column`
to `app/lib/board.integration.test.ts`. Use the exact Service href shape from
`app/components/cards/KindViews.tsx` with service_name, from and to.
The board fixture creates Prompt executions, so first verify chip removal
and absence of a Service column with an empty match. After removal
require a populated page with a visible Service header. The real host
must also prove suppression on nonempty matches. In the populated dev:full
host also follow a real Service’s Verify link with attributed rows,
retain an independent filter and fixed window, assert matching rows,
named chip and absent Service column. Remove the chip by keyboard. Require
only that constraint removed, column restored and unfiltered rail URL.
Compare the result to direct rail entry. A cosmetic chip fails.

```sh
WYRD_UI_BOARD_FILTER='^service scope hides only the Verify service column$' mise run test:board:ui
```

**GREEN and verify** · Compose tenant-verify and tenant-observe with
ShellFrame tools and status. Derive chip and visible columns from the
existing Service filter. Call existing filter removal and preserve saved
column choices. Use a single toolbar with editor, removable filters and
Clear. On this branch keep the real controls, then use TASK-001's working
WHERE editor in the combined version. Match Verify's two adjacent charts,
facet rail and dense status/verdict table. For Traces use the contiguous
chart strip and 196px facet pane beside table tools and rows. Keep
Logs and Metrics reachable. Use LiveRecordTable in RecordTable.tsx,
no right pane or duplicate title/instruction row. Remove competing
padding and repeat both checks. Exercise brush/reset, grouping, sort,
columns, filters, Live, paging, errors and empty rows. No eager requests
to fill reference facets. Count only real rows and totals.

## 4. Inspect an execution · REQ-012–013, AC-009–010, AC-016

**Characterize first** · In `app/components/verify/VerificationExecution.dom.test.tsx`
add `pipeline uses one time scale and keeps selection across graph`.
Mount VerificationExecution with completed steps of 10 and 20ms,
an untimed requirement and input. Check a common zero origin, widths
in ratio 1:2 and no invented bars. Select by keyboard, switch to graph
and back. Require the same selected node and inline evidence, one title
and no duplicate list. Preserve today's duration scale. No offset data
is needed. If an interaction fails, record that failure before fixing it.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/components/verify/VerificationExecution.dom.test.tsx -t '^pipeline uses one time scale and keeps selection across graph$'
```

**Edit and verify** · Follow [execution](../design/refactor/execution.png).
In tenant-verify-execution and components/verify/VerificationExecution
place the Verifier title, judging context, facts strip, actions and tabs
above the grouped list. Reuse durations and longest from completed.steps.
Index step kinds, requirement rows and attempts once per changed result.
Remove per-row find scans and guard zero extent. Build and render
only the active pipeline or VerifierGraph. Use existing selection props
and detail actions. Place selected evidence and citations in the body.
Remove repeating side content. Rerun with untimed compact, running, empty and failed
records. Check compact data after integration, graph/layout, review,
provenance, downloads and actions. Never fetch timings for presentation.

## 5. Inspect a trace · REQ-014–015, AC-011–012

**RED** · In `app/components/TraceWaterfall.dom.test.tsx` add
`trace inspector follows selection and keeps dock`. Mount LiveTraceWaterfall
with selectFirst false. Require trace facts, then select a span with partial
relationships. Dock below, resize and change span. Verify geometry stays,
Thread changes and missing relationships have no link. Today docking
and the required Thread presentation are incomplete.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/components/TraceWaterfall.dom.test.tsx -t '^trace inspector follows selection and keeps dock$'
```

**GREEN and verify** · Compose tenant-observe-trace and LiveTraceWaterfall
as [trace](../design/refactor/trace.png). Keep URL selection with the
route. Keep dock direction and separate width/height in the mounted trace
owner, outside tab and span subtrees. Extend paneWidth's split to both
axes with pointer and keyboard resizing clamped within the container.
Supply trace facts through the route's detail prop without selection.
In the test rerender with the new selectedSpanId and its detail after
each callback as the host does. Show current detail with selection,
retaining tabs, footer actions, copy and Logs. Recompose Wyrd lineage
as Thread only for recorded relationships. Order Declared, Observed,
Called, Judged, Retained. Show exact record and product or missing.
Carry the relationship's own Service and trace's fixed bounds via
existing link builders. In `app/components/RecordDetail.tsx::LiveRecordDetail` read the
returned span row and its attributes before display filtering. Resolve
Declared through exact subject_kind/name/version via Card detail,
Observed through each returned links[] trace_id/span_id pair via
Observe, never the selected row’s own IDs. Use only a Service actually
named by that link. The current spans schema supplies no typed Called,
Judged or Retained target. Show them as missing. Do not turn arbitrary
attributes into destinations. Only use typed fields actually present
and supported by the destination codec. Never use raw attribute SQL.
Absent identifiers, an isolated UID without a complete CardRef, arbitrary
wyrd.* strings and unsupported targets cannot produce a link. Keep raw
attributes available. With no resolvable relationships omit Thread.
Test exact Card, related span and absent other roles. Never infer a link
from timing or a model name. Remove redundant
pane headings. Rerun with no relationships, failed detail, unknown trace,
reload and Back. Check RUM, execution, Logs and Thread in combination.

## 6. Read a waterfall and tree · REQ-017, AC-014

**RED → GREEN** · In the same trace DOM file use one planned test per row
named `waterfall a` through `waterfall h`. Use fixed 0–100ms bounds, a
root, nested same and different Services, 0.01ms leaf and repeated sibling
calls. Supply known rectangles for pointer tests. For each row run the
selector with its letter first, implement only that row in LiveTraceWaterfall
and repeat. Keep already working behavior as characterization.

```sh
for letter in a b c d e f g h; do
  mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/components/TraceWaterfall.dom.test.tsx -t "^waterfall $letter$" || break
done
```

| Case and observable failure control | Implementation |
|---|---|
| a. Duration adjacent to each bar, no Duration header | Put the value at the bar end, flip inward near an edge. |
| b. Root and changed Service only, no Service header | Compare with indexed parent and label beside name. |
| c. Row 26px, leaf 12px, tiny bar visible at 2px | Change row and bar geometry together including connector offsets. Verify rendered dimensions in Chromium. |
| d. Search a collapsed descendant. Match and ancestors stay nested | Derive a match and ancestor set over spanTree. Temporarily expand that path, retain full hierarchy and restore manual folds on clear. |
| e. Focus root, Right twice, Down, Up, Left, Enter. Assert focus and selected ID separately | Roving focus in visible order. Right expands then enters first child, Left folds else moves to parent. Up/Down move one, Enter calls onSelectSpan once. |
| f. Drag minimap 25→75. Outside bars disappear, crossing bars clip and reset restores all | Keep full extent for minimap, use ordered clamped interval for sticky axis and bar intersections. Apply minimum width only to visible bars within clip. Reset clears zoom. |
| g. Hover one clipped bar and leave | Show original exact start, end and duration on hover, clear on leave. Never substitute clipped times. |
| h. Four calls remain, five collapse into one count with five segments. Expand, search and select a member | Group only consecutive siblings with identical name and Service before flattening. Retain member IDs and subtrees. Expand on toggle, match or selection. Never group across parents. |

**Refactor and verify** · Replace obsolete flat search and distant
columns. Preserve service colour, open-parent cap, connectors, child count,
crosshair, draggable split and sticky scale. Run all eight and inspect
real 10/500 traces for both Tree and Waterfall. View changes cost zero reads.

## 7. Switch to graph · REQ-016, AC-013, AC-028

**RED** · Add `graph preserves every real span and selection` to the same
file. Use ten spans, three Services, nine links and five repeated calls.
Require ten selectable nodes and nine links. Select a node, verify the
exact callback and rerender with that ID, then switch views. Repeat with
an orphan and a cycle. Current viewMode has no graph.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/components/TraceWaterfall.dom.test.tsx -t '^graph preserves every real span and selection$'
```

**GREEN and verify** · Match [graph](../design/refactor/tracegraph.png).
Add Graph beside Waterfall and Tree. Reuse @xyflow/react and @dagrejs/dagre
as in VerifierGraph. Use the complete loaded span set before visual
grouping or search. Index by span ID, add each returned parent link whose
endpoints exist once. Leave missing parents disconnected. Use visited
IDs to terminate traversal and include disconnected cycles. Keep real
edge direction independent of layout. Show name, labeled Service colour
and duration. Keep selection and inspector outside conditional graph
mount. Click or keyboard activation calls the same onSelectSpan. Remove
duplicate view state. Rerun with a collapsed member selected. In Chromium
check URL, detail, tree and waterfall selection and zero view-only calls.

### Render the recorded parent links · FIND-TASK-002-3

**RED before graph edits** · Keep the component test for callback and
selection. Measure topology in Chromium in this new board case. POST
/v1/traces as seed_board does with unique trace IDs, root start inside
the fixed range and three resourceSpans partitioned by service.name.
Use positive 16-hex padded span IDs 1 through 10, fixed increasing starts
and complete end times. In fixture A assert exactly the directed pairs
`1→2, 1→3, 1→4, 1→5, 1→6, 1→7, 2→8, 2→9, 3→10`. Give 3–7 identical
name and Service so visual grouping cannot remove graph nodes. In
fixture B replace 2→8 with absent parent 99 for 8, and replace 2→9
and 3→10 with 9→10 and 10→9. Expect exactly the six root edges plus
both cycle edges, no edge incident to 8 and no node 99. First verify
the authorized waterfall actually returns all ten original parent
values per trace. Open the dedicated trace URLs directly.

```sh
WYRD_UI_BOARD_FILTER='^graph keeps directed parents orphans and cycles$' mise run test:board:ui
```

**GREEN and repeat** · In the graph owner above use real span IDs as
node IDs and ordered parent/child IDs as edge IDs. After layout inspect
the visible React Flow nodes and rendered edge paths by their IDs.
Assert exact sets, endpoints and direction, not totals alone. Select 9,
require ?span= with its full ID, one matching detail, correct inspector,
then Tree and Waterfall showing 9 selected. Repeat with 8 and a grouped
member. Count zero browser data or upstream reads on each mode switch.
Repeat after integration including Back. No production graph test API.

## 8. Sign in · REQ-034, AC-028

**Static prerequisite** · Capture the current tenant login, then prepare
`design/login.html` in this packet from the study typography, surfaces,
spacing and control states in light and dark. Present method selection,
password, SSO, pending, recovery and error states without navigation or
a raised panel. Record maintainer approval of the companion in
[design notes](../design/notes.md) before editing login. Do not present a
derived reference as an original.

**Characterization → edit → repeat** · Run the identity lane before edits.
Open a protected tenant URL signed out. Verify return after sign-in, error
on rejected input, available methods, SSO and recovery. Keep existing
tenant-login.tsx loader, action, form methods, field names, hidden values,
pending controls and error announcements. Change only composition and
styles. Remove shadow and duplicate branding. Repeat the lane, focus order,
return path and signed-out redirect. No tenant navigation before sign-in.

```sh
mise run test:identity:ui
```

**Evidence · 2026-12-16, base a89ebcc8c** · Companion approval is in
[design notes](../design/notes.md), labelled derived. `mise run
test:identity:ui` passed 3/3 before and after the edit
(`production_ui_bff_journey`, `onboarding_ui_journey`,
`usage_ui_journey`). `tsc --noEmit` and `vitest run` (292) pass.
Loader, action, forms, field names, hidden values, pending controls
and the problem notice are unchanged; only `TenantLogin` composition and
a `.wyrd-sign-in` block in `app.css` changed. The page no longer uses
the shared `Entry` card: no border, surface or shadow, one mark with
the wordmark hidden from assistive tech so `img "Wyrd"` stays the only
brand name. The 5xx rule moved inline unchanged. Production build at
1440×900 against a stub backend, light and dark: methods, focused
password, SSO only, pending, `?reset=done` and a rejected password
rendered with no page error (the one console 401 is the rejected
sign-in). Tab order, unchanged: username, password, Show password,
Sign in, SSO, Google, GitHub, then the three links. The links stay in
a navigation named "Other sign-in". There is no tenant navigation.
Remaining differences from the mock: the rejection keeps the existing
warn `Notice` rather than a danger edge and does not mark fields
invalid; the password reveal is the existing Show button, not an eye
icon; pending shows "Signing in…" without a spinner; provider marks
are the real `Mark` glyphs.

## 9. Review the combined running host · REQ-034, AC-016, AC-028

### Preserve existing tenant URLs · FIND-TASK-002-4

**Characterize before shell edits and repeat on both hosts** · Use
`mise run dev:full` and a signed-in Chromium tab. Record a checklist
in this step, one row per tenant page pattern in `app/routes.ts`
(lines 28–89 on the spike). Reuse named board and identity checks
where they already exercise the exact URL. Exclude JSON, download,
action and fetcher resources from the page count. Record starting URL
with safe query values, resolved URL, applied control values, loaded
record IDs or explicit empty/refusal, and operation counts. For each
entry follow a real link, copy the resulting URL into a fresh tab then
go Back in the original. Compare the actual selected state and data
against INV-001’s applicable baseline. A matching title is insufficient.

- Cover login, API key, signup, reset and contact verification through
  the identity fixtures. Never retain token values. Check Home range.
- For Observe carry fixed range, filters and page across Traces, Logs
  and Metrics. Check Overview, dashboard index and an exact dashboard
  with a changed selection via the brush case. Include detail with span
  and legacy list ?trace= which must show no dialog. RUM must retain the
  selected application and bounds. Keep Query SQL, binds and back link.
- For Verify check combined facets, SQL and selected execution/cursors
  from TASK-001. For Cards exercise filtered inventory, exact detail
  tab, Artifact and Experiment Run using existing generated links and
  experiment.integration.test.ts. Keep version, run ID and active tab.
- Check Repositories, GitHub repository ID, exact repository and pull
  parent/index child together. Use TASK-001 step 3’s real member cursor
  once integrated. Check pinned and unpinned set, generation and member IDs.
- Open Settings index and require the current People redirect. Exercise
  Account, People, Roles, Service accounts, Sign-in, Integrations, GitHub
  integration, Secrets, Gateway, Usage and Expiration. Preserve a real
  selection, page or range whenever the route exposes it, including
  Gateway tab and at. Use existing link builders, never guessed params.

**Correct and rerun** · Keep presentation links bound to existing route
codecs. Give state parsing faults to TASK-001 at combination. Record each
covered pattern or an explicit missing input. The integrated sweep must
cover every row. Use the old trace negative control and a changed dashboard
selection to catch dropped parameters. Do not redesign these other pages.

Run the Experiment owner after building the candidate UI and installing
Chromium per the board command. The identity and board selectors do not
include it. Require the inner Experiment test and actual tab assertions.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && WYRD_UI_INTEGRATION=1 cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-capture -E "test(=pg_experiment_ui_e2e::experiment_ui_journey)"'
```

**Evidence · 2026-12-16, ad503329d · combined milestone sweep** ·
`mise run dev:full`, signed-in Chromium on tenant `dev`, 32 tenant URLs.
Every row: resolved URL copied into a fresh tab matched (`match=true`,
same h1), Back in the original returned (`backOk=true`). Ops are
browser document/data requests; Rows is the loaded row count (0 =
explicit empty or a single-record page). `<now>`, `<t>`, `<id>` stand
for the generated range and record values.

| Page | Start | Resolved | Fresh tab | Back | doc/data ops | Rows | h1 |
|---|---|---|---|---|---|---|---|
| Home | `/t/dev` | `/t/dev` | match | ok | 1/0 | 3 | 3 failed verifications in the last 6h |
| Observe Traces | `/t/dev/observe` | `/t/dev/observe?at=<now>` | match | ok | 1/2 | 37 | Observe · Traces |
| Observe Logs | `/t/dev/observe?view=logs` | `/t/dev/observe?view=logs&at=<now>` | match | ok | 1/2 | 37 | Observe · Traces |
| Observe Metrics | `/t/dev/observe?view=metrics` | `/t/dev/observe?view=metrics&at=<now>` | match | ok | 1/2 | 37 | Observe · Traces |
| Observe legacy ?trace= (no dialog) (dialogCount=0) | `/t/dev/observe?trace=00000000000000000000000000000001` | `/t/dev/observe?trace=00000000000000000000000000000001&at=<now>` | match | ok | 1/2 | 37 | Observe · Traces |
| Observe Overview | `/t/dev/observe/overview` | `/t/dev/observe/overview` | match | ok | 1/20 | 3 | Observe |
| Observe Dashboards | `/t/dev/observe/dashboards` | `/t/dev/observe/dashboards` | match | ok | 1/0 | 1 | Dashboards |
| Observe Trace Detail | `/t/dev/observe/traces/<trace>?from=<t>&to=<t>&back=<list>&span=<id>` | `/t/dev/observe/traces/<trace>?from=<t>&to=<t>&back=<list>&span=<id>` | match | ok | 1/0 | 0 | POST /ask |
| Browser RUM | `/t/dev/rum` | `/t/dev/rum?from=<t>&to=<t>` | match | ok | 2/0 | 0 | Browser |
| Verify | `/t/dev/verify` | `/t/dev/verify?at=<now>` | match | ok | 1/1 | 41 | Executions |
| Verify Execution | `/t/dev/verify/executions/<id>` | `/t/dev/verify/executions/<id>` | match | ok | 1/0 | 0 | follows-policy |
| Bifrost Query | `/t/dev/query` | `/t/dev/query` | match | ok | 1/0 | 0 | Query |
| Cards Inventory | `/t/dev/cards` | `/t/dev/cards` | match | ok | 1/0 | 43 | Cards |
| Cards Verifiers | `/t/dev/cards?kind=Verifier` | `/t/dev/cards?kind=Verifier` | match | ok | 1/0 | 10 | Cards |
| Cards Services | `/t/dev/cards?kind=Service` | `/t/dev/cards?kind=Service` | match | ok | 1/0 | 2 | Cards |
| Cards Experiments | `/t/dev/cards?kind=Experiment` | `/t/dev/cards?kind=Experiment` | match | ok | 1/0 | 1 | Experiments |
| Repositories | `/t/dev/repositories` | `/t/dev/repositories` | match | ok | 1/0 | 1 | Repositories |
| Settings Index -> People redirect | `/t/dev/settings` | `/t/dev/settings/people` | match | ok | 2/0 | 1 | YOU |
| Settings Account | `/t/dev/settings/account` | `/t/dev/settings/account` | match | ok | 1/0 | 0 | YOU |
| Settings People | `/t/dev/settings/people` | `/t/dev/settings/people` | match | ok | 1/0 | 1 | YOU |
| Settings Roles | `/t/dev/settings/roles` | `/t/dev/settings/roles` | match | ok | 1/0 | 9 | YOU |
| Settings Service Accounts | `/t/dev/settings/service-accounts` | `/t/dev/settings/service-accounts` | match | ok | 1/0 | 0 | YOU |
| Settings Sign-in | `/t/dev/settings/sign-in` | `/t/dev/settings/sign-in` | match | ok | 1/0 | 0 | YOU |
| Settings Integrations | `/t/dev/settings/integrations` | `/t/dev/settings/integrations` | match | ok | 1/0 | 0 | YOU |
| Settings GitHub Integration | `/t/dev/settings/integrations/github` | `/t/dev/settings/integrations/github` | match | ok | 1/0 | 1 | YOU |
| Settings Secrets | `/t/dev/settings/secrets` | `/t/dev/settings/secrets` | match | ok | 1/0 | 1 | YOU |
| Settings Gateway Overview | `/t/dev/settings/gateway?tab=overview` | `/t/dev/settings/gateway?tab=overview&at=<now>` | match | ok | 2/0 | 2 | YOU |
| Settings Gateway Deployments | `/t/dev/settings/gateway?tab=deployments` | `/t/dev/settings/gateway?tab=deployments` | match | ok | 1/0 | 1 | YOU |
| Settings Gateway Controls | `/t/dev/settings/gateway?tab=controls` | `/t/dev/settings/gateway?tab=controls` | match | ok | 1/0 | 2 | YOU |
| Settings Gateway Pricing | `/t/dev/settings/gateway?tab=pricing` | `/t/dev/settings/gateway?tab=pricing` | match | ok | 1/0 | 1 | YOU |
| Settings Usage | `/t/dev/settings/usage` | `/t/dev/settings/usage` | match | ok | 1/0 | 7 | YOU |
| Settings Expiration | `/t/dev/settings/expiration` | `/t/dev/settings/expiration` | match | ok | 1/0 | 5 | YOU |

- Legacy `?trace=` on the Observe list opens no dialog (`dialogCount=0`).
- `/t/dev/settings` redirects to `/t/dev/settings/people` (2 documents).
- The sweep's h1 probe reads the Settings sidebar heading (`YOU`) and,
  on Logs and Metrics, the page title `Observe · Traces`; for those rows
  the URL and row count are the selected-state evidence, not the h1.
- Signed-out login, API key, signup, reset and contact verification are
  covered by `mise run test:identity:ui` (3/3 PASS). Experiment Run and
  Artifact tabs by `pg_experiment_ui_e2e::experiment_ui_journey`
  (4/4 scenarios PASS), command above.
- Not covered by this sweep: an exact dashboard with a changed brush
  selection, RUM application selection, Query SQL/binds/back link,
  Cards exact detail tab, and the Repository/pull pages beyond the
  index. Those remain open inputs for this checklist.

Integration acceptance. Follow [the merge and read protocol](../spike-checks.md)
and [TASK-001](TASK-001-route-regressions.md) step 11. Preserve both
branches' tests. Run the repeat controls and `mise run dev:full`. Exercise
the complete repaired journeys with real records, including editable
WHERE with removable facets, held Live, compact execution → evidence,
explicit PR preview, trace graph → span → correlated Logs and Back.
Compare reads before and after styling, including 1/50 rows and 10/500
spans. Confirm no browser errors, missing actions or new waits.

Save `design/spike/{login,verify,execution,traces,trace,tracegraph}-{light,dark}-{1440,1280}.png`
at 900px height and 100% zoom after fonts and data settle. Require all
24 captures. Pair each 1440 dark signed-in image with its actual PNG.
Label other comparisons derived from study CSS and the approved login
companion. Record route, data state, theme, computed typography, measured
geometry, control differences and disposition per pair. Keep 390px reach
checks separately. Review the live combined result and differences with
the maintainer. Record decisions in design notes. No wider rollout or
deletion of the preserved spike.

**Evidence · 2026-12-16, base 09d4fb0fb · combined-review F01–F06** ·
Each new test failed against the HEAD sources and passes with the fix.
F01: the Observe list reads its log records through the shared
`SPAN_FETCHER` with `seq`, exactly as the trace page reads spans, and
reconciles the newest viewer from its loader and log answers; a log
answer naming a new viewer hides the list, charts, status totals and
any record read as anyone else, switches the shell's Recent in the
same render, and re-reads the list. The re-read is asked again while
still stale once the revalidator is idle, because a loader-free Back
cancels it (the same one-line fix applied to the trace page). Test:
`a log read as a new viewer hides the previous viewer's list and
Recent, and Back never redisplays their record`. The existing log
selection test now also expects the read's `seq`; its fixtures echo
`viewer` and `seq` as the real loader does. F02: the Traces list bar
is `min-h-9 flex-wrap py-1` and its tools host `min-w-0 max-w-full`;
test `the Traces list tools wrap…` (jsdom asserts classes; no live
1280 capture was taken). F03: an inward duration sits on an opaque
`--surface` chip stacked above the bar, `pointer-events-none` so the
bar keeps its hover; test `waterfall inward duration sits on a surface
above its bar`. F04: the trace page keeps the view (`view` /
`onViewChange` on `LiveTraceWaterfall`) and names Graph's own
shortcuts (`Tab move · Enter or click select`); test `the status line
names only the shown view's shortcuts`. F05: Errors only keeps the
selected span and its ancestors; test `Errors only keeps a span
selected in the graph visible in Waterfall and Tree`. F06: the
inspector header shows kind as plain muted text and status through
`SpanStatus`, extracted from `RecordTable`'s status cell and shared by
both; test `a span's header shows its kind as plain text and its
status as a glyph and a word, unboxed`. Status words are now the
table's lowercase `ok`/`error`/`unset`. `NODE_OPTIONS=--max-old-space-size=2048
CI=true mise run ui:check` passed (typecheck, 47 files, 298 tests);
`git diff --check` clean. No Rust, SDK, migration or example edits.

**Evidence · 2026-12-16, ad503329d · combined milestone** ·

| Lane | Result |
|---|---|
| `mise run ui:check` (after F01–F06) | PASS · 47/47 files, 298/298 tests |
| `mise run codegen:check` | PASS |
| `mise run test:board:ui` | PASS · 29/29 |
| `dev:full` worker journey, `app/lib/spike.integration.test.ts` | PASS · 4/4 (41.1s) |
| `mise run test:identity:ui` | PASS · 3/3 |
| `pg_experiment_ui_e2e::experiment_ui_journey` | PASS · 4/4 scenarios |
| `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` | PASS (2.500s) |
| `pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count` | PASS (2.774s) |

Reads. `board.integration.test.ts` pins Verify and Observe facet and
paging statement counts at 1 and 50 rows, 0 reads on Graph/Tree/
Waterfall mode switches, 1 span read on selection, and 1 selected
session lookup with 0 unscoped enumerations on Home. The worker
journey covers structural logical and physical EXPLAIN with
directional time bounds and mutation rejection. PostgreSQL
StatementCapture passed for `pg_analytics`. The Oracle sealed-cut and
the separate 10/500-span server-internal SQLx trace counts were not
re-extracted beyond the proxy/browser counts above; this milestone
has zero Rust, SQL or Bifrost query edits.

Visuals. All 24 captures saved at 900px height; the per-pair table is
in [design notes](../design/notes.md#combined-spike-visual-comparison).
Every capture computes `"DM Sans"` 13px/17.55px body and no horizontal
overflow; Verify at 390×844 also has no overflow (rail 0, footer 24).
F02: `traces-dark-1280` measures the Traces toolbar clear
(`f02ToolbarClear=true`), closing the live 1280 gap noted above.

Open, not accepted:
- Browser errors. The sweep logged hydration mismatches on
  `/t/dev/cards` (a script tag rendered inside a React component, then
  "Hydration failed", 3×) and an attribute mismatch on
  `/t/dev/settings/usage` (3×). "No browser errors" is not met.
- Service scope. On Verify with `where=service_name=support-desk` the
  table showed 40 rows without the Service column, but the sweep
  recorded `chipRemoved=false` and `serviceColRestored=false`: removing
  the facet chip was not observed live. The board journey covers it;
  the live sweep does not confirm it.
- Maintainer review of the combined result and the visual differences.

**Evidence · 2026-12-16 · TASK-002-R2 code fixes** ·

- F01, late log answer. Observe's log reads are now scoped to the list read
  they were asked under, as the trace page's span reads are: an answer to a
  read asked before the list was last read neither names the viewer nor
  replaces the record or refusal the newer list read brought, and it never
  deduplicates a read under the newer list. Regression:
  `tenant-observe.dom.test.tsx` "a previous viewer's late log answer never
  replaces the record the list read as the new viewer brought" checks every
  committed render after the list is read as the new viewer; it fails
  without the fix (the first viewer's record shows in 3 renders).
- `/t/dev/settings/usage`. The legend glyphs painted colours resolved from
  the document's computed style, empty on the server. They now paint the
  theme tokens (`var(--declare)` …); ECharts still gets resolved colours.
  `SeriesChart.dom.test.tsx` hydrates the server markup for bars and lines
  and fails without the fix with React's attribute mismatch.
- `/t/dev/cards`. A row's "Updated" age is read against each render's clock;
  with many rows, one usually crosses a minute between the server render and
  hydration. React then regenerated the whole document client-side, which
  also logged root.tsx's inline theme script ("Encountered a script tag").
  Age `<time>`/text now carries `suppressHydrationWarning` (inventory, Card
  header, Home's two ages). `CardInventory.dom.test.tsx` hydrates a row whose
  age moves from "now" to "1m ago"; it fails without the fix with "Hydration
  failed because the server rendered text didn't match the client".
- `NODE_OPTIONS='--max-old-space-size=2048' CI=true mise run ui:check` PASS ·
  48/48 files, 302/302 tests. `git diff --check` clean. No Rust, SDK,
  migration or example edits. Live browser sweep not rerun.

## Planning handoff

Revision 4, steps 1–9. Start with the valid direct Verifier and
Experiment navigation characterization in step 1. No dependency on
route repairs to begin. Check Account before shell changes. Step 2
must expose stale viewer history. The packet-only pass traced the
Account exception, inspection and combined review. The source pass
checked tenant layout and Account forms, graph inputs, URL producers
and harness selection against 2e3712c5b. Recheck of FIND-TASK-002-1
through -4 included dual logout, explicit edge pairs and the separate
Experiment runner. Login still needs companion approval. The combined
host requires both branches. No implementation results are claimed.
