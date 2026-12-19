# SQL Workbench layout review

[Interactive mock](index.html) · [Narrow](narrow.png)

Find `p95_ms` for checkout, then select the row to check its service version. Use D to switch themes.

**Approved layout.** Drag the divider to give the query more space, double-click to fit it again, or expand either pane. At 1280 px the table still overflows by 37 px with the schema open. Collapse the schema for more width. Dock the selected row below to compare columns or on the right to scan more rows. Also see expanded results and the chart.

[Databricks](https://docs.databricks.com/gcp/en/getting-started/starter-journey/query-and-explore) documents the left schema browser, Run shortcut and results visualization. [Logfire](https://pydantic.dev/docs/logfire/observe/explore/) provides the observability SQL precedent. The adaptive sizing is a Wyrd proposal based on the space available here.

The [current Workbench](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/query/Workbench.tsx) supplies Results, Chart, Details and Profile. The mock focuses on layout. SQL edits, range changes and Run use fixed example data. Saving and live execution are outside this study. The [agreed Monaco editor](../../ui-architecture.md#agreed-sql-editor) remains the production direction.
