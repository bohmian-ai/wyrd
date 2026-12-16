# Focused execution on the reviewed subject

- `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::experiments::history::tests::a_hardware_sample_page_filters_and_stops_at_its_source)'`: 1 passed, 708 skipped, 0.022 seconds. Nextest `3f25e68f-f6a0-4e23-9b3f-d747b0829ef1`.
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(=tracking::tracking_reads_scan_only_their_experiment_and_runs)'"`: migration 1 passed; Oracle 1 passed, 68 skipped, 13.213 seconds. Nextest `7e133be6-4b93-4aae-8056-884ecbad784d`.
- `git diff --check`: passed.

Cargo commands ran sequentially. No benchmarks or broad regression suites were rerun. The implementation record supplies the remaining owner-unit, format/lint, dependency and tenant-check execution evidence. Runtime passes establish only assertions actually present in these tests.
