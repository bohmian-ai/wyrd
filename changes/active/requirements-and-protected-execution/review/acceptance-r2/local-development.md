# Local development on the 24 GiB Mac

The local `mise.local.toml` limits builds to one job and disables incremental
compilation. Mise runs default to one Nextest thread. This ignored file applies
only on this workstation and does not change CI defaults. Direct Cargo commands
outside Mise need the environment settings below. The PostgreSQL
wrapper owns an isolated Compose project and defaults the application and Vala
connection pools to eight each. Keep these settings for local integration work.
The focused protected journey needs a 16 MiB Rust test-thread stack.

The repository's six-worker journey setting assumes its larger CI PostgreSQL
connection budget. Each test server can retain several pools, and some journeys
start multiple servers. Running those journeys concurrently against a local
100-connection server caused pool timeouts. Use the isolated wrapper and one
worker locally. Eight connections per application and Vala pool were chosen
for this focused lane. Recheck capacity before increasing concurrency.
Use the local Compose override to keep PostgreSQL at 80 connections and
128 MiB of shared buffers. It extends the existing test services and leaves
the CI configuration unchanged.

```sh
export MISE_JOBS=1 CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 NEXTEST_TEST_THREADS=1
export RUST_MIN_STACK=16777216
export WYRD_POSTGRES_COMPOSE_FILE="$PWD/scripts/postgres/compose-local.yml"
export WYRD_NEXTEST_BINARIES="$(mktemp -t wyrd-nextest)"
mise exec -- cargo nextest list --locked -p wyrd-server --features test-support \
  --lib --test integration --list-type binaries-only --message-format json \
  > "$WYRD_NEXTEST_BINARIES"
mise exec -- cargo build --locked -p wyrd-server --bin wyrd-server --features test-support
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -ec '
  mise run db:migrate:all:inner
  cargo nextest run --binaries-metadata "$WYRD_NEXTEST_BINARIES" \
    --test-threads=1 --no-tests=fail \
    -E "test(/^pg_requirements::/)"
'
```

The test harness starts the worker from the profile's `wyrd-server` executable.
Nextest's build can replace that executable with a different feature build.
The sequence above builds the tests first, then the matching worker, and reuses
the test metadata. Rebuild the metadata after source changes. A mismatched
worker can cause stale telemetry or timeouts.

The protected SDK journey also needs the CLI, Python and Node fixtures.
`mise run test:requirements:protected` prepares them and runs the isolated test.
The task builds its dependencies, so allow additional disk space and time.

The protected export check is opt-in because it also needs the UI package.
Using the metadata from above, prepare the SDK and UI and run the selected
acceptance checks serially.

```sh
mise run ts:build
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui install --frozen-lockfile
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui package
mise exec -- cargo build --locked -p wyrd-server --bin wyrd-server --features test-support
export WYRD_PROTECTED_EXPORT_NODE="$(mise exec -- sh -c 'command -v node')"
mise exec -- cargo nextest run --locked -p vala-verify --lib --test-threads=1 \
  --no-tests=fail -E 'test(/^blocks::engine::tests::protected_execution::/)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -ec '
  mise run db:migrate:all:inner
  cargo nextest run --binaries-metadata "$WYRD_NEXTEST_BINARIES" \
    --test-threads=1 --no-tests=fail \
    -E "test(/^pg_requirement_identity::/) | test(=pg_protected_disclosure::isolated_execution_does_not_disclose_gateway_analytics_or_logs)"
'
unset WYRD_PROTECTED_EXPORT_NODE
rm -f "$WYRD_NEXTEST_BINARIES"
unset WYRD_NEXTEST_BINARIES
```

Without `WYRD_PROTECTED_EXPORT_NODE`, the disclosure test skips the UI export
subcheck. The check uses the UI query executor and export serializers with
credentials sent over stdin. Browser download interaction remains separate.

Check `df -h .`, `memory_pressure -Q` and `sysctl vm.swapusage` before a long
build. Stop the build if memory pressure or swap rises substantially. Avoid
running concurrent Cargo builds and test lanes. Remove rebuildable incremental
caches only after confirming no compiler is using them. Preserve source,
uncommitted files, databases and useful dependency artifacts.
