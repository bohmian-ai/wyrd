# Fresh R5 review execution evidence

Wyrd candidate `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`; Arrow candidate
`ede787d7bf407ab4083e656e2859e3154c9bcf1c` in
`/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`, branch wyrd-production.
Primary Arrow checkout remains at the old pin; all fork checks below target the
actual candidate worktree. Linux x86_64. Root orchestrated checks; independent
reviewers interpret coverage and findings. No production source was edited.

## Arrow owner checks

```sh
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib without_fractional_truncation
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
```

Focused new-policy cases PASS 3/3: float, decimal and nested forwarding.
Full owner crate PASS 425 unit tests and 15 doctests. Explicit Rust 1.98.1
matches the Arrow fork's own pinned toolchain; Wyrd uses 1.99 separately.
The invocation adaptation is disclosed rather than claiming the incidental
Wyrd-version command succeeded on fork source. Submitted fork clippy/fmt and
Wyrd clippy results remain separately recorded in the task.

## Wyrd focused cast and publication proof

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_refuses_fractional_truncation)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
```

Shared cast PASS 1/1, nextest `b382023d-aa76-45bf-acc3-a47a03caac38`.
Python publication PASS 1 in 11.45 s. Python uses the existing implementation-built
native wheel. Its new strict dictionary behavior and comparison cases pass;
review does not claim to rebuild that wheel.

Rust publication PASS 1/1, nextest `379c1628-de94-42d9-b38d-25c80bcca2bc`,
6.863 s. TS typecheck PASS in 17.71 s, including its native build/testing
dependencies, SDK, support-desk app and docs examples. TS publication PASS 1,
9 unselected, in 7.31 s after that rebuild.
Exact owning commands used:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise run ts:typecheck
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
```

## Public probes for reported differences

The primary authored `/tmp/wyrd-r5-visible-cast-review.py` outside the repository.
Root executed it through the existing real-server lifecycle:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r5-visible-cast-review.py'
```

The probe prints direct PyArrow casts, then actual public Run.log_table outcomes,
Bifrost readback on success and Run status. Exit 0 means execution completed;
these concrete observations, not the exit code alone, establish the comparison.

1. Unused dictionary: keys Int8 [1], dictionary Float64 [1.5, 2.0], explicit
   target Int64. Logical source row is 2.0.
2. Hidden list: List<Float64> [[1.5], [2.0]], sliced to its second row, explicit
   List<Int64> target. Python IPC export normalizes the selected child range.
3. Temporal probe: Float64 [1.5], explicit timestamp(us) target.

Observed:

```text
PYARROW unused-dictionary [{'value': 2}]
WYRD_REFUSED unused-dictionary WYRD_EXPERIMENT_422_INVALID_INPUT
  data: column value: Cast error: Can't cast value 1.5 to type Int64 without truncating its fraction
PYARROW hidden-list [{'value': [2]}]
WYRD_ROWS hidden-list [{'value': [2]}]
PYARROW_REFUSED float-timestamp ArrowNotImplementedError
  Unsupported cast from double to timestamp using function cast_timestamp
WYRD_REFUSED float-timestamp WYRD_EXPERIMENT_422_INVALID_INPUT
```

After the caught first-call refusals, the empty Runs can finish; that is the
existing recoverable-first-refusal behavior, not evidence of partial-call loss.
The dictionary probe demonstrates valid-input over-refusal. The Python hidden
list succeeds, so the raw fork's difference is not represented as a reproduced
Python failure. The temporal baseline is unsupported by PyArrow, so the probe
does not establish a previously supported Python temporal regression.

## Other fresh checks and limits

Python format check, lint (including stub validation) and typecheck PASS.
TS format check and lint PASS. Both Wyrd base/candidate diff--check and Arrow
base/candidate diff--check PASS. Other submitted package/dependency/hakari/lint
results are task evidence, not mislabeled as fresh root execution.
No broad aggregate, benchmark, peak-memory measurement or non-Linux run.
