# Run detail · Overview

[Interactive study](index.html) · [Experiment table](../experiments/index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** For the finished example, an engineer can read the latest accuracy, see how it changed over 500 steps and identify the configuration and source in one desktop viewport. The shorter charts give less room to inspect small fluctuations. Open Metrics for more space.

## Follow the same Run

Open one of these rows in the [approved Experiment study](../experiments/index.html) or use the Run switcher. The top review controls switch examples.

- **few-shot-61** finished in 3m 35s. Read 0.946 accuracy at step 500 beside its history. Check the batch size of 32 and the recorded source below.
- **policy-grounded-62** is running. Step 218 is the latest observation. Duration and end time remain open. Refresh in this offline example returns the same snapshot.
- **short-context-58** failed without recording a metric. Keep parameters, exact Card references, source and end time visible. No failure cause was supplied. If a failed Run has measurements, retain them.

## Evidence and limits

[MLflow](https://mlflow.org/docs/latest/getting-started/intro-quickstart/index.html) brings recorded metrics and parameters together in Run detail. [Weights & Biases](https://github.com/wandb/docs/blob/main/models/track/workspaces.mdx) organizes visual analysis around panels. [Comet](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/single-experiment-page/) offers a single-experiment view based on tracked measurements. [Langfuse](https://langfuse.com/docs/evaluation/experiments/data-model) connects experiment items to traces. Wyrd’s overview can point to the exact Cards recorded with the Run. This study assumes no item-level trace mapping.

The [Run record](../../../../../../crates/wyrd-spec/src/experiment.rs#L1058), [current Overview](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/RunView.tsx#L133) and [history read design](../../product-reads.md#experiments) supply the boundaries. Keep the latest point and step per series. Preserve missing points and identify partial history when paged. Use the grouped read for visible histories. No per-Card fetch is needed for recorded references.

The example uses fictional Run summaries from the Experiment study, illustrative histories and associated Cards. This decision covers Overview only. Lineage opens the [Run Lineage study](../run-lineage/review.md). The remaining tabs give navigation context and limited previews. The charts, Run switcher and Refresh control use offline sample data.
