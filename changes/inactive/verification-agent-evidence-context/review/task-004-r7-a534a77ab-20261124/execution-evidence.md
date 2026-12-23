# R7 independent execution evidence

Review date: 2026-11-24. Commands run from the Wyrd repository through mise.
Source is held immutable; no implementation, commit, push or benchmark is part
of this review. Unrelated dirty files and uncommitted packet authority are retained.

## Subject

- Wyrd base: `e6c0d31e73f35c611245bc58f75b0597164d8344`.
- Wyrd candidate: `a534a77abac73fe75a49a718c2229d86a0d07971`.
- Arrow base: `081c0f82326848579ea4fdc3a94013fbd7352323`.
- Arrow candidate: `a5c1d8aba0c74e5a316ed62646443afb374f5eb9`.
- Arrow checkout: `/home/thorrester/Documents/GitHub/arrow-rs-cast-policy`.
- `git ls-remote bohmian refs/heads/wyrd-production` matches the Arrow candidate.
- Both bases are ancestors of their candidates. Both range `git diff --check`
  commands pass. The five changed Wyrd source/build files match the candidate;
  the Arrow working tree is clean.
- Approved working spec revision 13 blob: `f24867b62bab17da9432c74e2ea6dd2d3b42b389`.
- R7 task/evidence blob: `3fdc956a04b545ea24b812e4cf659b0bb7b41d51`.
- Finalized cast design blob: `c8ec74c7c295d06a037968738f3fc3d5fda8cf31`.

## Fresh runs

1. `CAST_REFERENCE_REPORT=/tmp/wyrd-r7-review-cast-reference.txt mise exec -- /home/thorrester/.cache/arrow-cast-reference/run.sh`
   — PASS 1 test, 2.00 s. Report contains 51,095 execution lines, zero
   `MISMATCH` markers, 96 `APPROVED EXCEPTION` lines across 24 distinct case
   labels, and 165 execution lines for the four extension groups. These are
   50,999 agreeing executions and 96 approved differences, not 51,095 agreements.
   Runner uses Rust 1.98.1 and its existing CPython 3.14/PyArrow environment.
2. `mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::table::tests::a_cast_follows_the_arrow_cpp_safe_cast)'`
   — PASS 1/1, 312 unselected; run `39085955-b618-4e02-930d-22f832d008e6`.
3. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::test_a_trial_publishes_outputs_and_links_cards'`
   — PASS 1/1, 12.21 s. Both repository migration tests passed before the
   journey against the fresh repository Postgres container.
4. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::a_trial_publishes_outputs_and_links_cards)'"`
   — PASS 1/1, 7.000 s; run `d3c0f44e-b07c-4f07-a02f-2e4c2c8bc1e5`.
   Both migration tests passed.
5. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t "^a trial publishes outputs and links Cards$"'`
   — PASS 1/1, 9 unselected, 6.765 s test, 7.37 s total. Both migration tests passed.
6. `mise exec -- cargo +1.98.1 test --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features`
   — PASS 427 unit tests and 15 doc tests, including the new extension storage
   reuse test and existing legacy cast tests.
7. Separate `mise run fmt:check`, `mise run py:lints` and
   `mise run py:typecheck` — each PASS. Initial combined invocation
   `mise run fmt:check py:lints py:typecheck` passed the latter names to Cargo
   fmt as files and failed without checking them; the separate successful
   invocations above are the evidence.
8. `mise run check:deps` — PASS, including the inline-source security gate
   (`5b61dded-67df-4073-9540-ea7846758007`).
9. `mise run check:workspace-hack` — PASS, no generation changes required;
   workspace-hack works correctly.
10. `mise exec -- cargo +1.98.1 fmt --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --all -- --check`
    — PASS. Initial invocation from the fork directory stopped in mise before
    Rust due to an unrelated invalid `orca-linux.AppImage` shim; running from
    the Wyrd tool environment with the explicit manifest completed the check.
11. `mise run py:format:check` — PASS, 197 files already formatted.
12. `mise exec -- /home/thorrester/Documents/GitHub/arrow-cpp-ref/build/release/arrow-compute-scalar-cast-test`
    — PASS 106/106. The reference checkout HEAD is
    `31b4b6c0a0a7e7c117312d285541a21446675ec6`.
13. `mise run lints` — PASS both required invocations: workspace all-feature/
    all-target Clippy (2m47s) and shipped `wyrd-server` binary Clippy (1m38s),
    each with `-D warnings`.
14. `mise exec -- cargo +1.98.1 clippy --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --all-targets -- -D warnings`
    — PASS.
15. `mise exec -- cargo +1.98.1 nextest run --manifest-path /home/thorrester/Documents/GitHub/arrow-rs-cast-policy/Cargo.toml --locked -p arrow-cast --all-features --lib -E 'test(=cast::tests::extension_casts_reuse_storage)'`
    — PASS 1/1, 426 unselected; run `7a092acc-30ac-4581-8ae5-b150467dfed4`.

## Limits

Linux x86_64 only. Existing Python/Node natives were built by implementation;
this review runs their focused journeys but does not independently rebuild or
hash-bind those binaries. Runtime checks do not establish historical TDD RED.
One report-count helper initially used unavailable `python`; rerunning it with
`mise exec -- python3` succeeded. No production failure was involved.
