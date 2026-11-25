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
| `#/query` | `Query.dc.html`, result grid redone as a plain query grid |
| `#/query?view=chart` | the package's `Chart` component over the same result |
| `#/query?view=details` | the result's terminal frame, request and columns |
| `#/query/chart` | `QueryChart.dc.html` |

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
- Query Table, Chart and Details read one `BoundedQueryResult` and one `bifrost.query` request (`sql`, `params`,
  `deadline_ms`, `max_rows`, `max_bytes`). The canvas's elapsed time, bytes scanned and query id are dropped from the
  status line because no query contract carries them. Chart types are `ChartInputSchema`'s: timeseries, bar, stat, table.
- `#/query/chart` keeps the canvas's drawn time series for a different query (q_08). Its Details tab opens q_07's.
- Change Requests, `ServiceSpec.charts` and query History appear because the canvas shows them; all three are
  externally gated or blocked.
