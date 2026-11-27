# Fresh R3 review executions

Candidate: `9c2a71e48c69a2d10221e52e6ebbef097101e95d`. Linux x86_64.
These checks were orchestrated by root; independent reviewers own interpretation.
No production or test sources were edited. Repository lifecycle commands provisioned
and removed their test services. Temporary reproductions were authored outside the
repository by the closure reviewer. Their expected assertions prove the defects,
so reproduction exit 0 is not a behavioral acceptance result.

## Focused queue and client tests

```sh
mise exec -- cargo nextest run --locked -p wyrd-queue --lib -E 'test(=queue::tests::oversize_split_preserves_rows) | test(=queue::tests::arrow_sealing_reserves_the_encoding_overlap_first) | test(=queue::tests::an_ambiguous_retry_resends_the_same_producer_contexts) | test(=producer::tests::admitted_rows_cannot_take_the_sealing_headroom)'
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=bifrost::handle::tests::shutdown_waits_for_admitted_direct_write) | test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
```

PASS 4, nextest `825031ab-6f54-447c-80c7-3dfa6f4c69ae`.
PASS 2, nextest `49ee9080-d25a-45eb-b57f-c537abc5e6b5`.

## Existing user journeys

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards) | test(=experiment_tracking::portable_rows_record_a_typed_table)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards tests/integration/test_experiment_tracking.py::test_portable_rows_record_a_typed_table'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^(a trial publishes outputs and links Cards|portable rows record a typed table)$"'
```

Rust PASS 2, nextest `fa933e43-a529-4c27-abfe-333ccebfa984`.
Python PASS 2 in 15.31 s. TypeScript PASS 2, 8 unselected, in 9.82 s.
Python/TS journeys used the native artifacts already present after the submitted
implementation builds. Scalar refusal cases freshly pass through Python. Review
TS typecheck subsequently invokes its task-owned native build dependencies.

## Public Python nested-cast reproduction

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r3-nested-cast-review.py'
```

Input List: `pa.table({'value': [[1.5]]})`, target value `pa.list_(pa.int64())`.
Input Struct: `pa.table({'value': [{'x': 1.5}]})`, target value
`pa.struct([('x', pa.int64())])`.
For each, baseline `source.cast(schema)` raises ArrowInvalid. Candidate public
`run.log_table(source, name='values', schema=schema)` succeeds, the Run context
ends normally, and Bifrost SQL reads the recorded value by Run identity.

Observed (exit 0, reproduction confirmed):

```text
BASELINE_PYARROW_REFUSED list Float value 1.500000 was truncated converting to int64
BASELINE_PYARROW_REFUSED struct Float value 1.500000 was truncated converting to int64
CANDIDATE_ROWS list [{'value': [1]}]
CANDIDATE_STATUS list finished
CANDIDATE_ROWS struct [{'value': {'x': 1}}]
CANDIDATE_STATUS struct finished
```

## Public Python signed-zero preservation reproduction

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r3-signed-zero-cast-review.py'
```

Input `pa.table({'value': [-0.0]})`, target value int64. Baseline PyArrow accepts
and yields zero; candidate public log_table raises the experiment invalid-input
error. Exit 0 confirms the unexpected refusal:

```text
BASELINE_PYARROW_ACCEPTED [{'value': 0}]
CANDIDATE_REFUSED WYRD_EXPERIMENT_422_INVALID_INPUT data: column value holds a fractional value Int64 would truncate
```

## Source checks

Fresh `git diff --check 67861a593 9c2a71e48` passes. Fresh
`mise run py:format:check` and `mise run py:typecheck` pass. Fresh
`mise run ts:format:check` and `mise run ts:lints` pass. Fresh `mise run ts:typecheck` passes (22.98 s), including its task-owned native
build dependencies, SDK, support-desk app and docs examples.

The implementor's full queue, Rust fmt/lints/dependency and napi results are
submitted evidence, not represented here as independently rerun. No broad gate,
benchmark, non-Linux execution or new allocation mechanism was introduced.
