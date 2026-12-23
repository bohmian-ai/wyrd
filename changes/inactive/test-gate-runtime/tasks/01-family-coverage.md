---
id: TASK-001
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-13]
depends_on: []
---

# Make family coverage explicit at the database and feature boundaries

Follow [Bifrost discovery](../../../initiatives/test-gate-runtime/research/bifrost.md#establish-what-runs-first) and [fixture ownership](../../../initiatives/test-gate-runtime/research/fixtures.md). Extend `scripts/run-family-tests.sh` where it turns Cargo metadata and `WYRD_TEST_PACKAGES` into nextest arguments. Keep the ordinary Vala family, the ignored Bifrost gate and standalone verification distinct. In `mise.toml`, trace each family through `scripts/postgres/with-test-postgres.sh` and the base migration commands before reusing setup. Template clones do not prepare the base database. Keep the DBA, platform and tenant roles separate.

## Acceptance

1. **Vala maintainer runs the family (REQ-03).** With the full family and then a scoped selection containing Oracle, enable the existing `bifrost-oracle/test-support` feature on that selection. Compare the integration target in `crates/vala/bifrost-oracle/Cargo.toml` and its module tree with collected and executed IDs. Account for all 57 ordinary declarations or reviewed replacements. Match ignored cases to their dedicated run, respecting the existing qualification exclusion. Show that disabling the feature loses the expected ordinary cases even if nextest reports other successes. A scoped selection without Oracle must not add it. Standalone Bifrost still reaches both sets.
2. **A family starts on clean Postgres (REQ-03, REQ-13).** Exercise the Wyrd and Vala migration targets from `db:migrate:all:inner` using fresh and replayed schemas. Correct the silent DSN return in `crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs`. Missing or unusable required connections must produce failure at the owner and wrapper, never success or a skip. Verify migration order and actual base consumers before sharing any preparation. Keep empty CLI databases, clone ownership and independent wrapper cleanup intact. Preserve the checks in `scripts/postgres/check-inventory.py` when commands move.

Use `mise run db:migrate:all`, `mise run test:postgres:inventory`, `mise run test:vala`, `mise run test:bifrost:gate` and `mise run verify:bifrost` for their respective selections. Include `mise run test:wyrd` for the SQL owner, `mise run fmt:check`, `mise run lints` and `mise run check:tenant-isolation`. No migration, production feature or qualification change.
