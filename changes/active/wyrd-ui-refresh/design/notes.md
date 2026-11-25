# Wyrd UI refresh

Status: exploring

## Problem

- Home, Query, Service, Data and Model are unbuilt (`wyrd-ui-main-integration`
  TASK-006, 008, 010, 011). Agent, Model, Data and Service fall back to the
  generic Card page, which shows only CardFacts and RelationshipList. Home is a
  placeholder.
- The built pages have drifted from their approved designs, and some surfaces
  fail on the live stack (see the review below).

## Desired outcome

The unbuilt pages look and read as the preview in [mock/](mock/) does, in both
modes, on brand tokens only, showing nothing the Wyrd and Bifrost contracts do
not provide. See [mock/README.md](mock/README.md) for routes and how to run it.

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

## Proposed implementation

The mock is the approved look for these pages; the build happens in the
`wyrd-ui-main-integration` tasks that own them.

| Mock route | Owner task | Source |
|---|---|---|
| `#/home` | TASK-011 | `mock/src/pages/Home.svelte` |
| `#/service`, `#/service/charts` | TASK-010 | `Service.svelte`, `ServiceCharts.svelte` |
| `#/data`, `#/model` | TASK-008 | `Data.svelte`, `Model.svelte` |
| `#/query` | TASK-006 | `Query.svelte`, `query-examples.js` |

Home, Service, Service charts, Data and Model are the canvas boards with every
colour mapped to a token and the Data/Model hero gradient dropped.

### Query

An analytics workspace (Snowflake worksheets, BigQuery console, Beekeeper
Studio as references), on the brand's panels and tokens:

- **Schema browser** (left, 296px): `bifrost.*` namespaces → tables with
  column counts → columns as name plus Arrow type in muted text
  (`FixedSizeBinary` shortened to `Binary`; the full type is the title). A
  table's own fields and the 7-column Wyrd envelope list separately. The table
  the SQL reads is highlighted. Filter box; Examples below. Reads the existing
  `GET /bifrost/tables` endpoints.
- **Header**: time range (binds `$1`/`$2`), Limit (`max_rows`), Copy SQL, Run.
- **SQL panel**: highlighted editor on `--surface`/`--text` in both modes
  (keywords and binds in `--declare`; strings and numbers in code colours on
  the dark field only); a binds strip; a bottom handle resizes it by drag or
  ArrowUp/ArrowDown (`role="separator"`).
- **Results / Chart / Details** tabs over one `BoundedQueryResult`, with the
  terminal status, row count, query class, `max_rows` and CSV. History shows
  disabled.
  - Results: headings with name and Arrow type, row numbers, right-aligned
    formatted numbers, 1px column rules, muted `NULL`, heading sort in the page
    (as `RecordTable` already sorts authored SQL), footer with rows, columns and
    order.
  - Chart: the package `Chart` plus a builder that edits only
    `ChartInputSchema` fields (type, x, y, series, unit, title).
  - Details: the terminal frame and `source_completion`, the `bifrost.query`
    request fields, the same read from the CLI, and the columns.

Proposed for the build: extend `RecordTable`'s authored-SQL mode with the
Results treatment above rather than adding a second table component, so
Observe's SQL lists and Query share one grid.

## Constraints and non-goals

- `brand/DESIGN.md` applies. The mock imports the package's `theme.css` and
  nothing else.
- The server owns meaning. Every number is a bounded Bifrost query or a Card
  field; the chart plots rows as returned.
- Out of scope while gated: Change Requests, Service charts, query history,
  saved queries, pass-rate targets, previous-period comparisons, likely-cause
  hints. Chart aggregate, sort and axis labels are not in `ChartInputSchema`.

## Decisions and alternatives

- User, 2026-11-24: aligned with the UI in the mock.
- User: Query is an analytics workspace, not the canvas port, and every field
  it shows comes from an existing contract. Card uid links and correlation tags
  in Query were rejected as overkill.
- User: the editor must not be dark in light mode; a type legend of symbols was
  rejected because readers cannot decode it.
- User: "Open in Query" must not appear where it leads nowhere. Done in
  `packages/ui`: `Chart` and `RecordTable` draw it only when the host passes
  `onaction`; `components.json` and `ui-library.test.ts` updated;
  `mise run ui:check` passes. This also removes the dead link from the live
  `/query` route. Uncommitted.
- Rejected: a separate page system that restyles every page.

## Standards conflicts

- `brand/DESIGN.md` (Color semantics): "Code blocks sit on the dark panel
  field in both modes." The Query editor is a work surface, not a code block,
  so it follows the page surface. Disposition: revised. DESIGN.md (Tokens &
  modes) now says an editor is a work surface on `--surface`/`--text` in both
  modes.

## Open questions

1. Does this packet close once TASK-006, 008, 010 and 011 adopt the mock, or
   does it also carry the Observe, Verify and execution-page fixes from the
   review?
2. `#/service/charts` is in the mock, but Service charts (`ServiceSpec.charts`)
   is gated. Keep it as the future design, or drop it from this packet?
3. Narrow widths (390px) are not mocked. Mock them now, or at spec time?

## Handoff

Not ready for `$wyrd-spec` until questions 1 and 2 are answered.
