# Run Metrics at scale

[Interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** Keep names, latest values and steps visible while inspecting one history. C shows one full history at a time and keeps the next selection close.

## Review one large Run

This offline example extends `few-shot-61` with fictional data. It preserves the four headline values from the earlier study. The top review strip reports fixture sizes. Production tabs can page through the available inventory without an extra count request.

1. Open Overview. Its four charts lead to the corresponding metric. **View all metrics (48)** opens the full workspace. The example keeps the four familiar metrics first. This does not establish a metric ranking or a pinning feature.
2. Search for `latency` and open latency_ms. The summary shows 621 at step 500. The loaded chart ends at step 199. Load two more pages to see all 501 points. Switch to elapsed time or the exact values table. Neither change requires another history read.
3. Open Plots. The 36 stored images appear across two pages of 24 and 12. Select `latency-07.png` on the second page to open the same file in Artifacts.
4. The 150 files include those 36 images. Browse three pages of 50 files or search file paths. The mock covers files and images. Native table inspection remains a separate part of the Artifacts design.

## Evidence and scope

[MLflow](https://mlflow.org/docs/latest/tracking) supports exploring Run metrics and parameters. [W&B](https://github.com/wandb/docs/blob/main/models/track/workspaces.mdx) combines tables and panels. [Comet](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/single-experiment-page/) provides metric panels within a single experiment. [Langfuse](https://langfuse.com/docs/evaluation/experiments/compare-experiments) uses search to narrow investigation of recorded scores. These are design references. The specific layouts and limits belong to this Wyrd study.

C reuses the existing [metric selector, axis and table](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/MetricsView.tsx), [plot gallery](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/PlotsView.tsx) and [artifact viewer](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/ArtifactsView.tsx). The [read design](../../product-reads.md#experiments) allows 200 points per history page. A needs no histories until selection. B can use one grouped read for six visible histories. C uses a single selected history. Reuse already loaded points. The prototype simulates paging locally. Production file search must precede paging at the server.
