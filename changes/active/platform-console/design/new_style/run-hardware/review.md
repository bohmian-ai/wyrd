# Run Hardware · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

When a Run slows down, which resources changed at the same time? The maintainer selected
**C**. Scan all four resources at one elapsed time, then expand CPU to inspect
individual cores. The shorter charts leave less room for fine variations than B.

Move the pointer or focus a chart and use the arrow keys to [inspect one instant](aligned.png).
[Expand 64 cores](cores.png) to isolate individual series. Compare gaps
with [recording disabled](disabled.png). Preserve missing samples as gaps.
A coincident spike alone cannot establish the cause of a slowdown.

[Narrow](narrow.png) ·
[HTML](index.html) · [CSS](hardware.css) · [JavaScript and fixtures](hardware.js)

## Evidence and scope

[MLflow](https://mlflow.org/docs/latest/ml/tracking/system-metrics/) and
[W&B](https://github.com/wandb/docs/blob/main/models/ref/python/experiments/system-metrics.mdx)
record system metrics with a Run. [Comet](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/single-experiment-page/)
groups system graphs on the individual Experiment page.
[OpenObserve](https://openobserve-website-preview.openobserve.ai/docs/ingestion/metrics/vector/)
documents host metrics collected through Vector. These precedents support the
resource groupings. The shared cursor and expandable CPU section are Wyrd proposals.

Use the existing [Hardware view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/HardwareView.tsx)
and [metric families](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/experiment-host.ts#L307)
for units and scope. Distinguish host CPU and network from process resident
memory and disk I/O. Transfer values show MiB per interval. No GPU data is assumed.

The standalone study simulates recording enabled for few-shot-61. The
[Run study](../runs/index.html) retains its disabled example. The recorded
fixture fits one [Hardware page](../../product-reads.md#experiments) with
1,676 samples across 70 series. Latest values refer to the loaded samples.
Use the returned cursor for later samples. Never fetch per core. Skip the
hardware read when recording is disabled. The offline controls exercise
presentation only.
