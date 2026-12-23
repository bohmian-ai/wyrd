# R6 independent review execution

Wyrd base `0b29b08c82ceecfaa0573329fafae9ab5dc6cac9`, candidate
`e6c0d31e73f35c611245bc58f75b0597164d8344`. Fork checkout
`/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`, base
`ede787d7bf407ab4083e656e2859e3154c9bcf1c`, candidate
`081c0f82326848579ea4fdc3a94013fbd7352323`. Both are current HEADs.
Fork worktree is clean; Wyrd's five changed production/test/pin files match the
candidate. Unrelated dirty authority/packet files are preserved. Linux x86_64.

Spec revision 12 working blob: `d47206d38f48fb5c5eb7e0c95ef9607646a22e98`.
R6 task/evidence working blob: `319133b92d1ea5f2135525155d2b1bdada861822`.
These documents are not claimed as committed in the source candidate.

## Fresh checks

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'
CAST_REFERENCE_REPORT=/tmp/wyrd-r6-review-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'
```

- Shared cast: PASS 1/1, nextest `3d9dc923-af77-4f61-8d3d-de07e6c08d56`.
- Differential: PASS 1/1, 1.62 s; report has 50,540 lines and zero `MISMATCH`
  lines. Uses existing script's Rust 1.98.1, CPython 3.14 and PyArrow 24.0.0.
  This result establishes agreement for executed comparisons, not completeness
  of the mapped reference corpus. Independent reviewer assesses that coverage.
- Python publication: PASS 1/1, 12.69 s, repository-managed isolated Postgres;
  both migration readiness checks also pass. Existing implementation-built
  native wheel used; this review has not rebuilt it.
- Both Wyrd and fork base-to-candidate `git diff --check`: PASS.
- Fork base is ancestor of candidate: PASS.

Additional focused execution results follow below. Submitted required format,
lint, dependency and packaging gate results remain task evidence unless
explicitly listed here as independently rerun. No benchmark, broad aggregate,
or non-Linux run is claimed. Root executes commands; independent reviewers
interpret assertions, scope and findings.

## Additional fresh results

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'
mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features
```

- Rust publication: PASS 1/1, 7.867 s, nextest
  `14b34614-1531-4624-89f2-10c44c1f19e8`.
- TypeScript publication: PASS 1/1, 9 unselected, 7.781 s test / 8.57 s total.
  Existing implementation-built addon used. Both journeys use isolated
  repository Postgres and pass both migration readiness checks.
- Full arrow-cast: PASS 426 unit tests and 15 doctests.
- `git ls-remote bohmian refs/heads/wyrd-production`, in the actual fork,
  returns the exact candidate SHA `081c0f82326848579ea4fdc3a94013fbd7352323`.
- Wyrd base ancestry check: PASS. No rebased patch correspondence is needed.
- Pinned C++ suite: `mise exec -- /home/thorrester/Documents/GitHub/arrow-cpp-ref/build/release/arrow-compute-scalar-cast-test`
  PASS 106/106, 154 ms reported total. Reference checkout HEAD independently
  resolves to `31b4b6c0a0a7e7c117312d285541a21446675ec6`; tracked source clean,
  only untracked build directory. Existing implementation-built C++ binary used.
- Fresh dependency boundary check: PASS, invoked as
  `mise run check:deps check:workspace-hack` (the second name was passed as a
  task argument, so this invocation is counted only as `check:deps`). The
  workspace-hack gate was then run separately with
  `mise run check:workspace-hack`: PASS, no generated diff, workspace-hack
  works correctly.

No added/moved PostgreSQL, Scribe, object-storage or Vault wait is introduced
by the Wyrd diff: only dependency pins, the in-process cast entry and assertions
change. Independent behavior review covers blocking preparation ownership.

## Focused specialist diagnostic probes

The Arrow specialist authored `/tmp/wyrd-r6-arrow-probes/sitecustomize.py`
and its runner outside both reviewed repositories. Python startup temporarily
selects only the diagnostic inputs in the existing corpus module; the real
Rust cast and comparison harness remain unchanged. This is a diagnostic
selection, not another full-corpus conformance claim.

```sh
mise exec -- bash /tmp/wyrd-r6-arrow-probes/run.sh range
mise exec -- bash /tmp/wyrd-r6-arrow-probes/run.sh zone
```

Both use all six conversion flags false (SAFE). Actual observations:

| Input/target | Pinned C++ result | Candidate Rust result |
|---|---|---|
| Float64 `[9223372036854775808.0]` → Int64 | Invalid, truncation refusal | Success `[9223372036854775807]` |
| Float64 `[18446744073709551616.0]` → UInt64 | Invalid, truncation refusal | Success `[18446744073709551615]` |
| timestamp(s, timezone `not-a-timezone`) `[0, null, 1]` → Int64 | Success `[0, null, 1]` | Invalid, cannot locate/parse timezone |

Range: existing harness FAIL, 2/2 executions disagree, exit 101. Zone:
existing harness FAIL, 1/1 execution disagrees, exit 101. Fresh reports:
`/tmp/wyrd-r6-arrow-probes/range-report.txt` and `zone-report.txt`.
These are concrete comparison failures, not compile/setup RED or test-first
implementation evidence. The initial range wrapper mistakenly counted multiline
diagnostic output as multiple executions and exited 2 after the harness failure;
the specialist corrected its guard to count execution headers, and root reran
range with selection verified at exactly two executions and exit 101.
No reviewed source was changed.

Separately, the full comparison report has 12 `reference ok, rust Invalid`
executions accepted by its explicit divergence rule. Thus zero `MISMATCH`
markers in that run does not mean zero actual reference disagreements.
