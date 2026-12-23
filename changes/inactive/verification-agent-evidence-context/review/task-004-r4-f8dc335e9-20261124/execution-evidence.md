# Fresh R4 review execution evidence

Candidate `f8dc335e953bb3cd23cda1d1f98d913d92d32f1c`, Linux x86_64.
Root orchestrated checks; fresh reviewers independently interpret findings.
No production or test source was changed during review.

## Existing shared cast test

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
```

PASS 1/1, nextest `772b39aa-04f9-44a4-994a-c6b2291495b2`.

## Existing publication journeys

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
```

Python PASS 1 in 11.82 s. Rust PASS 1, nextest
`f341f979-d691-4f74-a628-ec1fc7b8872f`, 8.467 s. Python uses the native wheel
already built by the implementation; its new List/Struct/zero and partial-call
assertions pass. Review did not rebuild that wheel.

## Reported dictionary caveat: public consumer reproduction

The primary authored `/tmp/wyrd-r4-dictionary-cast-review.py` outside the repository.
Root ran it without editing production or test source:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r4-dictionary-cast-review.py'
```

Source: one Arrow DictionaryArray with int8 key 0 and Float64 dictionary value
1.5. Explicit target schema: plain Int64 column named value. Baseline comparison
is `source.cast(target)`. Actual consumer is public Python Run.log_table with
that explicit schema, followed by normal context completion, Bifrost SQL
readback by Run id and Run status lookup.

Observed:

```text
BASELINE_PYARROW_REFUSED Float value 1.500000 was truncated converting to int64
CANDIDATE_ROWS [{'value': 1}]
CANDIDATE_STATUS finished
```

The script asserts those outcomes and exits 0 to confirm the defect. Exit 0 is
not an acceptance result for the candidate. The target is a supported registered
Int64 schema; no request to register a Dictionary wire column is involved.

## Source checks

Fresh `mise run py:format:check`, `mise run py:lints` (including stub check) and
`mise run py:typecheck` pass. Fresh `git diff --check 9c2a71e48 f8dc335e9` passes.
The implementor's broader experiments unit, fmt/lints/clippy evidence is recorded
in the task; review does not relabel those as freshly rerun. No public schema,
manifest or generated source changed, and TS has no new explicit-schema option.
No benchmark, broad gate, non-Linux execution or Arrow-fork modification.
