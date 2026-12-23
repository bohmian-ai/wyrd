# Model Card overview

[Interactive study](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** Start with the model’s declared inputs and outputs. Keep the two schemas side by side at desktop widths. Searching or scrolling the long input list leaves the outputs in view. The compact diagram costs space and introduces a second scroll area for long signatures.

## Review journey

Open Classification and search for `days_since`. Compare `days_since_delivery` with `days_since_last_return`. Only the latter accepts nulls. Check the return probability type while the filter remains active. Switch to Generation and compare the input sequence dimension with the generated length. The output shape describes the declaration, with no prediction or live request involved.

At 1280 px, C keeps both tables visible side by side. Below 940 px of content width they stack, with output names still in the diagram. The example uses local filtering over the exact version’s ordered fields.

## Evidence and scope

[MLflow signatures](https://mlflow.org/docs/latest/ml/model/signatures/) distinguish input and output schemas from concrete input examples. [Comet’s registry](https://www.comet.com/docs/v2/guides/model-registry/using-model-registry/) keeps model versions and assets together.

The [Model declaration](../../../../../../architecture/wyrd-design.md#model), [ModelSpec and SampleInput](../../../../../../crates/wyrd-spec/src/card/model.rs) and [FieldSpec](../../../../../../crates/wyrd-spec/src/card/field.rs) supply the facts. Sample input records a format only. The mock shows Pandas or Torch without inventing sample values. The diagram summarizes the signature and makes no claims about execution or deployment.

These offline examples use fictional versions and Artifact references. Relationships illustrate a declared outbound reference. Files, live inbound relationships and navigation to scoped evidence remain governed by the [Model detail design](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/model.md). No telemetry, drift queries or per-field reads are needed for the signature.
