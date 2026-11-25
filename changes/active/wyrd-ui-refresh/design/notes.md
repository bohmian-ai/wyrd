# Wyrd UI refresh

Status: exploring

The user asked for this change on 2026-11-24. On the user's direction the preview in [mock/](mock/) ports the approved
`wyrd-ui-main-integration` canvas boards for Home, Service, Service Charts, Data, Model, Query and Query Chart into one
Svelte preview, with every colour mapped to a brand token. See [mock/README.md](mock/README.md). The sections below
on the component-composed mock are superseded by it and await the user's review.

## Problem

- Home, Query, Service, Data and Model are unbuilt (`wyrd-ui-main-integration`
  TASK-006, 008, 010, 011). Agent, Model, Data and Service fall back to the
  generic Card page, which shows only CardFacts and RelationshipList. Home is a
  placeholder.
- The built pages have drifted from their approved designs, and some surfaces
  fail on the live stack (see the next section).

## Review of the built pages

Live dev:full stack, 2026-11-24, 1440px, both modes.

| Page | Keep | Deltas against its approved design | Live bugs |
|---|---|---|---|
| Observe · Traces | The layout as it is: StatStrip, FacetRail, RecordTable, TraceWaterfall drawer | none found | none |
| Observe · Logs | Same layout as Traces | none | Shows "Unable to open this workspace · WYRD_SPEC_500_INTERNAL" |
| Observe · Metrics | Same layout | none | Prints raw JSON: `WYRD_SPEC_400_VALIDATION` "input.range.from: expected string, received null". It must render a stable problem, and the empty range must bind |
| Observe · GenAI | Disabled tab | none | Its route returns 404, which the page labels as a 500 (the same mislabel as `/login`) |
| Verify | List, facets, drawer | Missing from the approved verification mock: the Failed column, the Failed-requirement facet, the Repository facet and grouping, and the held banner | none |
| Execution page | VerificationExecution, VerifierGraph | Missing: the Verifier name as the h1, "triggered by", and the drift window pager | The Verifier definition panel shows `WYRD_STORAGE_404_OBJECT_NOT_FOUND`. This may come from the stale external stack and is not yet reproduced on a fresh stack |
| Verifier Card | VerifierDefinition, RunsOn | "Results in Verify" passes no time range | none |
| Cards list | Keep as built | none | none |
| Prompt Card | PromptMessages, PromptVariables, UsedBy, VersionDiff | none | none |
| Service Card | none (generic page) | Everything in the Service mock | Card blob 404, as on the execution page |
| Navigation rail | Home, Cards, Repositories · Observe, Verify, Query | The canvas shows Changes. It stays out while Change Requests are gated | none |

The refresh does not restyle Observe, Verify, Cards or the Prompt and Verifier
pages. Their work is the deltas and bug fixes in the table.

## Pages mocked from real components

All six use the existing shell, the `.bar` breadcrumb, CardHeader with tabs,
and the `1fr 360px` main/side grid from `cards/detail/+page.svelte`. The
right-hand rail always ends with RelationshipList and CardFacts. Each figure
has a source line with "Open in Query ↗" that reproduces it.

| Page | Task | Built from | Adapted from the canvas |
|---|---|---|---|
| Home | TASK-011 | Attention panel, a Services table with Sparkline and StatusMark, StatStrip (last 1h), kind counts, recently registered CardRefChips | "+ New Change Request" removed (gated). A Service with no telemetry names the missing `wyrd.service.card_uid` |
| Query | TASK-006 | Catalog tree (`bifrost.*` namespaces; `workload_card_uid` and `subject_card_uid` tagged as Card), starter queries, SQL editor with binds and BoundedQuery limits, Table / Chart / Details over one result (RecordTable with labels, Chart) | History is disabled (blocked on TASK-006). No saved queries. "Add to Service charts" removed (`ServiceSpec.charts` is gated) |
| Service | TASK-010 | Needs attention, StatStrip by `workload_card_uid`, Components composition, a By component table grouped by `subject_card_uid`, a Verification table; rail: Deployment, Telemetry correlation with the `OTEL_RESOURCE_ATTRIBUTES` line | Charts tab and Change Requests removed (gated). No pass-rate targets |
| Agent | TASK-008 | Composition (prompt → agent → route), StatStrips for invocations and model usage, Verification table, RecordTable of `invoke_agent` spans | Keeps PromptMessages for the referenced prompt, which the built generic page has today |
| Model | TASK-008 | Interface (inputs → loader → outputs), ArtifactTable, a telemetry StatStrip that shows its empty state with the `wyrd.run` snippet, a Drift EmptyState | No "verified by" (a Model has none). Drift waits on TASK-007 |
| Data | TASK-008 | Schema table with drift StatusMark per column, a PSI-per-window Chart, Declared facts; rail: Baseline for (from the Verifier drift `baseline_ref`), Statistics (`spec.stats`) | Drift reads `results` ⋈ `execution_outputs` by `binding_id`. There is no `result_features` table |

## New components

Each needs a `components.json` contract, an export, a fixture and a test, per
the `wyrd-ui` skill. Their mock sources are in `mock/src/`.

| Component | Owner task | Mock source | Notes |
|---|---|---|---|
| AttentionList | TASK-011, TASK-010 | `Attention.svelte` | A Panel of rows: StatusMark badge, what and detail, since. One server query |
| SourceLine | all new pages | `Source.svelte` | The footer Chart and RecordTable already draw, extracted so tables and facts can use it |
| CompositionGraph | TASK-008, TASK-010 | `Composition.svelte` | Node boxes and edges from the spec. Could reuse the VerifierGraph flow pieces instead; to decide in the plan |
| SignalBreakdownTable | TASK-011, TASK-010 | the Service tables in Home and Service | Rows grouped by a Card uid column |
| VerificationBindings | TASK-008, TASK-010 | the Verification tables | Bound Verifiers with their last-6h result |
| ModelInterface | TASK-008 | the Model Interface panel | |
| TableCatalog, QueryEditor | TASK-006 | `Query.svelte` | The catalog reads the existing `GET /bifrost/tables` endpoints |
| CardInventorySummary | TASK-011 | the Home Cards panel | |
| Topbar | — | none | Still `status: spec` in `components.json`. The mock uses the bar the built pages already have |

## Constraints and non-goals

- `brand/DESIGN.md` applies unchanged. The mock imports the package's
  `theme.css` and nothing else.
- The server owns meaning. Every number in the mock is a bounded Bifrost query
  or a Card field.
- Out of scope while gated: Change Requests, Service charts, query history,
  saved queries, pass-rate targets, previous-period comparisons, likely-cause
  hints.

## Decisions and alternatives

- Proposed: this packet owns no page design of its own. The mocks become the
  approved designs for TASK-006, 008, 010 and 011 in
  `wyrd-ui-main-integration`, and its canvas stays the reference for anything
  not mocked here. The rejected alternative was a separate page system that
  restyles every page. The user rejected that direction.

## Open questions

1. Does this packet close once those four tasks adopt these mocks, or does it
   also carry the Observe, Verify and execution-page fixes from the review?
2. CompositionGraph: a static row of boxes, as mocked, or the Svelte Flow graph
   VerifierGraph uses?
3. Agent page: keep the referenced prompt's messages inline, or link to the
   Prompt Card only?
4. Narrow widths (390px) are not mocked. Mock them now, or at spec time?

## Handoff

Not ready for `$wyrd-spec` until the user rules on the mocks and on question 1.
