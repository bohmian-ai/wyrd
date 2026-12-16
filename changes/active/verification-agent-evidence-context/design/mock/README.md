# Experiment tracking design mock

UI approved and locked by the maintainer on 2026-11-20, including the final refinements and whole-row Run selection.

One self-contained Svelte 5 preview of the Experiment Card workspace: the run comparison overview, live step
metrics, parameters, the artifact workspace (directory left, preview right), plots, producer hardware and lineage.
It illustrates the product semantics in `../experiment-public-interface.md` and `../notes.md`. The data is sample
data and every server response is simulated. It is not product code. The revised schemas/SQL live in `../experiment-storage.md`, and SDK/read inputs live in `../experiment-public-interface.md`. Fixture Data labels do not require per-metric Model/Data columns; those exact identities are Run associations in the revised design.

## Build and serve

From this worktree's repository root:

```bash
mise exec -C changes/active/verification-agent-evidence-context/design/mock -- node build.mjs
mise exec -- python3 -m http.server 8768 --bind 127.0.0.1
```

Open `http://127.0.0.1:8768/changes/active/verification-agent-evidence-context/design/mock/dist/`.

Run the browser selfcheck from the same worktree root:

```bash
mise exec -C changes/active/verification-agent-evidence-context/design/mock -- node selfcheck.mjs
```

The selfcheck serves the mock itself on an ephemeral local port and writes screenshots to a temporary directory.

`build.mjs` borrows Vite, Svelte and the Fontsource faces from `crates/wyrd/wyrd-server/wyrd-ui/node_modules`, so the
mock installs nothing. Tokens are the generated `brand/theme.css`; `src/app.css` defines layout only and no colour.
`dist/` reads the parent-owned fixtures in place from `../fixtures/`, so serve the repository root (or at least the
`mock/` directory), not `dist/` alone. The build prints one expected warning: `Unknown at rule: @theme`, from the
Tailwind block in the generated theme file, which a browser ignores.

The mock imports two self-contained `wyrd-ai-ui` owners by relative path: `Code.svelte` (with `format.ts::codeTokens`)
colours valid JSON, and `plot.ts::SERIES_COLORS` orders the chart palette. The other components are styled through
the host's Tailwind build, which this standalone preview does not run. `Chart.svelte` is driven by SQL results on a
time axis, so `src/LineChart.svelte` follows its rendering and interaction pattern for step and elapsed-time values
instead of importing it. The mock preserves the existing Wyrd Evidence Thread identity through the same tokens,
fonts, status grammar and control classes; the owning visual system remains
[`brand/DESIGN.md`](../../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md).

## Routes

Everything a link or reload must reproduce lives in the hash. Defaults are omitted.

| Hash | View |
|---|---|
| `#/overview?run&cmp&metric` | Experiment scope: runs table, selected run, comparison of 2–3 runs |
| `#/metrics?run&cmp&metric&x=time&mv=table` | Step or elapsed-time chart, metric list, history table, live status |
| `#/parameters?run&cmp` | Typed key/value table, search, only-differences |
| `#/artifacts?run&path=<run-relative path>&p=<page>` | Directory tree and bounded preview of one file |
| `#/plots?run` | Stored plot images with provenance; a plot opens its file in Artifacts |
| `#/hardware?run` | Producer CPU, memory, network and disk charts with scope and unit |
| `#/lineage?run` | Recorded input/output associations, judgments by exact Model version, source provenance |

`run` is a run id, `cmp` is up to two more run ids, and `?mode=light` before the hash selects the light theme.
Example: `dist/#/artifacts?path=reports/evaluation-report.pdf&p=2`.

## Controls

- **Scope.** Tabs sit in two labelled groups: *Experiment · all runs* (Overview) and *Selected run* (the six run
  tabs, with the run picker). The line beneath states which scope the page describes.
- **Choose and compare runs.** Clicking anywhere on a run row selects it; Enter/Space selects a focused row. Comparison checkboxes act independently, and embedded links retain their actions. Ticking up to two other rows compares them with the selected
  run: metric curves aligned by recorded step, parameter differences, and input/output identity. Chips remove a run.
- **Metrics.** The metric list selects a series; Step / Elapsed time and Chart / Table switch the view; Pause updates
  stops the fixture stream (also in the preview strip).
- **Charts.** Every chart (overview, comparison, metrics, hardware) is one component. Lines are straight segments
  between recorded points; a missing sample is a gap. Moving the pointer over a plot selects the nearest recorded x
  and shows a cursor and a tooltip with the step or elapsed time, each series, its value and unit; a series with no
  sample at that x reads `—`, never an interpolated value. Focus the plot and use Left, Right, Home and End to walk
  the samples; blur or pointer-leave closes the tooltip. Markers are drawn for series of 60 points or fewer. Test
  hooks: `chart-plot` (`data-hover-x`) and `chart-tooltip` (`data-x`, and `data-series` / `data-value` per line).
- **HTML artifacts.** `reports/report.html` and `config/summary.html` open rendered; *Rendered* / *Source* switches
  to the bounded source text (`html-rendered`, `html-source`, and the frame `html-frame`).
- **Artifacts.** Directories expand and collapse and render children only while open; search filters by path. A file
  shows its breadcrumb, format, size, exact source Artifact, Open original, Download and a bounded preview. Below
  900px the directory pane collapses behind *Browse files*.
- **Keyboard.** Every control is a native link, button, input, select or `details`; focus is visible in both themes.
  Wide tables are focusable, labelled scroll regions.

## Real and simulated

| Real in the mock | Simulated or illustrative |
|---|---|
| Small fixture files include `roc-curve.jpg`, `feature-importance.png`, `training.gif`, `microscopy.tiff`, `evaluation-report.pdf`, `predictions.csv`, `config.json`, `notes.txt`, `report.html`; originals are available through explicit open/download actions, and PDF/TIFF previews use PNG derivatives | Every run, metric, parameter, Card reference, judgment and hardware sample; series are deterministic formulas in `src/data.js`. Metric curves carry no added noise; hardware samples keep sample-to-sample variation |
| Sizes of real files come from a `HEAD` request or the fetched bytes; image dimensions from the decoded image | Sizes, dimensions, row and page counts of entries marked `sim` are labelled metadata; no such bytes exist |
| CSV parsing, row paging and column headers for `predictions.csv`; JSON pretty-printing, coloured by the existing `Code.svelte`; invalid or cut JSON and other text shown as plain text nodes | `predictions-full.csv`: each page of 50 rows is generated in the browser after a timer, standing in for a server page |
| GIF pause: the current frame is copied to a canvas; reduced-motion starts paused | `full-audit-report.pdf`: the three fixture page images repeat as stand-ins for 1,240 pages after a timer |
| TIFF and PDF page navigation over pre-rendered PNG page fixtures | TIFF conversion and PDF rendering: the mock converts nothing; the PNG derivatives were made ahead of time |
| Request cancellation: each selection owns an `AbortController`; a stale or cancelled request never writes state | The live run: a 1.5 s timer adds one step until step 100. Nothing is tracked or stored |
| HTML rendered in an isolated frame (`report.html` is a real fixture; the inline `summary.html` carries a script and event handlers that cannot run) | The loading, error, empty and unsupported entries under `preview-states/` and `model/` |

Hardware collection is proposed and not implemented. The Hardware tab shows the intended scope and unit per series
(host CPU, host and process memory, host network per interval, process disk per interval) and leaves the first delta
sample as a gap. A run started without hardware recording shows absence, never zero.

Lineage lists only associations a run recorded. Judgments are shown against the exact Model version they judged; a
run with no Model, or a new version, has no judgment, and older evidence is never presented as validating it.

## Bounded previews in production

The mock shows the intended behaviour; none of this is implemented here.

- **Tables.** The server pages rows (`cursor`, `limit`) and returns column headers with each page. The browser holds
  one page and shows explicit row bounds. Small files may be parsed up to a byte bound, stated beside the table.
- **Images.** Decoding is bounded by pixel count and long edge. Above the bound the server supplies a thumbnail and
  the original is download-only; the browser never decodes the original.
- **TIFF and other formats with uneven browser support.** The server converts bounded pages to a browser format
  for cross-browser previews. The original is never placed in an image element.
- **PDF.** Pages are delivered one at a time by byte range or as server-rendered page images; opening the original is
  an explicit action.
- **Text, JSON, unknown types.** A byte and line bound, rendered as text. Colouring tokenizes the text; artifact
  content is never injected as markup. Unknown binary types offer download with their digest and no inline preview.
- **HTML.** The byte-bounded document renders in an `iframe srcdoc` with an empty `sandbox` (unique origin; no
  scripts, forms, popups or top navigation) and never through host `innerHTML`. A Content-Security-Policy is parsed
  before any artifact byte: `default-src 'none'`, inline CSS, `data:` / `blob:` images and `data:` fonts only, no
  `connect-src`, no external resource of any kind. Links are inert. So markup, CSS and self-contained SVG or
  data-image plots display; JavaScript-driven charts (Plotly, Bokeh and similar exports) and anything fetched from
  a URL do not, and the mock does not claim to support them. *Open original* is disabled for HTML because it would
  load the document in the application origin; Download stays.
- **Requests.** Changing the selection or page cancels the previous request, and a late response is discarded.

## Limitations

- State that is not in the hash (expanded directories, parameter search, table page, pause) resets on reload.
- The run table's order is fixed; sorting and filtering belong to the server query and are not mocked.
- Comparison applies to Overview, Metrics and Parameters. Artifacts, Plots, Hardware and Lineage describe one run.
- The tree uses native `details` navigation (Tab, Enter, Space), not arrow-key tree navigation.
- The fixture inventory mixes churn files with a microscopy TIFF so every format is exercised.
