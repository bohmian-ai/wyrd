---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-003]
depends_on: [TASK-001]
---

# Fail selected SQL tests when Postgres is unavailable

Use TASK-001's recovered Rust lanes. A successful early return looks like
a passing test even in a named nextest report. The [migration suite](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs#L2387),
six sibling suites and three inline pool tests make independent decisions
before connecting. Apply the [SQL test rules](../../../../crates/wyrd/wyrd-sql/AGENTS.md#tests)
at those test owners. Reuse existing fixtures and [DSN resolution](../../../../crates/wyrd/wyrd-sql/src/dsn.rs#L58).
Keep migrations and product behavior unchanged. Estimate 150–350 handwritten lines.

## Acceptance

1. **Exercise migration prerequisites (REQ-003).** Select affected cases
   directly with locked nextest so the [Postgres wrapper](../../../../scripts/postgres/with-test-postgres.sh#L125)
   cannot replace the missing input. Check a malformed platform URL, a
   missing tenant login and a missing admin login where each is required.
   Each case must fail explicitly without exposing credentials. Preserve
   valid single-login operation and separate-role isolation.
2. **Expose independent skips (REQ-003).** With `WYRD_DATABASE_URL` absent,
   verify selected cases fail in each affected [integration module](../../../../crates/wyrd/wyrd-sql/tests/integration/main.rs)
   (`pg_admin_principals`, `pg_login_state`, `pg_platform_identity`,
   `pg_platform_social`, `pg_tenant_policies`, `pg_tenant_slug`) and in the
   [idle connection](../../../../crates/wyrd/wyrd-sql/src/pool.rs#L276),
   [Wyrd](../../../../crates/wyrd/wyrd-sql/src/postgres.rs#L464) and
   [Vala](../../../../crates/vala/vala-sql/src/postgres.rs#L298) pool tests.
   Inspect all affected callers for returns before fixture startup. A
   sibling failure alone cannot prove a selected case failed. Keep live
   cases in Postgres test modules and out of credential-free selections.
3. **Confirm real execution (REQ-003).** With repository Postgres restored,
   use `mise run test:wyrd` and `mise run test:vala` for their respective
   pre-migrated paths and `mise run test:sql` for standalone coverage.
   Verify the existing migration, upgrade, isolation, recovery and failure
   assertions run. Give TASK-009 the case results, including any changed
   identities, for the [coverage comparison](../design/notes.md#prove-coverage-and-measure-cost).
   Reuse covering runs for shared assertions.
