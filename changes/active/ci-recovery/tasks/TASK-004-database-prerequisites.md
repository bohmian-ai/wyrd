---
id: TASK-004
kind: implementation
status: review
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

## Execution record

Tested the working tree on `dc99bf229` (Linux x64). Only test code and test
documentation changed. Migrations and product code are unchanged.

`ResolvedDsns::from_env` resolves the DSNs for the migration helpers, the three
pool tests and the `tenant_conn` test. The six sibling suites lost their
environment checks. Of their 40 cases, 39 now fail in `PgFixture::start` and one,
`system_principal_upgrade_backfills_existing_tenants_idempotently`, fails in
`UnmigratedDatabase::create`. These errors name the variable or parse failure,
never the value.

### 1. Exercise migration prerequisites: verified

Ran locked nextest directly, without the wrapper, against
`pg_migration::pg_tests::single_url_boot_and_separate_url_regression`. The first
two rows also ran `migrations_apply_and_are_idempotent`. Each DSN carried a
marker password, which appeared in none of the five logs.

| Input | Exit | Failure |
|---|---|---|
| Malformed platform URL | 100 | `InvalidUrl { name: "WYRD_PLATFORM_DATABASE_URL", source: InvalidPort }` |
| Missing tenant login | 100 | `Missing("WYRD_DATABASE_URL")` |
| Missing admin login | 100 | `WYRD_TEST_DATABASE_ADMIN_URL must name the superuser login` |
| Missing platform login | 100 | `WYRD_PLATFORM_DATABASE_URL names a separate platform login` |
| Malformed admin URL | 100 | `test DB DSN parse error: invalid port number` |

With both logins, that case passes and covers single-login serving and
separate-role isolation. With the platform login supplied alone as
`WYRD_DATABASE_URL`, 68 of 69 migration, sibling and pool cases passed. The
remaining case is the one above, which needs both logins and failed explicitly.

Independent review found that
`tenant_conn::pg_tests::failed_bind_rolls_back_and_the_connection_stays_usable`
already failed on a missing DSN but printed the raw value of a non-UTF-8 one.
It now uses `ResolvedDsns::from_env`. No other test in either crate calls
`expect` or `unwrap` on an environment read. Each non-UTF-8 value below carried
a marker password, which appeared in none of the logs.

| Input | Cases | Result |
|---|---|---|
| `WYRD_DATABASE_URL` unset | `tenant_conn` and three pool tests | 4 failed, `Missing("WYRD_DATABASE_URL")` |
| `WYRD_DATABASE_URL` not UTF-8 | the same four and the two-login case | 5 failed, `Missing("WYRD_DATABASE_URL")` |
| Platform URL not UTF-8 | the two-login case | 1 failed, asks for a separate platform login |
| Admin URL not UTF-8 | the two-login case and `pg_tenant_slug` | 2 failed, each naming the admin variable |

### 2. Expose independent skips: verified

- With live Postgres and only `WYRD_DATABASE_URL` removed inside the wrapper,
  all 43 selected cases failed naming that variable: `pg_admin_principals` 17,
  `pg_login_state` 2, `pg_platform_identity` 11, `pg_platform_social` 2,
  `pg_tenant_policies` 7, `pg_tenant_slug` 1 and the three pool tests.
- With all database variables unset and no wrapper,
  `cargo nextest run --locked -p wyrd-sql -p vala-sql --no-fail-fast -E
  'test(/(^|::)pg_/)'` ran 283 cases: 0 passed, 283 failed. No Postgres case in
  either crate still skips silently.
- In the same environment, `--lib -E 'not test(pg_tests)'` ran 110 cases and all
  passed. None is a live case.

### 3. Confirm real execution: verified locally

| Command | Result |
|---|---|
| `WYRD_TEST_PACKAGES=wyrd-sql mise run test:wyrd` | 289 passed, 0 skipped |
| `WYRD_TEST_PACKAGES=vala-sql mise run test:vala` | 104 passed, 0 skipped |
| `mise run test:sql` | `wyrd-sql` 289, `wyrd-dev-fixtures` 7, `vala-sql` 104, `wyrd-storage` 3; all passed, 0 skipped |

The family lanes were limited to the two changed packages. Unscoped family lanes
were not run. The family lanes ran before the review corrections, which changed
only the `tenant_conn` test and rustdoc. `test:sql` ran again afterwards with the
same results, including the `tenant_conn` case, as did the section 1 and 2 checks.
`fmt:check`, `lint:crate` for both crates, Clippy on all targets,
`check:tenant-isolation` and `git diff --check` passed.

PR CI then failed `lint:workspace:governance` because `pg_migration.rs` grew from
2643 to 2679 lines. Its login helpers moved to the private `logins` module,
leaving 2634 lines. The section 1 and 2 checks that need no database and
`test:sql` ran again with the same results and the same 403 case identities.

For TASK-009, no case was added or removed. Four identities changed because
three live cases sat outside `pg_tests`:

| Package | Before | After |
|---|---|---|
| `wyrd-sql` | `pool::tests::idle_dead_connection_is_replaced_before_acquire` | `pool::pg_tests::idle_dead_connection_is_replaced_before_acquire` |
| `wyrd-sql` | `postgres::telemetry_tests::wyrd_pool_acquire_owner_reconciles_all_terminals` | `postgres::pg_tests::wyrd_pool_acquire_owner_reconciles_all_terminals` |
| `wyrd-sql` | `postgres::telemetry_tests::resolve_tenant_slug_without_operator_pool_fails_closed` | `postgres::tests::resolve_tenant_slug_without_operator_pool_fails_closed` |
| `vala-sql` | `postgres::telemetry_tests::vala_pool_acquire_owner_reconciles_all_terminals` | `postgres::pg_tests::vala_pool_acquire_owner_reconciles_all_terminals` |

`resolve_tenant_slug_without_operator_pool_fails_closed` needs no database and stays in the credential-free selection.
