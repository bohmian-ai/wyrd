# Bifrost · Saved queries and charts

[Interactive study](index.html) · [Narrow](narrow.png)

Start with **Checkout spans** edited. Find **Checkout latency**, check that it is revision 7, open it and run it. Return to the draft and confirm that the last line still says `LIMIT 10`. Use the study controls to change layouts and themes. The chart tab is selected initially for this exercise.

**The maintainer selected C.** Use the [dashboard discovery](../dashboards/review.md) layout. Keep Recent in opening order and the library in last-saved order. Collapse the sidebar to move the Service family selector into the toolbar. Keep the draft available while browsing within the same session. Clear it and Recent at the existing identity boundary.

Search for checkout → Open the definition → Run the chart → Return to the draft

## Evidence and limits

[OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/logs/logs/) keeps saved views in the log workspace. [Logfire Live](https://pydantic.dev/docs/logfire/observe/saved-searches/) separates recent and saved searches. [Databricks](https://docs.databricks.com/aws/en/sql/user/queries/) provides a dedicated query list and workspace browsing. Combining these patterns is a Wyrd proposal.

- [Wyrd’s asset list](../../../../../../crates/wyrd-spec/src/analytics.rs#L1094) accepts one kind, a Service family, archive inclusion and a cursor. Use one selected kind per page. [Summary metadata](../../../../../../crates/wyrd-spec/src/analytics.rs#L966) supplies every row. No SQL execution or definition fetch per row. Retain Older whenever a cursor exists. A complete service picker needs an authorized source beyond the visible page.
- Cross-page title search needs a filter on the server before pagination. Reuse that change with dashboard discovery. The study filters local fixtures.
- [Opening an asset](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-query.tsx#L11) restores the definition without executing SQL. [Definition access and data access](../../../../../../architecture/wyrd-security-posture.md#saved-analytics-access) stay separate. Recent is a shortcut, never a permission grant.
- This offline prototype keeps one editable draft in memory, shows read-only saved definitions and uses fixed illustrative output for Run. Refresh resets the prototype. The study covers finding and reopening work. It does not change saving, revisions or permissions.
