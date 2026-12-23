# Run Artifacts · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Hybrid.** Start with a recorded decision, then inspect the
configuration and plot from the same Run. The table references remain visible
while you search files. The cost is less vertical space for folders. For long
table lists, give that section its own bounded scroll area and paging controls.

## Product precedents

- [MLflow’s artifact viewer](https://github.com/mlflow/mlflow/blob/master/mlflow/server/js/src/experiment-tracking/components/ArtifactView.tsx) pairs a tree with a selected artifact viewer and download. A follows this arrangement.
- [Comet’s Assets & Artifacts tab](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/single-experiment-page/) groups assets and offers preview and download by format. B explores a flat list within each category.
- [W&B Tables](https://github.com/wandb/docs/blob/main/models/tables/visualize-tables.mdx) gives structured outputs a dedicated data view. C takes the typed grid from that pattern. W&B’s comparison and filtering features are outside this preview.

## Review journey

1. Switch to no selection to see the normal entry state. The standalone study starts with a selection for comparison.
2. Open Plots page two and select latency-07.png. It opens the same stored file. In the study, clearing the filename search restores the file list.
3. Explore the 150 example files, including 36 plots. Search for `batch-014` or page through reports. Folder counts describe the current file page.
4. Compare a registered table with zero rows and a reference without table access. Only the authorized empty result shows its columns.
5. Review dark mode, laptop and [narrow](narrow.png). Expand the viewer to reclaim navigator space.

## Wyrd boundaries

Follow the [Run output model](../../../../../../architecture/wyrd-design.md#L564),
[Artifacts viewer](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/ArtifactsView.tsx),
[shared file preview](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/FilePreview.tsx)
and [read design](../../product-reads.md#experiments). Load independently paged
files and table references in parallel. Search file paths before paging.
Read only the selected preview. A native table preview checks the current
reference and access, scopes rows to the Run and returns up to 50 rows with
typed columns and truncation status. File downloads apply to files only.

The [HTML](index.html), [CSS](artifacts.css) and [JavaScript](artifacts.js) reuse
the [Metrics fixtures](../run-metrics/metrics.js) and [stored images](../run-metrics/thumbs/).
All data and downloads are local examples. Three table references fit one
page. Additional table pages, server authorization and network reads are
design constraints outside this offline study.
