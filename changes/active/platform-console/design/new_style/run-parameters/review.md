# Run Parameters · C selected

[Interactive study](index.html) · [Rebuild references](../references.md)

**Selected · C, Hybrid.** Keep scalar values aligned with their types. Start
with [compact summaries](collapsed.png) and expand a JSON value in its row.
The main examples show `few_shot` already open so reviewers can compare
the same recorded value. Expansion moves later rows down.

## Review journey

- Compare the top-level key `few_shot.count`
  (3) with the `count` property inside `few_shot` (5). Both must remain visible
  as independent recorded values. The deliberately different numbers illustrate a naming collision.
- Choose 240 parameters. Filter by threshold.refunds to narrow
  to 37 keys. Search for [stratified](c-search.png) to reveal the nested value.
  Clear the search to restore the full set. No matches and
  no recorded parameters have different explanations.
- Compare dark mode, laptop and [narrow](narrow.png).
  Check the complete integer `9223372036854775806`.

## Product precedents

[MLflow](https://mlflow.org/docs/latest/getting-started/intro-quickstart/index.html)
surfaces hyperparameters on the Run overview. [W&B](https://github.com/wandb/docs/blob/main/models/track/config.mdx)
documents pinned overview keys and dotted names for flattened nested configuration.
[Comet](https://www.comet.com/docs/v2/guides/comet-ui/experiment-management/single-experiment-page/)
provides a dedicated hyperparameter view and shows the last reported value.
Wyrd retains its first recorded value. Keep the approved Overview summary
and use the full Parameters tab for discovery. Expand matching values during search.

## Wyrd boundaries

Reuse the [Parameters view](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/experiments/ParametersView.tsx)
and [comparison rows](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/experiment-host.ts#L448)
for sorted keys, types, read-only values and key/value filtering. Keep differences
in [Compare Runs](../run-comparison/review.md). The [Run detail](../../product-reads.md#experiments)
already supplies parameters. Searching and expanding require no additional reads.

The [contract](../../../../../../crates/wyrd-spec/src/card/common.rs) uses
`int`, `float`, `str`, `bool` and `json`. Preserve [signed 64-bit precision](../../../../../../architecture/wyrd-design.md#L565)
through decoding, rendering, filtering and comparison. The offline study stores
the example integer as exact decimal text with its `int` discriminator. It
demonstrates display only. It cannot establish production transport precision.

The [HTML](index.html), [CSS](parameters.css) and [JavaScript](parameters.js)
reuse the existing Run header and sample batch size and temperature. Other
values are illustrative. The three fixture sizes are review controls.
