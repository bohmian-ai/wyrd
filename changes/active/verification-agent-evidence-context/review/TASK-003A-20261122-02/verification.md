# Focused review execution

The submitted source was unchanged during these runs.

- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(=tracking::tracking_reads_scan_only_their_experiment_and_runs)'"`: migration 1 passed; Oracle 1 passed, 68 skipped, 11.792 seconds. Nextest run `d5b7a6ec-44fa-462f-bfb7-dbcfb1a9922d`.
- `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::experiments::history::tests::every_read_shape_filters_and_projects_at_its_source)'`: 1 passed, 707 skipped, 0.430 seconds. Nextest run `4d048000-07b0-4d36-a4e8-05e784d1ff00`.
- `git diff --check`: passed.

Broader regression and lint evidence is inspected from the implementation record; not rerun in this focused review. No benchmark requested or run.
