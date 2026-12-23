# Run Plots · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Gallery.** Scan the Run’s images together and enlarge a plot to
read its axes. The dense grid fits more plots on screen. The navigator is
better when inspecting many files individually. The gallery keeps both
actions available with a separate expand control.

## Review journey

1. The study opens on the first page. Select Next page to see the same
   latency and precision-recall plots shown in the comparison.
2. In C, use the expand icon on `latency-07.png`. [Read the larger preview](expanded-light.png)
   and use the arrow keys to inspect the next image on the loaded
   page. Escape returns to the gallery. Clicking a plot or its filename opens
   the corresponding file in Artifacts, as does Open in Artifacts
   from the expanded view. Back restores the gallery.
3. Review the unavailable preview and empty Run.
   A file without an inline preview still opens in Artifacts.
4. Check laptop, [phone](narrow.png), expanded phone
   and expanded dark mode. Stored images retain their original colors.

## Evidence

[MLflow’s image viewer](https://github.com/mlflow/mlflow/blob/master/mlflow/server/js/src/experiment-tracking/components/artifact-view-components/ShowArtifactImageView.tsx)
opens a larger preview from a stored image.
[W&B media panels](https://github.com/wandb/docs/blob/main/models/app/features/panels/media.mdx)
default to a gallery and also support grid layouts.
[Comet’s image panel](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/visualizations/image-panel/)
organizes images in a comparison grid. Wyrd’s proposals stay within one Run.
The layouts and controls above are design choices for Wyrd.

## Handoff

Keep the [Run file model](../../../../../../architecture/wyrd-design.md#L564),
[Plots view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/PlotsView.tsx)
and [read budget](../../product-reads.md#experiments). A page reads metadata
once for up to 24 stored images. Lazy previews use at most 24 media requests.
Reuse the loaded preview for enlargement. Show the current page count without
a separate total query. The original file and its provenance remain available
through Artifacts. Keep Metrics and Hardware curves separate. The chart pixels
do not supply interactive points, series or step alignment.

[HTML](index.html) · [CSS](plots.css) · [JavaScript](plots.js) · [Shared images](../run-metrics/thumbs/)

The mock reuses the 36 images from the Metrics study and the approved
Artifacts viewer. File sizes come from local images. Times, the Artifact
reference and the unavailable and empty scenarios are illustrative.
Network behavior is outside this offline study.
