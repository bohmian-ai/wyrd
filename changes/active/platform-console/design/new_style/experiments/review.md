# Experiment overview · Runs

[Open the interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** An engineer comparing a baseline against two candidates can see and remove each selected Run even when the table shows another page. The selection bar costs one row while active. It disappears when cleared.

## Try the workflow

The same fictional `refund-evaluation@1.0.0` has 62 Runs. The study opens with two selected to expose the decision. A real visit starts with no selection.

1. Open Columns and add temperature. Sort by a metric or start time. Missing metrics stay blank as an em dash and sort last. The UI assigns no quality direction.
2. Go to the next page and select `strict-citations-11`. Three names remain visible and further selection is disabled.
3. Search for baseline. Only the current page is searched by Run name or ID. Status and sort apply before paging. Clear one selection directly from the bar or open the [comparison study](../run-comparison/review.md).
4. On narrow screens scroll the table horizontally for metric columns. The selection controls stay in view.

## Product evidence

- [MLflow Tracking](https://mlflow.org/docs/latest/tracking) puts Run listing, search, metrics and comparison under an Experiment. A explores the dense list pattern.
- [Weights & Biases workspaces](https://github.com/wandb/docs/blob/main/models/track/workspaces.mdx) pair Run tables with visualization panels. [Comet](https://www.comet.com/docs/v2/guides/experiment-management/analyze-experiments/) provides common metric panels and selection for comparison. B adapts these patterns to the current page. Each point represents one latest value at that Run’s start position. Gaps have no invented values.
- [Langfuse](https://langfuse.com/docs/evaluation/experiments/compare-experiments) separates selecting runs from investigating their differences. C applies that workflow with an explicit list of selected names. The precise layout is a Wyrd proposal.

## Wyrd boundaries

Reuse [Run summaries](../../../../../../crates/wyrd-spec/src/experiment.rs#L1012), the [Runs view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/RunsView.tsx) and the [approved read design](../../product-reads.md#experiments). The latest metric points can come from different steps. Step is the greatest recorded step among those points.

This offline study illustrates the Runs tab. The three example rows in the [Run study](../runs/review.md) open their Overview mocks. Other rows open small previews. Compare opens the [Run comparison study](../run-comparison/index.html) in selection order. A comparison takes two or three distinct Runs from the exact Experiment version. No dashboard editor, automatic winner, cross-Experiment comparison or new read is proposed.
