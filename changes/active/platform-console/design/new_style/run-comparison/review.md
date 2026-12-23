# Compare Runs

[Interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** The Run names, statuses and last steps remain visible as you scroll. A single row of compact charts leaves room for exact values, changed parameters and source commits. At 1440 × 900 this example fits without scrolling. On a laptop the pinned identities keep the source rows aligned with their Runs.

## Review the comparison

- Open the [three-Run example](c-light.png). Relative to `baseline-60`, `few-shot-61` recorded 0.073 higher accuracy, 222 ms higher latency and 0.076 lower recall. Both parameters and source changed, so these differences alone cannot establish causality.
- `no-examples-55` stopped at step 73. Its orange latency curve ends there. Its other metrics have no value or delta. Each delta compares the latest two available values, which may come from different steps. Missing reference values suppress the corresponding deltas.
- Switch to elapsed time to see how long the Runs took to reach their final recorded points. Focus a chart and use left or right for points and up or down for series. All parameters includes the shared seed. The filter affects only parameters.
- Try two Runs or a running third Run. The running Run stops at its latest recorded step. Use [the Experiment table](../experiments/index.html) to try another selection order. The first selected Run is the reference.

## Evidence and boundaries

[MLflow](https://mlflow.org/docs/latest/tracking/) groups Run analysis under an Experiment. [Comet](https://www.comet.com/docs/v2/guides/experiment-management/analyze-experiments/) supports side-by-side inspection across tabs. [W&B Run Comparer](https://github.com/wandb/docs/blob/main/models/app/features/panels/run-comparer.mdx) exposes configuration and metric differences. [Langfuse](https://langfuse.com/docs/evaluation/experiments/compare-experiments) compares candidates against a baseline. These references informed the layouts. The reference order and missing-value behavior come from [Wyrd’s comparison view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/CompareView.tsx).

The mocks use fictional Run summaries from the Experiment study and illustrative point histories, Card associations and a shared seed. They simulate interaction locally. The [approved read design](../../product-reads.md#experiments) batches two or three distinct Runs from one exact Experiment version, then up to twelve Run/metric pairs. Four charts for three Runs fit that bound. Show all latest values even if only some histories are loaded. Preserve history limits and gaps. No automatic winner or implicit metric direction.
