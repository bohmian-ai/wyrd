# Run Lineage

[Interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** An engineer can check the Experiment, identify the exact Data and Model versions, read the Model judgments and inspect the source commit in one view. The compact diagram leaves room for all four sample judgments and source details at 1440 × 900 and 1280 × 800.

## Review journey

1. From [Run Overview](../runs/index.html), open Lineage. The Run finished. A Verifier failed against `intent-classifier@1.1.0`. Those facts can coexist because the Model version was the subject of verification.
2. Choose **Two versions**. Select v1.0.0. Its empty result applies to the selected interval. Select v1.1.0 and expand a judgment to inspect the full Verifier and execution IDs.
3. Choose No Model. The Data reference and source stay visible. There is no Model judgment request in this case.

The controls above the shell switch fictional fixtures. The standard example reuses the Run identity, commit prefix and Card references from the Run study. Judgment rows, source details and the alternate association sets illustrate the contract. These mocks make no live reads.

## Research and Wyrd boundaries

[MLflow](https://mlflow.org/docs/latest/model-registry) connects a registered model to the originating Run. [Comet](https://www.comet.com/docs/v2/guides/artifacts/artifacts-lineage/) and [W&B](https://github.com/wandb/docs/blob/main/models/artifacts/explore-and-traverse-an-artifact-graph.mdx) use explicit input and output records to show direction. [Langfuse](https://langfuse.com/docs/evaluation/experiments/data-model) connects individual experiment items to traces. These examples support making the exact relationship visible wherever it is recorded.

Wyrd’s [RunCardAssociation](../../../../../../crates/wyrd-spec/src/experiment.rs#L878) contains an exact Card reference. The graph uses plain lines for membership and recorded associations. A Data link alone cannot establish which dataset trained a Model. The source section uses the Run’s Repository, commit, working tree flag and URI. An absent flag remains unknown.

Reuse the [Lineage view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/LineageView.tsx) and [approved read design](../../product-reads.md#experiments). Filter by exact Model UID in the bounded interval from Run start to the frozen end. A selection can include up to 20 Model UIDs and one page contains up to 50 judgments. Keep older pages available. Never infer absence across pages from a partial page, apply another version’s judgments, or turn Model evidence into a Run verdict.
