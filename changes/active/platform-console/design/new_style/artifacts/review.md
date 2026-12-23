# Artifact Card · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Hybrid.** When opening a specific Artifact version, confirm its
declared kind and size, then inspect a stored file without leaving Overview.
Details reveals the remaining declaration and Card metadata.

## Review journey

- The study opens on the same `plots/latency-07.png` used in [Run Plots](../run-plots/expanded-light.png).
  This represents an explicit selection. [Opening without a selection](index.html?empty)
  leaves the viewer idle. Inspect [Details](details.png), filter paths by
  confusion, copy a file hash or download the selected PNG.
- Switch to v0.9.0. The previous selection clears, and only
  this version’s nine files are available. The YAML shows the declaration.
- Choose [External only](c-external.png). The URI can be copied. No external
  fetch, credentials, download, integrity verification or remote browsing is implied.
  If both stored files and an external reference exist, keep both visible.
  Show a zero count only after a successful inventory read.
- Review laptop, [phone](narrow.png) and external on phone.

## Evidence and boundaries

[MLflow’s artifact viewer](https://github.com/mlflow/mlflow/blob/master/mlflow/server/js/src/experiment-tracking/components/ArtifactView.tsx)
pairs its file tree with a selected item and download.
[W&B](https://github.com/wandb/docs/blob/main/models/artifacts/explore-and-traverse-an-artifact-graph.mdx)
shows version, type and file size when inspecting an artifact through lineage.
[Comet](https://www.comet.com/docs/v2/guides/artifacts/using-artifacts/)
supports versioned snapshots, metadata and remote assets. These are precedents
for the individual interactions. The three arrangements are Wyrd proposals.

Use the [Artifact declaration](../../../../../../architecture/wyrd-design.md#L495),
[ArtifactSpec](../../../../../../crates/wyrd-spec/src/card/artifact.rs) and
[authorized file inventory](../../../../../../architecture/wyrd-design.md#L3900).
Show declared fields only when supplied. The Card’s optional integrity string
and size belong to the declaration. Each stored file has its own SHA-256,
content type and byte length. A digest alone conveys no verification result.
Reuse [CardFiles](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/cards/CardPanels.tsx#L189)
and the [file reader](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/FilePreview.tsx).
Keep file browsing scoped to the exact Card version. Run-specific Bifrost
tables and hardware data stay in the Run workflow.

[HTML](index.html) · [CSS](cards.css) · [Interactions](cards.js) · [Fixture inventory](files.js)

This offline study uses fictional declarations, references, IDs and versions.
Sizes and SHA-256 values in the inventory come from the existing 36 local
[plot images](../run-metrics/thumbs/). The filter operates on loaded paths.
The selected-file scenario uses local PNGs. Access control, server reads,
remote resolution and full format coverage are outside the mock.
