# Bifrost Tables

[Interactive study](index.html)

The Model usage draft already selects output tokens. Find the matching input count, check whether it can be null and insert it before the output column. The study starts with `gen_ai` entered and the insertion point prepared. Change the filter or clear it to explore the rest of the schema.

**The maintainer selected C.** Use one selected table and one column filter across both views. Keep the current draft and insertion point when switching. Long names wrap at underscores. The full view keeps all six GenAI matches on single lines. Insert into draft keeps the previous result visibly marked until Run.

## Scope and evidence

[Databricks](https://docs.databricks.com/aws/en/sql/user/sql-editor/write-queries) pairs its editor schema browser with Catalog Explorer. Wyrd already supports [prefix search, table descriptions and column insertion](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/query/SchemaBrowser.tsx). Keep table listing paged and limited to authorized metadata. Read the selected table description on demand and share it between views. Filter its fields locally. No per-table descriptions for a list, row previews or automatic SQL.

The [describe contract](../../../../../../crates/wyrd-spec/src/vala/api.rs#L160) separates declared fields and managed columns. Show correlation columns once under managed. The local snapshot uses four Bifrost signal tables. [Span definitions](../../../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs#L70) give 58 declared fields, including nullable Int64 input and output token counts. The [eight managed columns](../../../../../../architecture/bifrost-design.md#table-and-row-identity) are readable in SQL.

Offline layout study only. Example results are fixed. Run simulates the example, and the prepared insertion includes a comma and newline for the walkthrough. The study does not define SQL formatting or change the approved Workbench controls.
