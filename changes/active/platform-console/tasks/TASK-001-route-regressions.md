---
id: TASK-001
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 4
requirements: [REQ-004, REQ-006, REQ-014, REQ-026, REQ-027, REQ-028, REQ-029, REQ-030, REQ-031, REQ-032, REQ-033, REQ-034, INV-001, INV-002, INV-003, INV-004, INV-005, AC-002, AC-004, AC-011, AC-016, AC-020, AC-021, AC-022, AC-023, AC-024, AC-025, AC-026, AC-027, AC-028]
depends_on: []
---

# Restore console journeys and add editable Verify search

Use the [approved milestone](../spec.md#migration-repairs-and-intermediate-milestone),
[measured failures](../design/react-runtime-audit.md) and
[parallel ownership and test protocol](../spike-checks.md). Start on the
preserved spike without waiting for styling. Keep the current renderer
usable throughout. Restore behavior, not Svelte code. Compare Svelte
`8f9c1e979`, cutover `8284bf8b6`, React `d7d81b501` and the pinned spike.
Do not change the verification engine or query a future projection.

All numbered steps are behavioral TDD. Read each step including its
finding subsections before editing. Run the worker-backed step 2 test
before loader edits, step 3 paging before PR edits, step 4 overlap before
changing Live, step 5 scoped viewer before editor wiring and step 7
empty and prerelease controls before Home edits. Unless explicitly named otherwise
each planned test below lives in `app/lib/board.integration.test.ts`.
Use its recordingProxy, two authenticated workspaces, real application,
PostgreSQL and Wyrd server. Append evidence to each step, including controls
from [read proof](../spike-checks.md#read-proof). No new React Router
resource may bypass the existing tenant session or origin checks.

## 1. Switch workspaces while Metrics loads · REQ-026, INV-003, AC-020

**RED** · Planned test `metrics isolates workspace and late replies`.
Use the audit's same-document transition. With adminToken for each tenant,
ingest OTLP gauges alpha.audit and beta.audit at the same instant over
/v1/metrics. Give each a different grouping label and value. Establish both
sessions first. Fix the window to one hour before through one minute after.
Verify A's metric, select it, group and refine. Navigate to B using
the board history helper, targeting B’s Metrics URL with the identical
bounds and shared filters but without A’s selectedMetric tuple. Preserve
A’s full URL as the previous history entry. Observe the transition as well as final DOM.
Require a B names read and no A label, selection, series or choices. Repeat
with A's names response gated, release it on B, then go Back. A full reload
is a control, not the trigger. Today B can retain alpha without a request.

```sh
WYRD_UI_BOARD_FILTER='^metrics isolates workspace and late replies$' mise run test:board:ui
```

**GREEN** · In `app/routes/tenant-observe.tsx` key MetricsExplorer by
resolved tenant identity. In `app/components/observe/MetricsExplorer.tsx`
dispose pending names, choice and refinement loads on unmount. Keep
settled results local to that mounted owner. During pending cross-tenant
navigation hide the outgoing explorer immediately using useNavigation.
For the test's destination URL remove A's metric_name, metric_type, unit,
aggregation_temporality and is_monotonic selection clauses, by, agg,
apart, view, points and page. Do not strip an intentional B deep link.
For identical complete selections test a metric present in both tenants
with different label values. Only B’s series and choices may appear in B. Match resource answers to the
tenant and current selection before committing. Preserve the same-tenant
names list on calculation changes and keep pagination scoped to the series.

**Refactor and verify** · Remove redundant partial resets. Rerun with the
same filters in both tenants and with Back before the held response. Compare
the real 50-point Next/Previous control in step 6.

## 2. Open an execution and inspect only the requested data · REQ-027, INV-005, AC-021

**RED** · Planned test `execution opens compact then loads selected parts`.
Reuse the board's exact-version row and the same completed direct, passing,
non-PR, non-drift ID with a readable definition for click and reload. Mark
the proxy after the list settles. Click and assert the exact version,
pipeline and usable Refresh control. Require one click route request, one
session resolution, then status and exact Verifier in order. Observe three
Bifrost reads for status and one for the Card. Reject any details, publications
or invocations call including 404s. Count document shell/profile separately
on reload. Baseline React did 11 Bifrost reads versus four. Record click to
usable and document TTFB separately. No fixed millisecond threshold.

```sh
WYRD_UI_BOARD_FILTER='^execution opens compact then loads selected parts$' mise run test:board:ui
```

**GREEN** · Replace the forced outputs input, default details and second
invocations branch in `tenant-verify-execution.tsx::loader` with
`app/lib/verify-host.ts::readExecution` over the URL, validate the complete
VerificationExecution input before loadPanel. Keep `packages/ui/src/lib/execution.ts::loadExecution`
as the only fanout owner. Status comes first. Preserve the exact definition,
first failed requirement when node is absent, explicit deselection, real
running or missing-definition invocation fallback and the existing typed
NOT_QUEUED treatment. Keep URL producer item/iteration/attempt, output,
finding and all four page cursors. Never infer detailed evidence from a
compact result.

Before editing navigation add planned `execution selections fetch their first missing part`
in `app/routes/tenant-verify-execution.test.ts`. Drive the route loader and
shouldRevalidate with the same URL pairs and a recording session returning
the actual compact wire shape. Step and outputs must load publications,
step must load attempts, a producer/output pair its exact publication,
selected group input its member page, explicit details its evidence. Include
cursor changes, a denied part and missing definition. Fail on blank first
selection, repeated visual-only load or a speculative call.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/routes/tenant-verify-execution.test.ts -t '^execution selections fetch their first missing part$'
```

Replace the narrow READS comparison with one data key derived from the
validated selection and cursors. Normalize report, step, outputs, group
input and drift lookups to the arguments the shared loader consumes.
A tab or view that needs detail must set its node or details=1 in the URL
before navigating, including direct deep links. For automatic PR Review
use the status's PR identity to select report inside the same load before
choosing optional reads. Serialize deselection as node=none and handle it before
VerificationExecution's opening fallback. Preserve details=0 through both
codecs as false. Suppress automatic report loading for an explicit node,
Pipeline or details=0. Explicit report links set node=report and remove
details=0. For conflicting inbound parameters honor details=0 and offer
explicit loading. Pass tab intent only at the host boundary. Keep shared
loader defaults unchanged for other consumers by opting into automatic
PR selection through the host load context.
For equal data keys keep local graph, layout and tab changes local. Keep
default revalidation for action, identity change, explicit refresh and
changes of execution. Do not suppress a transition to a previously unread
node. Render failed optional reads separately from empty or pending.

In VerificationExecution pass route-loaded inputs, members and drift
directly to the bodies currently mounted by FetchedInput and DriftEvidence.
Do not mount their auto-loading resource wrappers for a part already
attempted, including empty, refused and failed results. Do the same for
selected publication previews. Keep independent downloads. Leave finding
feedback and its cursor to CodeReviewReport’s existing feedback resource
after the report loads. Retain finding and feedback in the URL, exclude
them from the host panel input and parent data key so the shared loader
does not also read feedback. Preserve the existing non-host loader contract.
Count through hydration and a finding change: one feedback request per
selected finding/page and no duplicate /node request.

**Refactor and verify** · Remove the obsolete manual fallback/constants.
Run both selectors and repeat with failed first node, running, completed
queued, missing definition, input, attempts, output, downloads, provenance,
approval, cancellation, refresh, explicit refusal, cursor links and Back.
Use step 3’s completed local PR execution. Verify
a returned result ID and exact evidence. The audit's 415 is not a fixture.
Keep the cross-origin cancellation control and retest reports below.

### Exercise the rendered execution controls · FIND-TASK-001-1

**Before loader edits**, add `running approval publication and cursor` to
[the worker-backed tests](../spike-checks.md#worker-backed-browser-tests).
Use the single execution fixture, placing a barrier on draft. While held
open the admitted execution and observe running, then select signoff.
Compare the pending approval ID with the server occurrence. Release
draft, wait for the retained file, click Approve once with a unique
reason and refresh. Require one decision for that occurrence, the same
execution ID and an approved status after reload. Preserve the refused
viewer case with no mutation. Use the existing action and protected
execution API, never a test-side approval.

```sh
WYRD_UI_INTEGRATION=1 mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/spike.integration.test.ts -t '^running approval publication and cursor$'
```

Inspect Artifacts & Outputs, follow report to its producer. Compare
execution, step, item, iteration, attempt and output name with the actual
publication, including omitted nullable indices. Reload that URL and
download through the real file link. Compare exact UTF-8 bytes and digest.
For continuation only, have the recording proxy verify the original
invocations limit of 200, then forward limit=1 on every page of that
execution. This produces real server cursors from pr and draft without
manufacturing 201 calls. Record both limits. Require nonempty next_cursor,
click the invocation pager and match the next producer to the independent
server page for that cursor. Back restores original URL and first producer.
Remove the limit override and repeat normal-budget checks. Do not count
these narrowed pages as production measurements.

**Preserve and repair** · Characterize working controls. A missing first
load, dropped occurrence, cursor, selected producer or changed bytes must
fail before correcting the selection key, linkTo, execution.page or
approval.decide handlers above. Exercise the real renderer after each
change. Repeat with normal paging after refactoring and after styling.
Keep server policy, content transport and storage unchanged.

**Evidence (selected publication preview, Wave 1B)** · `PublicationPreview`
takes the route's `publication` and `text` as `loaded`, draws them at once
and does not auto-read them again. Download links and per-file text reads
are unchanged. `VerificationExecution` passes them for the named file or
directory output. DOM proof: `app/components/verify/artifacts.dom.test.tsx`
shows a loaded file's text and a loaded directory's files with downloads,
with zero `/publication` reads and no Load button.

## 3. Open a PR report and return to latest · REQ-028, INV-002, AC-022

**RED** · Planned `review opens explicit report and reuses history`.
Use B's acme/policy pull 7 for pin/latest history. Pin the older
cancelled generation to trigger Preview report. Confirm the queued
generation shows “after it settles” with no preview. Inspect the browser's execution data request for node=report.
Neither seeded member has a report. Use the completed PR control below
for details, finding feedback and the execution link. Require node=report on both paths, one details call per completed
open, feedback only for the chosen finding, no unrelated attempts or
publications and zero calls on close. Pin an older review then return to
latest. Today the preview assumes bare details and history runs again.

```sh
WYRD_UI_BOARD_FILTER='^review opens explicit report and reuses history$' mise run test:board:ui
```

**Completed PR control, before and after** · From the spike run
`mise run dev:full` with its default local GitHub App. Wait for
`scripts/dev/review_repository.py` to print pull #1 and execution links.
`dev_github.rs::TITLE` requests a finding through [wyrd-demo-fail].
Use the printed tenant sign-in, open the real pull link and inspect the
selected finding. Check the proxy or correlated request trace for both
opens and close. Save feedback only on execution and verify after reload.
Record actual generation, execution, selected result, finding and verdict.
This completed queued run also proves settlement in step 2. If setup
or report selection fails, repair the fixture before claiming evidence.
Never count a cancelled, queued or missing report as this control.

**GREEN** · In `app/components/repositories/ReviewReportDrawer.tsx` load
the existing report href rather than the bare execution. Use writeExecution
for both destinations. Keep feedback tied to the returned report and
finding and discard obsolete drawer loads. Preserve save, refusal and
execution-page readback. In `tenant-repository-pr.tsx` retain loadReviewHistory
by tenant, host, repository ID, pull number and history cursor. Reuse the
first returned generation when set is removed. Use the existing
`tenant-repository-pr-review.tsx` generation read for explicit selections
and latest-member changes. For latest, send the cached first generation
as set only on the child fetcher URL with host, repository_id and members.
Leave the browser URL unpinned. Ignore replies mismatching this key.
Keep initial SSR history → latest exactly once.
Do not issue a second fetch when the initial member page already matches.
Invalidate on changed identity, history page, mutation or refresh. An empty
history has no generation to load.

**Refactor and verify** · Remove parent member-driven history refresh.
Rerun with delayed previous selection, changed pull, repository, history
cursor and empty history. Page members alone. Compare exact generations
and dispatches. Keep the inline drawer through this milestone.

### Page the latest review without pinning · FIND-TASK-001-2

**RED** · Before changing paging add `latest and pinned member cursors`
to the [worker-backed browser tests](../spike-checks.md#worker-backed-browser-tests).
Keep the two-generation fixture above. Use a separate fresh dev stack.
Declare 51 distinct Verifier names review-page-01 through review-page-51
with the approval action and approved requirement from the execution
fixture below in the shared protocol. Bind each exactly once on one
Repository version, then request one review. Check that the submission
has 51 distinct execution IDs and the generation is first in history.
Wait for all 51 rows in the authorized population. Do not wait for
approval settlement. Open the pull with host and repository_id but no set.

```sh
WYRD_UI_INTEGRATION=1 mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/spike.integration.test.ts -t '^latest and pinned member cursors$'
```

Observe 50 distinct first-page IDs, mark requests, click More members,
then First. Expect the remaining ID then exactly the first 50, no history
query on either action, and no visible set. Verify the child read's actual
generation and cursor [Verifier name, version, UID, execution ID] against the last row, and no cursor on First.
Repeat starting with set pinned to that same generation, retaining it.
Today ReviewSets sends a concrete generation even from latest.

**GREEN and repeat** · In ReviewSets.tsx pass the incoming optional
input.generation for both pager intents through tenant-repository-pr and
repositories-host. Keep resolved generation on internal reads only. In
tenant-repository-pr derive pin state from the visible URL's set, never
from the generation on a transient fetcher reply. Use that pin state for
reviewSets input even while the fetcher supplies the displayed page.
Reuse matching first-page data when retained. Assert a fresh read for
More and zero member reads on unpinned First when the original
SSR page still matches, otherwise exactly one matching member batch. Rerun both selectors. In B encode the observed_at
and generation of the newest of the two seed rows with the history cursor
codec, navigate to that continued URL and require one new history query
and the earlier head. Restart the disposable stack before unrelated runs.

## 4. Investigate Verify and Observe populations · REQ-030, INV-005, AC-024

**RED** · Planned `board support streams once and preserves facet errors`.
Block both charts in recordingProxy while letting the list complete.
Read initial HTML incrementally and require a real row before releasing
support. Require support already started, no hydration repeat, and at most
five analytical reads at Verify defaults. Trigger a failed facet inside a
successful envelope with another successful count. Repeat for Observe.
Open Logs with no explicit facets and require two analytical reads, no Level
or Service request. On Verify select a Verifier by exact link and separately
by filter. Today support starts only after hydration and failed facets vanish.

```sh
WYRD_UI_BOARD_FILTER='^board support streams once and preserves facet errors$' mise run test:board:ui
```

**GREEN** · Resolve the range once in `tenant-verify.tsx::loader`. Validate
list and default rails before starting either. For an initial document
start `app/lib/server/support.ts::verifySupport` concurrently with the list.
Return its settled-error-safe promise as a nested loader field without
awaiting it in the list path. Use the incoming Accept header's text/html
document negotiation to distinguish SSR from router data navigation.
Exercise the browser document and data headers in the test. Feed this initial answer into
`app/lib/board.ts::useBoard` for the matching tenant, applied population
and absolute window. Treat the outstanding seed as in flight immediately,
ignore late superseded seeds and retain the independent support resource
on client navigation and Live. Never key by page, sort or group. Keep one
UID batch for labels. In both routes surface individual failed rails
before mergedRail drops their values. Keep successful siblings interactive.
Preserve name/version fields from the existing
`packages/ui/src/lib/cards.ts::verifierLabels` lookup before formatting.
Keep the label-only callers’ return shape by sharing the lookup and
projecting display labels there. Pass typed refs with the facet result,
build the existing cards/detail query with kind=Verifier, name, version
and uid. If omitted or denied, show UID only without an invented link. Default Logs
facets to closed, keep explicit URL choices and fetch extras individually.

Before changing Live add planned `verify holds distinct live arrivals`.
Use the existing board Live journey's controlled response barrier and real
new executions in the same population. Hold by hover, focus and scroll in
separate trials. Repeat an existing ID and add two distinct IDs. Keep rows
fixed and show two pending, Resume adopts newest rows. Change scope during
a hold, Pause and unmount. Require no further polls after the next interval.

```sh
WYRD_UI_BOARD_FILTER='^verify holds distinct live arrivals$' mise run test:board:ui
```

**Shared board isolation** · Use POST /v1/cards to register a new
Prompt and a new assertion Verifier (seed_board shapes) in A per Live
trial, named live-<trial>-subject and live-<trial>-check. Filter by
that Verifier UID. POST /v1/verification/execute with these returned
UIDs and the seed's answer input for initial and new rows. Never use
A.prompt or B. Repeat an arrival by polling again with no new submission,
not by resubmitting it. Wait for actual visibility before releasing the
test barrier. Append mutating trials after the existing 70/3 controls.

**Overlap control, FIND-TASK-001-3** · In that same test hover an
unscrolled row, focus its link, then move the pointer outside without
blurring. Confirm focus remains inside. Deliver one new ID twice then
a second new ID across ticks. Require the original visible rows and
pending counts 1, 1, 2. Today pointer exit can reset reading while still
focused. In app/lib/board.ts track pointer, focus-within and nonzero
scroll independently. Clear focus only on leaving the container. Hold
while any reason remains. On last release adopt fresh rows. Resume
also adopts the newest snapshot immediately and clears pending IDs.
Repeat with scope change during overlap and require the new scope's
first refresh without stale rows, pending IDs or hold reasons. Rerun
Observe's existing held-list case to protect the shared owner.

Wire Verify through `useLiveHold` like Observe using execution IDs, not
row positions, and the existing table interaction signals. Reset on scope
change. Use the existing serial refresh owner, no new timer.

**Refactor and verify** · Rerun both cases and the current board DOM file.
Assert no support repeat on paging, sorting, grouping, Back to the same
population or closing a facet. Opening one reads only that facet.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/board.dom.test.tsx
```

## 5. Search the authorized execution population · REQ-033, INV-003–005, AC-027

**RED** · First add `verify binds the derived population` to
`packages/ui/src/lib/observe.test.ts`. Use loadPanel with a recording
executor for RecordTable (plain and grouped) and FacetRail. Also call
loadExecutionDiscovery and loadExecutionCharts directly. Pass a Service facet, fixed range and
`(status = 'pending' OR verdict IS NULL) AND subject_name LIKE 'O''Brien%'`.
Today the schema refuses execution predicates. Require the same condition
before aggregation/limit in each executed plan, matching ordered parameters,
no literal O'Brien in query text and no extra validator call. Assert
controls with no expression and with a Logs expression (server validation).

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run packages/ui/src/lib/observe.test.ts -t '^verify binds the derived population$'
```

**GREEN** · Keep `schemas.ts::executionSource` and its range restrictions
intact. Inputs survive absent summaries. Queued joins use checkpoint
result_id even if a newer attempt exists. Direct joins keep their own
result. Never use latest verdict or an inner join. Replace noPredicate's
execution refusal with a shared execution parser under packages/ui/src/lib.
Invoke it from both schema refinements and the chart input boundary. Check raw URL values at both host entries
before population or filter can discard overlength whitespace.
Accept exactly REQ-033's 23 names. Check original UTF-8 length ≤8192
before trimming. Blank means absent. Tokenize once, require full consumption,
case-fold unquoted names and keywords, decode doubled single quotes.
Use precedence OR, AND, unary NOT, parenthesized expressions and tests
on allowed fields. Parse =, !=, <>, <, <=, >, >=, IS [NOT] NULL,
[NOT] IN (nonempty literals), [NOT] BETWEEN literal AND literal and
[NOT] LIKE/ILIKE. Use a bounded-stack traversal for nested expressions.
The five time columns (recorded_at, started_at, ended_at and both window
bounds) accept valid quoted timestamp values with zone, converted with
the range owner's timestamp binding. Other fields use quoted strings.
Patterns require text. Reject incompatible types, qualified or unknown
names, functions, comments, statement delimiters, parameters, subqueries,
trailing tokens and malformed input. Return a field error before dispatch.
Test each operator family, precedence, exact size and one byte over using
multibyte input, malformed and unauthorized fields and zero executor calls.

In `observe.ts` pass only parsed execution conditions to the SQL builders.
Emit identifiers and operators from fixed mappings, never token text.
Bind each value via the statement's Binds.bind after its previous binds.
Wrap the whole predicate in parentheses and AND on the outer executions
relation in listQuery, facetQuery and executionsBy before group/order/page.
Keep predicateFor's server validation for non-execution signals. Propagate
the input through loadExecutionDiscovery and loadExecutionCharts, keeping
one plan per chart and the existing structured facet exclusions. Repeat
the owner test through direct loader entry so bypassing the form fails.

**RED at the browser** · Add `verify searches all panels and restores applied SQL`.
Use A’s 70 direct Prompt executions and B’s distinct Prompt rows and
pending pull member. Outside counted actions
use adminToken(A) and POST /v1/query to read execution_id and
verifier_card_uid from bifrost.verification.execution_inputs for
subject_card_uid = A.prompt and origin = 'direct' with bound values.
Require 70 IDs, one Verifier UID. In A combine the exact Verifier facet with
`origin = 'direct' AND execution_id <> '<one known A ID>'` so more
than 50 rows match across pages (50 then 19). In B combine the pending member’s Verifier facet with
`verdict IS NULL` and verify the pending member remains visible by ID from
the seeded second generation. The cancelled member may also match.
Compare with independently seeded IDs and counts, never a filtered
page as its own oracle. Keep this board test on its own bound server.

**Separate dev:full control** · In the authenticated dev tenant open Verify
at a fixed range covering the completed PR from step 3. Set execution_id
to its actual ID in the expression and remove board-specific filters.
Capture list, facet, group and both chart plans with dev binds. Require
one matching row, recorded verdict and contribution to each panel.
For the unselected-result control replay the
actual generated plans through the same Oracle query endpoint in the
test. In that replay alone wrap the results source with UNION ALL of a
copy of the selected queued summary projected to the columns read by
executionSource, changing result_id, verdict and ended_at to a newer
opposite verdict. Use step 3’s settled dev execution for that replay.
Bind fixture values after existing parameters. Prove the source contains
both candidates first. Require exactly the selected ID/verdict and one
contribution to counts. Removing the checkpoint join must fail. Keep
the original live queries unchanged and exercise pending B separately. Require selected
verdict, unfinished row, exact IDs, chart totals, grouped counts and facets
for the same window. Today no editable control exists.

```sh
WYRD_UI_BOARD_FILTER='^verify searches all panels and restores applied SQL$' mise run test:board:ui
```

**GREEN** · Reuse `app/lib/observe-host.ts` readState/writeState, population,
moved and filter encoding. Carry where_sql through `verify-host.ts::verifyInputs`,
the list, rails, all verifySupport overloads, both charts and
`tenant-verify-support.tsx` including charts=0. Validate the complete
population before starting any reads at either entry. In tenant-verify
adapt Observe's editor as a labeled WHERE draft. Apply on submit, clear
only SQL on Clear SQL. Both reset paging. Keep applied state in the URL,
resync draft on history or tenant change. Invalid edits show inline error
and leave URL and last results intact. Invalid deep links show a correctable
error with no list/support/Live request or previous scope's rows.

**Refactor and verify** · Delete obsolete denial copy. Run both tests for
empty matches, paging, independent facet removal, Live, copied URL, reload,
Back, Clear, invalid edits and malformed deep links. Repeat at 1/50 and
compare unfiltered plans and statement budgets. Rebuild shared outputs
through the generator only. Check unchanged non-execution validation.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui package
mise run codegen:check
```

### Same-tenant visibility · FIND-TASK-001-4

**Before wiring the editor** extend `verify searches all panels and restores applied SQL`
with this browser case. In B create a dedicated User via seed_board's
POST /v1/principals/users using only an assignment of viewer at
`{"card":{"family":{"kind":"Prompt","name":"beta-prompt"}}}`
(see pg_browser_sessions.rs scoped invitations). Use a fresh password
login, no admin session for the restricted request. Hold URL, time,
facets and `subject_kind IN ('Prompt','Repository')` fixed. First use
the full reader to establish three direct Prompt rows and both pull
members, then switch viewer in the same tab. Before accepting counts
verify the direct authorized query as that viewer sees the three
Prompt rows only. Require those exact IDs and no Repository IDs or
labels on entry, regroup by subject_name and refresh support. Compare
both chart series sums and subject facet counts against visible IDs,
including after releasing a delayed full-reader answer. A blank result
or old totals fail. Rerun the step 5 browser command.

**Preserve** Oracle's existing per-scan parent checks. Use the current
session for every read. Never carry seeded support across an identity
change. Dispose old board state on session departure. If visibility
differs in the direct control, stop and identify the failing fixture
or server boundary. Never compensate by filtering a page locally.

## 6. Follow a span and inspect logs · REQ-004, REQ-014, REQ-031, AC-002, AC-011, AC-025

**RED** · Add `trace selection and correlated logs stay scoped`. Seed two
traces sharing a span ID with separate log messages. Follow a Traces row,
select a span, change it, go Back, clear selection, follow Logs and switch
between two logs while holding the first response. Close and release.
Require the selected ID and only its trace's messages. Count waterfall
and detail separately. Today log selection repeats the list and span-only
filters mix records.

```sh
WYRD_UI_BOARD_FILTER='^trace selection and correlated logs stay scoped$' mise run test:board:ui
```

**GREEN** · In tenant-observe remove the trace dialog, trace/span query
selection, automatic first-span read and waterfall imports. Route every
trace intent including RUM, Logs, execution and Query through one encoded
tenant trace path with optional span and fixed bounds. Preserve the exact
list return URL. Ignore obsolete list trace parameters. Keep the initial
`tenant-observe-trace.tsx` waterfall and explicit detail in Promise.all.
Use URL span as the single source for click, keyboard, graph and history.
Exclude span-only changes from parent revalidation. Dispatch the existing
observe/span fetcher only when the explicit selection changes to an unread
record. Include tenant, trace, bounds and span in the response key. Clear
old detail on change, ignore stale answers, render failures and show trace
facts on clear. Never issue a selection read on initial hydration or tab
switch. A trace change or changed bounds must reload the waterfall.

Keep initial log deep-link loading alongside the list. Extend
`tenant-observe-span.tsx` within the existing authenticated UI host to
accept exactly one detail shape, validated log key or trace/span pair.
Reuse the current log JSON decoding, RangeSchema and RecordDetail loader.
Exclude log-only transitions from boardRevalidation. Use one fetcher
driven by selected log key, tenant and frozen bounds, consuming initial
data once. Closing clears the inspector, changes no list inputs and
dispatches nothing. Gate late results by the current key including scope.
Reuse observe-host intents for span → Logs, set trace_id and span_id,
drop incompatible grouping, columns and paging. Replace opposite filters
for the same field/value. Keep time, unrelated filters and Live hold.

**Refactor and verify** · Remove residual dialog links, duplicated manual
loads and stale fallback state. Repeat at 10/500 spans and with missing
trace, delayed selection, deep link, refusal and no selection. Check
cross-product hrefs, fixed window, page and Back before and after styling.

**RED** · Add `explorers preserve table controls and executed queries`.
Sort populated Logs, group then ungroup, choose columns, wrap, resize with
keys, download CSV and open Query. Compare headers, order and values to
visible rows and SQL and ordered binds to the captured source request.
Repeat the handoff for a metric chart and page Recorded points both ways.
Controls and handoffs are missing today.

```sh
WYRD_UI_BOARD_FILTER='^explorers preserve table controls and executed queries$' mise run test:board:ui
```

**GREEN and verify** · Feed the existing table intents into tenant-observe
and RecordTable. Persist population/order/columns via writeState, reset
paging only for changed datasets. Keep wrap and widths local. Use the
existing results' executed plan and queryHref for explorer tables and
MetricsExplorer charts, carrying a return URL. Never reconstruct binds
from cell text. Keep refused and failed lists distinct from empty.
Rerun with a refused page and a filtered table, checking downloaded CSV,
return navigation, pager and no supporting rereads on presentation changes.

## 7. Read and customize Home · REQ-029, AC-023

**RED** · Add `home streams independent results and links exact records`.
In the populated tenant leave Home unset, delay inventory and check a
successful non-inventory section in the document before release. Require
one selection lookup then one starter execution. Fail one section at a
time including a 403 and assert no healthy summary from missing results.
Compare real empty Services with two Services. Today the complete route
waits, omits the dashboard and loses links.

```sh
WYRD_UI_BOARD_FILTER='^home streams independent results and links exact records$' mise run test:board:ui
```

**GREEN** · Follow the tenant root loader and page at 8f9c1e979.
Start independent reads in tenant-home after session resolution. Return
settled section promises, render via Suspense/Await with section-local
pending, denied, failure, empty and populated outcomes. Derive summaries
from those same answers. GET /analytics/home once. Unset uses POST
/analytics/dashboards/execute with HOME_STARTERS and selections. Saved
uses /analytics/dashboards/{id}/execute with its selections. Skip execution
for empty definitions, refusal or failure. Reuse inventory for kind links
including prereleases and exact recent Card hrefs. Use overview.ts
readServices (12) then readTrends once for all returned Services or skip
for none. Link the executed plan via queryHref. Label both bounded lists
and link each recent failure (10) by execution ID using one UID lookup
for all Verifier labels. Rerun with deliberately delayed trends and failed
labels. No repeated inventory, selection or per-row lookup.

**RED** · Add `home retries selection without duplicating creation`.
From dashboard detail choose Show on Home and reload. Revise, remove a
panel, select an empty layout and reset. Interrupt the selection after
successful creation and retry. Race a stale revision with a second tab.
Require one create, retry only selection, no lost edit and persisted
contents on reload. Current Home has no complete edit cycle.

```sh
WYRD_UI_BOARD_FILTER='^home retries selection without duplicating creation$' mise run test:board:ui
```

**GREEN and verify** · Preserve the dashboard-detail home action and
use its existing session, same-origin and dashboard validation conventions
for tenant-home actions. For edited starters POST /analytics/assets once,
retain the returned dashboard ID on a failed PUT /analytics/home
({dashboard_id}) and retry only that PUT. Select existing dashboards by
ID. For saved edits PUT /analytics/assets/{id} with base_revision, title
and updated definition. On conflict preserve the draft and show the
conflict, explicitly reload before another edit. Reset by DELETE
/analytics/home only. Never delete the underlying asset. Disable duplicate
submits while pending. Refresh selection after success. Remove duplicated
section fetches. Repeat both selectors with another viewer, refused write,
empty layout and reset. Preserve dashboard brush and reset.

### Empty Services and exact links · FIND-TASK-001-5

Extend the first Home selector before edits. Both tenants already have
recent root spans. In `app/routes/tenant-home.test.ts` add
`home skips trends only for empty services`. Invoke the actual loader
with a recording session and fixed clock. Return a successful zero-row
Services result using the real query envelope, await streamed sections
and require no trend call. Then return two named Service rows and
expect one plan with both bound names, no per-row calls. Verify the
zero case against the real board too. Start a separate production BFF
using the board bootstrap with a **test-only** Node --import preloader
in a temporary directory that freezes Date.now for the loader at
fixture.seededAt converted from ns to ms minus one hour. Keep the Rust
server clock unchanged. Map the same board origin to its new port in a separate
Chromium instance, importing the signed-in board context’s storage state
in memory only. Open Home with ?last=15m. Require the actual 15-minute query
bounds before the first seeded root, successful empty response and no
trend statement. Close the extra browser and child in finally. Never infer
empty from refusal. For populated A send a second kind-2 root with
different service.name via seed_board's OTLP trace format, then wait
for both Services before counting.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/routes/tenant-home.test.ts -t '^home skips trends only for empty services$'
```

POST a new Prompt version 3.0.0-rc.1 using seed_board's Prompt payload
beside its stable versions. Record returned UID. Follow the kind link
and verify the prerelease is included. From Recently registered require
that exact kind/name/version and UID on detail, not latest stable.
Open a known failed row and match its ID. Follow Service Open in Query
and compare executed SQL and ordered typed parameters with the captured
source. Return after each check and rerun both tests after step 7.

## 8. Use Gateway while analytics load · REQ-032, AC-026

**RED** · Add `gateway streams siblings and pages a frozen window`.
Use signedIn tenant A’s 51 recorded model names from the
refused calls, enough for two pages. No deployment is needed. Enter Overview
without at, capture the redirect, hold costs and require visible tiles,
outcomes, latency and models before release. Refuse one panel, then
delay models instead. Follow Next and Back. Today Promise.all holds siblings.

```sh
WYRD_UI_BOARD_FILTER='^gateway streams siblings and pages a frozen window$' mise run test:board:ui
```

**GREEN and verify** · In tenant-settings-gateway retain required
administration overview and permission checks. Start loadPanels and
modelsPage using the same resolved window and deployment. Expose each of
tiles, costs, outcomes, latency and model page as its own settled promise,
with local Suspense/Await and a distinct refusal or error. Preserve
modelsKey and the gateway/models fetcher for subsequent cursor changes.
Remove the aggregate wait. Rerun with changed deployment and shared at
link. Count redirect separately. Model paging reads only the model page,
retains at and rejects late answers from other windows.

**Evidence (Wave 1B, working tree on task-001)** · Loader awaits only the
administration view; tiles, costs, outcomes, latency and the model page
start together over one window and deployment and stream as separate settled
promises. Overview draws each in its own Suspense/Await with pending,
refused (403) and failed states. `modelsKey` and the `gateway/models` fetcher
are unchanged. DOM proof: `app/routes/tenant-settings-gateway.dom.test.tsx`
covers held costs with visible siblings, refused outcomes with failed latency
and a held model page, a redirect with no panel read, Next reading one model
page over the same window and keeping `at`, and Back reading nothing. Failure
control: both cases fail against the previous aggregate `Promise.all`.
`app/lib/gateway.test.ts`'s `visit` now awaits streamed fields, so statement
counts stay pinned. Open: the board selector above (needs the worker-backed
server) and rejecting late answers from other windows were not run here.

## 9. Manage personal keys and settings · REQ-032, AC-026

**RED** · Add `account pages keys without rediscovery or unrelated counts`.
Enter Account directly as humanInA. Use the existing create action on the
human principal to reach 51 active keys (limit 50). Keep the first
credential page for comparison, never log issued secrets.
Check workspaces on entry and after Next/Previous. Use a separate signedIn admin context in B for Gateway,
expiration and access changes. Seed uniquely named viewers via the same
POST /v1/principals/users request as seed_board, checking /v1/principals/choices
after creating 101 principals (default page 100). Require next. In Gateway Controls
click more-principals, check appended identities against that cursor.
Set then Clear an expiration policy on an eligible test table.
Require no access/counts on these actions or Account entry. Then modify
access and require fresh counts and identity. Today counts or workspace
discovery repeat.

```sh
WYRD_UI_BOARD_FILTER='^account pages keys without rediscovery or unrelated counts$' mise run test:board:ui
```

**GREEN and verify** · In tenant-settings-layout after requireTenantSession
return null counts for Account before the admin read. In shouldRevalidate
skip only the same-section Gateway pagination and expiration Set/Clear
submissions identified by form action and intent. Preserve normal
revalidation on tenant/section changes and access mutations. Keep Account
profile, methods and accessible tenants in tenant-settings-account's
initial loader. Route cursor-only changes to a same-route fetcher using a
keys-only loader branch with the current session and existing key read.
Skip full page revalidation only on that cursor transition. Match returned
pages to tenant and cursor. Drop stale pages on mutation, switch or logout.
Remove duplicated discovery. Rerun after reload, identity change, key
revocation, refused access and sign-out. Confirm persisted policy changes
and the tenant layout's post-action refresh.

## 10. Compare replicas · REQ-032, AC-026

**RED** · Add `replica changes reload metrics alone` to
`app/routes/platform-performance.dom.test.tsx` using the tenant-layout
jsdom memory-router setup with platform loader and a recording consoleRead
session. Return configured status, distinct series for two replicas and
an available slowest trace. Switch replica and go Back, hold an older
reply and tick the existing polling interval. Require the new series,
unchanged trace and no status or trace calls. Today navigation reloads both.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/routes/platform-performance.dom.test.tsx -t '^replica changes reload metrics alone$'
```

**GREEN and verify** · In platform-performance compare URLs excluding
only replica. Skip full revalidation for that GET change. Derive selected
replica from current search params. Use the existing only=metrics fetcher
immediately for a changed configured view and for subsequent ticks.
Key results by section, range and replica and discard older replies.
Avoid a duplicate initial fetch, stale lines or overlapping refresh.
Keep unconfigured and denied branches inert. Preserve full reads for
section/range and identity changes. Rerun with no telemetry, a changed
range and a refused session. Repeat on the real signed-in platform with
configured telemetry and without. Set WYRD_PLATFORM_METRICS_URL to
the test Prometheus-compatible backend scraping both replicas for the
configured run. Verify returned series labels distinguish those replicas. A mocked status alone cannot pass.

## 11. Prove the repaired journeys together · REQ-034, AC-016, AC-028

Integration and preservation check. Run the [repeat controls](../spike-checks.md#repeat-controls)
and attach the paired operation ledger to these steps. Compare the
audit's unchanged surfaces including Card navigation on demand, dashboard
brush, Query and identity. Retain read proofs and any unresolved real-data
gaps. Hand the working routes and selectors to the combined check in
[TASK-002](TASK-002-workstation-visuals.md). Repeat steps 1–10 there
including the first selection of an execution, explicit report, SQL,
correlated Logs and trace Back. No remaining visual work can waive a
failed regression.

## Planning handoff

Revision 4, steps 1–11. Start with step 1’s planned Chromium selector.
Require B’s own names and no A state even after the late reply, with
reload as a control. No dependency on visual code or engine changes.
The packet-only pass mapped discovery, selection, reports and support
to the combined checks. The source pass traced the existing loaders,
URL codecs, real board, worker and SDK owners at 2e3712c5b. Recheck
of FIND-TASK-001-1 through -5 covered producer and cursor identity,
shared board order, dedicated Live seeds, scoped viewer and empty Home
window. Follow the step-specific RED and repeat commands. Worker data
and configured telemetry are execution prerequisites, not observed results.
