# Logs explorer review

[Interactive study](index.html)

## Did the payment fail?

The selected billing log reports a timeout at 14:59:46.328 UTC. Read upward in the newest-first list. A retry received HTTP 201 at .481 and checkout returned HTTP 200 at .557. Open **POST /checkout** in the inspector to see the failed attempt selected beside its successful sibling in the existing waterfall. Back restores the log list and selection. Unlinked records have no trace action.

## Layout decision

The maintainer selected **B by default with C available**, using the same resizable dock and orientation preference as Trace detail. Open Logs with the inspector closed unless a log was selected. The review opens on the timeout to compare the same moment. Keep the log's own fields in view until the user explicitly follows the trace.

Counts are from the 1440 × 900 mock, with 36px rows, wrapping off and study controls hidden. The closed list also shows 13 rows. The right layout fits nine rows at 1280 × 800 with study controls present. Narrow screens stack the inspector under the list.

## What the products do

| Product | Documented behavior | Wyrd application |
|---|---|---|
| [OpenObserve Logs](https://openobserve.ai/docs/user-guide/data-exploration/logs/logs/) | A histogram shows events over time. Selecting a row opens Source Details with JSON and table views. Wrapping is optional. | Keep severity volume above results. Offer Wrap, readable fields and Raw. |
| [Pydantic Logfire Live](https://pydantic.dev/docs/logfire/observe/live/) | A trace-oriented stream opens a detail panel with an orientation control. Its [logging example](https://pydantic.dev/docs/logfire/instrument/python/add-manual-tracing/) shows the selected log on the right. | Reuse the trace dock. Keep Logs as a chronological list of records. |
| [Sentry Logs](https://docs.sentry.io/product/logs/) | Expand properties, promote fields to columns and open the associated trace. | Compare inline expansion in A. Link to the recorded trace and exact span when available. Keep columns limited to fields already returned. |

The default dock is a Wyrd recommendation based on the comparison. The products differ on placement.

## Proposed behavior

- Time, severity, service, message and trace link occupy one line. Retain the exact timestamp and row ID for retrieval even when the table displays milliseconds. Severity has a text label and symbol. The chart uses the existing [severity grouping](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1665). Preserve the original severity in detail, including unfamiliar values. The fixture illustrates four groups.
- Drag across the histogram to narrow time. Combine service and severity filters, switch order, show or hide columns, wrap lines, inspect Attributes, Resource and Raw, and follow a linked span. Long messages stay readable in the inspector. The active result and list position survive a trip to the waterfall.
- Keep the agreed [read budgets](../../backend-reads.md#observe). The list and severity histogram use two parallel HTTP requests and two Bifrost statements. Opening or switching a record adds one request and one statement. Open facets are separate on-demand reads. Closing, wrapping, docking or switching already loaded fields adds none. Log evidence comes from Bifrost.
- This is a standalone visual study with synthetic records. The WHERE menu offers sample predicates. Live changes control state only. No ingestion, remote queries, general SQL editor, durable links or production navigation are implemented.
