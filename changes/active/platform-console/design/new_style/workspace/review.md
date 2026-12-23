# Dashboard workspace review

[Interactive mock](index.html)

## Change the latency chart

Open Checkout health, choose **Edit** and select Request latency. Change the measure to p99. In C, expand the editor to compare the SQL with the larger preview. **Done** returns to the draft. **Save** commits the dashboard revision in memory. **Discard** restores the last saved dashboard. The top study controls are for comparison only.

The maintainer selected **C**, with B as its expanded state. Use a shared, full-width dashboard in View mode. Only expose layout handles while editing. At 1280 × 800, the inspector moves below the grid so the grid remains editable. On [narrow screens](narrow.png) stack panels and hide move and resize handles.

[OpenObserve](https://openobserve.ai/docs/user-guide/analytics/dashboards/panels/panel-management/) separates rearranging panels from editing an individual visualization. [Grafana’s panel editor](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/panel-editor-overview/) combines a preview, query area and options. The proposed inspector combines these conventions with Wyrd’s existing layout.

## Review the other states

- Use the title handle to move a panel or its corner to resize. Focus the handle and use arrow keys to move or Shift plus arrows to resize. The mock uses the [existing grid geometry](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/layout.ts) of 12 columns, 40px rows, 12px gaps and a 720px minimum editable width.
- Add panel offers saved charts and an illustrative inline chart draft. Request volume uses saved chart r7. **Use r8** changes the dashboard draft’s pin. A panel title override stays local. The [chart contract](../../../../../../crates/wyrd-spec/src/analytics.rs#L339) distinguishes exact saved revisions from inline charts.
- Choose Conflict to see a revision conflict. Preserve the draft and offer comparison, duplication and an explicit save over the newer revision. Follow the [existing dashboard owner](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-observe-dashboard-detail.tsx) for access checks, chart placement, revisions and conflicts.
- The mock uses synthetic series and illustrative SQL. Changes to controls redraw local fixtures. Preview does not run SQL. The time brush, draft edits, placement and pins are local. Revision comparison, duplication and sharing are illustrative. Reload resets the study. The inline authoring controls are proposals. The existing new-chart workflow saves a chart and places its pinned revision.
