# UI refresh design preview

The remaining `wyrd-ui-main-integration` pages, ported from its approved canvas
(`changes/active/wyrd-ui-main-integration/references/canvas/`) into one Svelte preview inside the Wyrd shell:

| Hash | Canvas board |
|---|---|
| `#/home` | `Home.dc.html` |
| `#/service` | `Service.dc.html` |
| `#/service/charts` | `ServiceCharts.dc.html` |
| `#/data` | `Data.dc.html` |
| `#/model` | `Model.dc.html` |
| `#/query` | an analytics workspace replacing `Query.dc.html` and `QueryChart.dc.html` (see below) |

Each page in `src/pages/` is the board's markup with every colour and font replaced by a brand token from
`theme.css`, so the preview renders in light and dark. The board's one gradient (the Data and Model hero) is dropped,
and the shell uses the product logo instead of the canvas's WYRD tag. Values are the canvas's illustrative values.
Links between these pages work; links to other pages open a placeholder.

```bash
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node build.mjs              # writes dist/
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs          # every page, both modes, no errors
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs --shots  # also screenshots to $TMPDIR
```

Open `dist/index.html` over any static server; add `?mode=light` for light mode.

## Limitations

- Controls inside the pages are static, as in the canvas: chart-type pickers, the chart editor, filters and Run do
  nothing. The page tabs navigate, and the Query chart-type buttons switch the real `Chart`.
- Query is an analytics workspace, not a canvas port: a schema browser of the tables `bifrost.list_tables` returns
  (`bifrost.traces.spans` described field for field), the SQL panel with its `$n` binds (its bottom handle resizes it by
  drag or ArrowUp/ArrowDown), and the results below. `?q=by-service|over-time|tokens` picks an example;
  `?view=chart|details` picks the view. Results is a typed grid in the brand's table vocabulary (type marks, row numbers, aligned numbers, page sort as `RecordTable` sorts authored SQL); Chart is the package's `Chart` with a builder over `ChartInputSchema` (type, x, y, series, unit, title); Details
  is the `BoundedQueryResult` terminal, the `bifrost.query` request and the columns. Run, the editor and the time range
  are static. Nothing shown comes from outside those contracts.
