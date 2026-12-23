# Data Card overview

[Interactive mock](index.html) · [Narrow](narrow.png)

**Approved C · Hybrid.** At 1440 × 900 the compact summary leaves 14 complete rows visible. It shows the train, validation and test breakdown without opening a second section.

## Review journey

- Open Parquet. Select Targets to isolate `will_return`. Clear the filter and search for refund or scroll to the last columns. Original positions stay visible. The type filter combines with both controls.
- Expand Split definitions. The three disjoint index ranges cover the declared 1,200,000 rows. Their lengths give 960,000, 120,000 and 120,000 rows. Only show a proportional breakdown when the declaration establishes a partition. For predicates, overlapping ranges or unknown coverage, show the definitions alone.
- Open SQL. Compare the default `monthly` query with first_orders. Both are read-only declarations. The PostgreSQL dialect belongs to this example’s source. The byte count comes from Data stats. The version declares no row count, target or splits.

## Scope and evidence

[MLflow dataset tracking](https://mlflow.org/docs/latest/dataset/) distinguishes a dataset’s source, schema and optional profile. Wyrd’s [Data declaration](../../../../../../architecture/wyrd-design.md#data), [split and SQL types](../../../../../../crates/wyrd-spec/src/card/data.rs) and [field contract](../../../../../../crates/wyrd-spec/src/card/field.rs) supply the facts for these layouts. Type counts describe schema fields. They do not describe the distribution of values.

These are fictional offline examples. Local filters, diagrams and query switching reuse the exact declaration. No rows are fetched, no SQL is executed and no drift judgments are inferred. Relationships illustrate an Artifact reference. Live Files, inbound relationships and evidence navigation remain outside the study and follow the [Data detail design](../../../../../inactive/wyrd-ui-refresh/design/closeout-001-sql/cards/data.md).
