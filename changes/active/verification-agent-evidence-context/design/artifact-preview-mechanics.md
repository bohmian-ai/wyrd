# Experiment mock and artifact preview mechanics

Status: experiment UI approved and locked by the maintainer on 2026-11-20; production integration remains unimplemented

## Scope
The maintainer requested Claude Fable 5.2 at medium effort to create a fully rendered, interactive Experiment Card overview and its supporting views. The artifact workspace has a left directory tree and a right selected-file viewer. Metrics, parameters, plots, tables, hardware, Run comparison and provenance must be visible through coherent navigation using the current Wyrd design system.

The actual Svelte 5 mock sources live in mock/src; [mock/index.html](mock/index.html) is the build entrypoint and mock/dist is the rendered preview. The user explicitly required the same implementation/rendering approach as /home/thorrester/Documents/GitHub/wyrd/changes/active/verification-workflow-ui/design/mock. The initial vanilla HTML/JS approach was withdrawn on that clarification. It uses illustrative records and real small preview fixtures. Backend discovery, tracking, source authorization, conversion, range serving, and large-file reads remain proposed production behavior. Existing production UI code is not changed. The maintainer approved the final rendered Svelte UI, including the refinements and whole-row Run selection. UI approval remains intact. Tracking schemas and public inputs are now revised in the existing storage/public-interface designs; their amendment does not replace the approved viewer work or authorize implementation before specification approval.

## Preview dispatch
Use the server's verified file format and declared preview capabilities; a filename extension alone does not authorize a decoder or active-content embedding. Resolve and authorize the exact original Artifact file first. Every derived preview retains the original identity/digest and its source location. Plain local mock files contain no private user data.

| File | Browser view | Bounded production delivery |
|---|---|---|
| JPEG/PNG/WebP and browser-supported raster | Fit-to-view image with dimensions and zoom | Initially fetch a bounded resized derivative; enforce decoded-pixel and output-byte ceilings before conversion. Fetch larger resolution/tiles only when explicitly needed. Original download remains separate. |
| Animated GIF | Initially a still/poster with play/pause | Bound decoded frames/dimensions/duration; do not automatically decode every animation in an inventory. |
| TIFF/multipage TIFF | Converted browser-safe page preview | TIFF is not universally browser-native. Convert selected page under decoder/resource limits; paginate pages and retain the original TIFF. |
| PDF | Page viewer and source page count/navigation | Use supported byte ranges and a paged viewer; render only current/nearby pages, bound canvas pixels and release old canvases/requests. An iframe alone is not a complete large-PDF policy. |
| CSV/table | Column headers, bounded rows, page navigation, explicit selected range/total where known | Parse/select on the server under existing resource limits; query/paginate rows rather than downloading a full large file and only virtualizing the DOM. Correct CSV record boundaries require a parser, not arbitrary byte slicing. |
| JSON/text | Escaped text or a bounded structured view | Bound bytes/records, report truncation/continuation and original source references. |
| HTML | Rendered document by default with a Source toggle | Use an isolated sandboxed iframe and restrictive preview policy; never inject into the authenticated host DOM. Rendering HTML is approved user scope; script/network capabilities require explicit supported behavior. |
| SVG or other active content | Approved safe representation or source text | Preserve original source and do not execute it in the authenticated host origin. |
| Audio/video supported by the browser | Native controlled playback where selected | Lazy metadata/media access and range-backed seek; keep autoplay disabled. Not a requirement to create a custom media decoder for this mock. |
| Unsupported, failed, or over-limit content | Metadata, explicit limitation and original download | Do not claim every file is previewable or that a preview failure means the original is invalid. |

Directory inventory is paginated/lazy in production. Selection aborts obsolete requests and stale completions cannot replace the current file. Release object URLs and decoded viewers on selection change. Keep permission decisions, bounds and filenames safe through all derivations and downloads. Native browser decode support is a capability check, not a promise based on extension.

## Live tracking and lifecycle decisions
The user agreed that step metrics become visible during an active Run, recording batches publish automatically, and context exit/end drains remaining records without a public flush helper. The user agreed portable CPU/memory/I/O tracking using the predecessor's portable Rust approach. The user already selected resume of unfinished Runs with terminal Runs closed. These are settled directions; exact schemas remain under design.

## Sources
- [Wyrd UI guidance](../../../../.agents/skills/wyrd-ui/SKILL.md) and [current visual authority](../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md).
- [MDN image formats](https://developer.mozilla.org/en-US/docs/Web/Media/Guides/Formats/Image_types) documents format-dependent browser support including TIFF limitations.
- [PDF.js FAQ](https://github.com/mozilla/pdf.js/wiki/Frequently-Asked-Questions) explains canvas memory costs and range-backed loading.
- [HTTP range requests](https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/Range_requests) documents partial-content delivery.

## Observed mock verification

The Svelte build completed and the mock's real-browser selfcheck passed after the final source edit. The check exercises Run comparison, live fixture progress, all tabs, directory search/selection, CSV paging and a bounded large-table scenario, PDF page navigation, GIF play/pause, cancel/error/empty states, real image/converted-page fixture delivery, no eager GET of original TIFF/PDF files, hash reload, light mode and mobile overflow, with no browser errors or external requests. Independent screenshot review against the supplied verification-workflow mock found no required fixes. Screenshots are temporary outputs of selfcheck, not production visual baselines. Reproduction commands are in [mock/README.md](mock/README.md). No production tracking, conversion or range-serving implementation was exercised.

## Maintainer refinement

The maintainer liked the initial Svelte mock and requested rendered HTML artifact previews, existing UI JSON syntax coloring, and Observe/Verify-style plot rendering and hover tooltips for metric and hardware plots. Reuse Code.svelte for JSON. Apply chart behavior once through the mock's shared LineChart owner; all Overview/comparison/Metrics/Hardware callers consume it. The initial metric fixture deliberately added sinusoidal wobble; remove that synthetic noise at its data source rather than smoothing observations. Existing hardware presentation and meaningful sample variability are retained.

Experiment/Run explanation: the user selects the named Experiment comparison group; each explicit start creates a fresh Run, and explicit resume keeps an unfinished Run's identity. Changing parameters, Model or Data versions does not automatically create an Experiment. These exact inputs/outputs are associated with the chosen Run so comparisons retain their context.

## Locked UI approval

The maintainer explicitly approved and locked the final mock on 2026-11-20. The approved UI covers the Experiment overview and Run comparison; selected-Run metrics, parameters, artifacts, plots, hardware and lineage; left directory/right preview layout; bounded preview and limitation states; rendered HTML with source toggle; existing JSON syntax colors; straight recorded-point charts with metric/hardware hover and keyboard tooltips; and whole-row Run selection with independent comparison controls. Existing Run/source links retain their actions. Enter/Space select a focused Run row.

The final browser selfcheck passed after the row-selection change, including pointer selection outside the Run link, keyboard selection, and comparison-checkbox independence. UI approval locks this presentation and interaction direction. Real tracking, conversion, authorization, range serving and large-file processing still require production implementation and verification. The local mock server was stopped at the maintainer's request.
