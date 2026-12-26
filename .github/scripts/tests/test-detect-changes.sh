#!/usr/bin/env bash
# Self-tests for .github/scripts/detect-changes.sh and the selector it runs.
#
# WHY THIS FILE EXISTS: the selector decides which verification lanes, SDK
# platform jobs, journeys, and release packages a change runs. A wrong
# selection silently skips proof, so every route — including the fallbacks that
# must take the complete gate — is pinned here against the real classifier and
# the real workspace dependency graph.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DETECT="$SCRIPT_DIR/../detect-changes.sh"
WORKFLOWS="$SCRIPT_DIR/../../workflows"

CACHED_METADATA="$(mktemp)"
trap 'rm -f "$CACHED_METADATA"' EXIT
cargo metadata --no-deps --format-version 1 --locked > "$CACHED_METADATA"

PASS=0
FAIL=0

ok() { echo "OK  $1"; PASS=$((PASS+1)); }
fail() { echo "FAIL $1"; FAIL=$((FAIL+1)); }

# run_detect_clean [VAR=VAL ...] [-- detect-arg ...]: invoke detect-changes.sh
# with ambient GitHub Actions and WYRD_ selector env vars cleared so fixture
# tests never inherit PR runner state.
run_detect_clean() {
  local env_args=(
    -u GITHUB_EVENT_NAME
    -u GITHUB_SHA
    -u GITHUB_RUN_ID
    -u GITHUB_RUN_ATTEMPT
    -u GITHUB_STEP_SUMMARY
    -u WYRD_EVENT_NAME
    -u WYRD_CHANGE_BASE
    -u WYRD_CHANGE_HEAD
    -u WYRD_MERGE_SHA
    -u WYRD_TESTED_SHA
    -u WYRD_CHANGED_FILES
    -u WYRD_PLAN_FILE
    -u WYRD_CARGO_METADATA
  )
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    env_args+=("$1")
    shift
  done
  if [[ "${1:-}" == "--" ]]; then
    shift
  fi
  env "${env_args[@]}" bash "$DETECT" "$@"
}

# expect <outputs-file> <token>...: `name=value` requires that exact output,
# `name~word` requires the word in that space-separated output, and `name!word`
# requires its absence.
expect() {
  local outputs="$1" token name value got
  shift
  for token in "$@"; do
    case "$token" in
      *~*) name="${token%%~*}"; value="${token#*~}" ;;
      *!*) name="${token%%!*}"; value="${token#*!}" ;;
      *) grep -qx -- "$token" "$outputs" || { echo "missing $token in: $(tr '\n' ' ' < "$outputs")"; return; }; continue ;;
    esac
    got=" $(grep -m1 "^$name=" "$outputs" | cut -d= -f2-) "
    if [[ "$token" == *~* && "$got" != *" $value "* ]]; then
      echo "$name lacks $value:$got"; return
    fi
    if [[ "$token" == *!* && "$got" == *" $value "* ]]; then
      echo "$name has $value:$got"; return
    fi
  done
  echo ok
}

# check_selection <label> <expected-tokens> <changed-file>...: runs the real
# classifier over a fixed change and compares its outputs.
check_selection() {
  local label="$1" want="$2" files outputs result
  shift 2
  files="$(mktemp)"
  outputs="$(mktemp)"
  printf '%s\n' "$@" > "$files"
  run_detect_clean "WYRD_CARGO_METADATA=$CACHED_METADATA" "WYRD_CHANGED_FILES=$files" "GITHUB_OUTPUT=$outputs" > /dev/null
  # shellcheck disable=SC2086
  result="$(expect "$outputs" $want)"
  rm -f "$files" "$outputs"
  if [[ "$result" == ok ]]; then ok "$label"; else fail "$label: $result"; fi
}

# --- Scenario 1: classified Rust changes select their consumer closure -------

check_selection "MCP client selects its consumers and journey lanes" \
  "full_gate=false changed_packages=wyrd-mcp rust_packages~wyrd-mcp rust_packages~wyrd-cli ci_lanes~test:wyrd ci_lanes~test:bifrost:gate ci_lanes~test:gateway:gate" \
  "crates/wyrd/wyrd-mcp/src/lib.rs"
check_selection "leaf crate omits unrelated families" \
  "full_gate=false changed_packages=wyrd ci_lanes~test:wyrd ci_lanes!test:skald ci_lanes!test:vala ci_lanes!test:shared ci_lanes!test:rust" \
  "crates/wyrd/wyrd/src/lib.rs"
check_selection "shared crate includes transitive consumers" \
  "full_gate=false rust_packages~wyrd-skald-runtime rust_packages~wyrd-skald-agent rust_packages~wyrd rust_packages~wyrd-server ci_lanes~test:skald ci_lanes~test:wyrd ci_lanes~test:vala" \
  "crates/skald/skald-cache/src/lib.rs"
check_selection "dev-dependency consumers are tested but not propagated and CLI dev edge skips images" \
  "full_gate=false rust_packages~wyrd-cli rust_packages~wyrd-mcp rust_packages!wyrd-server rust_packages!wyrd-sdk-ts package_server=false package_server_debian=false package_server_rocky=false" \
  "crates/wyrd/wyrd-testing/src/lib.rs"
check_selection "rename inside one crate keeps its closure" \
  "full_gate=false changed_packages=wyrd rust_packages=wyrd ci_lanes~test:wyrd" \
  "crates/wyrd/wyrd/src/old_name.rs" "crates/wyrd/wyrd/src/new_name.rs"
check_selection "deleted crate path takes the full gate" \
  "full_gate=true" \
  "crates/wyrd/wyrd-retired/src/lib.rs"

metadata_failure="$(mktemp)"
printf '%s\n' "crates/vala/vala-drift/src/lib.rs" > "$metadata_failure.files"
run_detect_clean \
  "WYRD_CARGO_METADATA=/nonexistent" \
  "WYRD_CHANGED_FILES=$metadata_failure.files" \
  "GITHUB_OUTPUT=$metadata_failure" > /dev/null
if grep -qx 'full_gate=true' "$metadata_failure"; then
  ok "classifier failure takes the full gate"
else
  fail "classifier failure must take the full gate"
fi
rm -f "$metadata_failure" "$metadata_failure.files"

# A package outside every family directory must not produce an empty test plan.
orphan="$(mktemp -d)"
cat > "$orphan/metadata.json" <<JSON
{"workspace_root": "$(git rev-parse --show-toplevel)",
 "workspace_members": ["orphan"],
 "packages": [{"id": "orphan", "name": "orphan",
   "manifest_path": "$(git rev-parse --show-toplevel)/crates/orphan/Cargo.toml",
   "dependencies": []}]}
JSON
printf '%s\n' "crates/orphan/src/lib.rs" > "$orphan/files"
run_detect_clean \
  "WYRD_CARGO_METADATA=$orphan/metadata.json" \
  "WYRD_CHANGED_FILES=$orphan/files" \
  "GITHUB_OUTPUT=$orphan/outputs" > /dev/null
if grep -qx 'full_gate=true' "$orphan/outputs"; then
  ok "package without a test lane takes the full gate"
else
  fail "package without a test lane must take the full gate"
fi
rm -rf "$orphan"

# --- Scenario 2: cross-boundary changes and uncertainty preserve proof -------

check_selection "wire contract selects codegen, SDKs, UI, browser suites, and packaging" \
  "full_gate=false rust_client=true typescript=true python=true storage=true identity=true docs=true ui=true package_server=true ci_lanes~codegen:check ci_lanes~py:test:integration ci_lanes~ts:test:integration ci_lanes~ts:napi:check ci_lanes~test:bifrost:gate ci_lanes~test:wyrd ci_lanes~test:shared ci_lanes~test:board:ui" \
  "crates/wyrd-spec/src/lib.rs"
check_selection "schema registration selects codegen, docs, SDKs, UI, browser suites, and packaging" \
  "full_gate=false rust_client=true typescript=true python=true identity=true docs=true ui=true package_server=true ci_lanes~codegen:check ci_lanes~test:board:ui" \
  "crates/wyrd-spec/examples/gen_schemas.rs"
check_selection "Python contract generator selects generator drift, docs, SDKs, UI, browser suites, and packaging" \
  "full_gate=false docs=true typescript=true ui=true package_server=true ci_lanes~codegen:check ci_lanes~ts:napi:check ci_lanes~ts:test:integration ci_lanes~test:board:ui ci_lanes~test:identity:ui" \
  "scripts/gen_ts_types.py"
check_selection "Python contract generator tests select generator drift, docs, SDKs, UI, browser suites, and packaging" \
  "full_gate=false docs=true typescript=true ui=true package_server=true ci_lanes~codegen:check ci_lanes~test:board:ui ci_lanes~test:identity:ui" \
  "scripts/test_gen_ts_types.py"
check_selection "shared client selects SDK platforms and journeys" \
  "full_gate=false rust_client=true typescript=true python=true identity=true ci_lanes~codegen:check ci_lanes~py:test:integration ci_lanes~ts:test:integration ci_lanes~test:bifrost:gate" \
  "crates/shared/wyrd-client/src/config.rs"
check_selection "server change selects identity and storage journeys" \
  "full_gate=false identity=true storage=true ci_lanes~test:wyrd ci_lanes~test:bifrost:gate" \
  "crates/wyrd/wyrd-server/src/state.rs"
check_selection "gateway engine selects the gateway journeys" \
  "full_gate=false changed_packages=wyrd-gateway rust_packages~wyrd-server rust_packages~wyrd-testing ci_lanes~test:wyrd ci_lanes~test:gateway:gate" \
  "crates/wyrd/wyrd-gateway/src/lib.rs"
check_selection "KMS crate selects the Vault Transit check" \
  "full_gate=false changed_packages=wyrd-kms ci_lanes~test:wyrd ci_lanes~test:kms:vault" \
  "crates/wyrd/wyrd-kms/src/lib.rs"
check_selection "auth crate selects the identity journey" \
  "full_gate=false identity=true" \
  "crates/shared/wyrd-auth-oidc/src/lib.rs"
check_selection "storage crate selects the storage matrix" \
  "full_gate=false storage=true" \
  "crates/wyrd/wyrd-storage/src/lib.rs"
check_selection "the storage journey selects the storage matrix" \
  "full_gate=false storage=true ci_lanes~test:storage:matrix" \
  "crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs"
check_selection "client storage selects storage" "storage=true" \
  "crates/shared/wyrd-client/src/storage/mod.rs"
check_selection "Rust-only leaf skips SDK platforms and unrelated journeys" \
  "rust_client=false typescript=false python=false identity=false storage=false ci_lanes!py:test:integration" \
  "crates/wyrd/wyrd/src/lib.rs"
check_selection "self-contained Scribe write_read test runs the focused Bifrost gate alone" \
  "bifrost_only=true full_gate=false ci_lanes=verify:bifrost package_server=false" \
  "crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs"
check_selection "shipped Bifrost Forge crate keeps verify:bifrost and adds uncovered downstream consumers and images" \
  "bifrost_only=false full_gate=false package_server=true package_server_debian=true package_server_rocky=true ci_lanes~verify:bifrost ci_lanes!test:bifrost:gate ci_lanes~test:wyrd ci_lanes~test:vala" \
  "crates/vala/bifrost-forge/src/forge/worker.rs"
check_selection "shipped Bifrost cross-crate change keeps verify:bifrost and downstream consumers without duplicating test:bifrost:gate" \
  "bifrost_only=false full_gate=false package_server=true ci_lanes~verify:bifrost ci_lanes!test:bifrost:gate ci_lanes~test:wyrd ci_lanes~test:vala" \
  "crates/vala/bifrost-forge/src/forge/worker.rs" \
  "crates/wyrd/wyrd-server-bifrost/src/oracle/peer_service.rs"
check_selection "shipped wyrd-server-outbox keeps verify:bifrost and adds uncovered downstream consumers and images" \
  "bifrost_only=false full_gate=false docs=true package_server=true package_server_debian=true package_server_rocky=true ci_lanes~verify:bifrost ci_lanes!test:bifrost:gate ci_lanes~test:wyrd ci_lanes~test:gateway:gate" \
  "crates/wyrd/wyrd-server-outbox/src/lib.rs"
check_selection "Bifrost error catalog adds codegen and the wire contract's tests to the Bifrost gate" \
  "bifrost_only=false full_gate=false rust_packages~wyrd-spec ci_lanes~verify:bifrost ci_lanes!test:bifrost:gate ci_lanes~codegen:check ci_lanes~test:wyrd" \
  "crates/wyrd-spec/src/vala/error.rs"
check_selection "Python Bifrost stubs and typing fixtures add the Python checks to the Bifrost gate" \
  "bifrost_only=false full_gate=false python=true ci_lanes~verify:bifrost ci_lanes~codegen:check ci_lanes~py:test:integration" \
  "sdks/wyrd-sdk-python/python/wyrd/bifrost/__init__.pyi" \
  "sdks/wyrd-sdk-python/tests/typecheck/bifrost_contracts.py"
check_selection "TypeScript Bifrost tests add the TypeScript checks to the Bifrost gate" \
  "bifrost_only=false full_gate=false typescript=true ci_lanes~verify:bifrost ci_lanes~codegen:check ci_lanes~ts:format:check ci_lanes~ts:lints ci_lanes~ts:test:integration" \
  "sdks/wyrd-sdk-ts/wyrd/tests/unit/bifrost-query.test.ts"
check_selection "a Bifrost SDK change beside Bifrost Rust keeps the Bifrost gate" \
  "bifrost_only=false full_gate=false python=true ci_lanes~verify:bifrost" \
  "crates/vala/bifrost-forge/src/forge/worker.rs" \
  "sdks/wyrd-sdk-python/python/wyrd/bifrost/__init__.pyi"
for contract in crates/wyrd-spec/src/vala/error.rs \
  sdks/wyrd-sdk-python/python/wyrd/bifrost/__init__.pyi \
  sdks/wyrd-sdk-ts/wyrd/tests/unit/bifrost-query.test.ts; do
  check_selection "mixed $contract and unrelated Rust takes the full gate" \
    "bifrost_only=false full_gate=true ci_lanes=" "$contract" "crates/wyrd/wyrd/src/lib.rs"
done
check_selection "mixed Bifrost and Rust takes the full gate" "bifrost_only=false full_gate=true rust_packages= ci_lanes=" \
  "crates/vala/bifrost-forge/src/forge/worker.rs" \
  "crates/skald/skald-agent/src/lib.rs"
check_selection "global configuration takes the full gate" "full_gate=true" "Cargo.lock"
check_selection "workflow change takes the full gate" "full_gate=true" ".github/workflows/lints-test.yml"
check_selection "unclassified path takes the full gate" "full_gate=true" \
  "scripts/postgres/with-test-postgres.sh"
check_selection "planning-only change selects nothing" \
  "any=true full_gate=false ci_lanes= rust_client=false python=false typescript=false docs=false" \
  "changes/active/example/spec.md" "README.md"
check_selection "docs-only change runs docs checks" \
  "full_gate=false docs=true ui=false ci_lanes= rust_client=false identity=false" \
  "docs/src/index.mdx"
check_selection "SPA source change selects UI checks, Chromium suites, and server packaging" \
  "full_gate=false ui=true package_server=true ci_lanes~test:board:ui ci_lanes~test:identity:ui identity=false storage=false rust_client=false" \
  "crates/wyrd/wyrd-server/wyrd-ui/spa/routes/tenant/AccountPage.tsx"
check_selection "browser harness change selects UI checks and Chromium suites without server packaging" \
  "full_gate=false ui=true package_server=false ci_lanes~test:board:ui ci_lanes~test:identity:ui" \
  "crates/wyrd/wyrd-server/wyrd-ui/tests/account.integration.test.ts"
check_selection "brand token change selects codegen drift, UI checks, Chromium suites, and server packaging" \
  "full_gate=false ui=true package_server=true ci_lanes~codegen:check ci_lanes~test:board:ui ci_lanes~test:identity:ui" \
  "crates/wyrd/wyrd-server/wyrd-ui/brand/palette.json"
check_selection "generated SPA contracts change selects codegen drift, UI checks, Chromium suites, and server packaging" \
  "full_gate=false ui=true package_server=true ci_lanes~codegen:check ci_lanes~test:board:ui ci_lanes~test:identity:ui" \
  "crates/wyrd/wyrd-server/wyrd-ui/spa/generated/contracts.ts"
for billing in crates/wyrd/wyrd-testing/src/billing.rs \
  crates/wyrd/wyrd-server/src/config/billing.rs \
  crates/wyrd/wyrd-server-platform/src/tenant_policy/routes.rs \
  crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs; do
  check_selection "$billing alone selects the browser-free and Chromium billing journeys" \
    "full_gate=false identity=true ci_lanes~test:wyrd ci_lanes~test:identity:ui" "$billing"
done
check_selection "the console's usage page alone selects the Chromium billing journey" \
  "full_gate=false ui=true ci_lanes~test:identity:ui" \
  "crates/wyrd/wyrd-server/wyrd-ui/spa/routes/tenant/UsagePage.tsx"
check_selection "installer or init change selects CLI suite, local-dev journey, and bundle packaging" \
  "full_gate=false package_server=true package_server_debian=true package_server_rocky=true ci_lanes~test:wyrd ci_lanes~test:local-dev:journey" \
  "crates/wyrd/wyrd-cli/src/init.rs"
check_selection "isolated CLI server installer change selects CLI suite, local-dev journey, and bundle packaging" \
  "full_gate=false package_server=true package_server_debian=true package_server_rocky=true ci_lanes~test:wyrd ci_lanes~test:local-dev:journey" \
  "crates/wyrd/wyrd-cli/src/server/install.rs"
check_selection "bundle script change selects CLI suite, local-dev journey, and image packaging with non-empty wyrd packages" \
  "full_gate=false package_server=true package_server_debian=true package_server_rocky=true rust_packages~wyrd-cli rust_packages~wyrd-server ci_lanes~test:wyrd ci_lanes~test:local-dev:journey" \
  "scripts/build.sh"
check_selection "mixed build script and TypeScript native change preserves non-empty wyrd family package intersection" \
  "full_gate=false package_server=true typescript=true rust_packages~wyrd-cli rust_packages~wyrd-server rust_packages~wyrd-sdk-ts ci_lanes~test:wyrd ci_lanes~ts:test:integration" \
  "scripts/build.sh" "sdks/wyrd-sdk-ts/native/src/lib.rs"
check_selection "Debian Dockerfile change selects Debian image packaging only" \
  "full_gate=false package_server=true package_server_debian=true package_server_rocky=false ci_lanes=" \
  "docker/official/debian/Dockerfile"
check_selection "Rocky Dockerfile change selects Rocky image packaging only" \
  "full_gate=false package_server=true package_server_debian=false package_server_rocky=true ci_lanes=" \
  "docker/official/rocky/Dockerfile"
check_selection "startup identity forwarding script selects both official image jobs" \
  "full_gate=false package_server=true package_server_debian=true package_server_rocky=true ci_lanes=" \
  "scripts/server/test-startup-identity.sh"
check_selection "Python SDK change runs Python on both platforms and its journey without SPA identity coupling" \
  "full_gate=false python=true typescript=false ui=false ci_lanes~py:test:integration ci_lanes~codegen:check ci_lanes!test:identity:ui" \
  "sdks/wyrd-sdk-python/python/wyrd/__init__.py"
check_selection "TypeScript SDK change runs TypeScript on both platforms and its journey without UI or SPA identity coupling" \
  "full_gate=false typescript=true ui=false package_server=false python=false ci_lanes~ts:test:integration ci_lanes~ts:napi:check ci_lanes~codegen:check ci_lanes!test:identity:ui" \
  "sdks/wyrd-sdk-ts/wyrd/src/index.ts"
check_selection "Python example runs Python checks" "full_gate=false python=true" \
  "examples/python/demo.py"
check_selection "docs example Card runs every language's journeys" \
  "full_gate=false docs=true python=true typescript=true ci_lanes~test:examples ci_lanes~py:test:integration ci_lanes~ts:test:integration" \
  "examples/setup-check/no-refund-promise.yaml"
check_selection "quickstart file runs the published starter, its console page, and server packaging" \
  "full_gate=false ui=true package_server=true ci_lanes~test:quickstarts ci_lanes~test:board:ui ci_lanes~test:examples" \
  "examples/quickstarts/python/table.py"
check_selection "docs example Rust program runs the examples journeys only" \
  "full_gate=false python=false typescript=false ci_lanes~test:examples ci_lanes~check:examples" \
  "examples/setup-check/check.rs"
check_selection "crate error source regenerates the error reference" "full_gate=false docs=true" \
  "crates/shared/wyrd-client/src/error.rs"
check_selection "SDK error source regenerates the error reference" "full_gate=false docs=true" \
  "sdks/wyrd-sdk-python/src/lib.rs"
check_selection "reviewed Rust test source leaves the docs alone" "full_gate=false docs=false" \
  "crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs"
check_selection "unclassified Rust test source fails closed to the full gate" "full_gate=true docs=false" \
  "crates/shared/wyrd-client/tests/integration/transport/http.rs"
check_selection "Rust SDK change selects its story journeys" \
  "full_gate=false ci_lanes~test:rust-sdk:journey ci_lanes~test:gateway:gate" \
  "sdks/wyrd-sdk-rust/src/lib.rs"
check_selection "identity fixture selects all identity environments including container images" \
  "full_gate=false identity=true package_server=true package_server_debian=true package_server_rocky=true ci_lanes~test:identity:journey ci_lanes~test:identity:ui ci_lanes~test:board:ui" \
  "tests/fixtures/identity/dex-config.yaml"

# describe_jobs: reads a ci_jobs matrix on stdin and prints one line per job:
#   <name>: <lanes> (cache <cache>[, saves cache])
describe_jobs() {
  python3 -c '
import json, sys
for job in json.load(sys.stdin):
    notes = ["cache " + job["cache"]]
    if job.get("save"):
        notes.append("saves cache")
    print("{}: {} ({})".format(job["name"], job["lanes"], ", ".join(notes)))
'
}

# jobs_for <changed-file>...: the described ci matrix for a fixed change.
jobs_for() {
  local files outputs
  files="$(mktemp)"
  outputs="$(mktemp)"
  printf '%s\n' "$@" > "$files"
  run_detect_clean "WYRD_CARGO_METADATA=$CACHED_METADATA" "WYRD_CHANGED_FILES=$files" "GITHUB_OUTPUT=$outputs" > /dev/null
  grep -m1 '^ci_jobs=' "$outputs" | cut -d= -f2- | describe_jobs
  rm -f "$files" "$outputs"
}

# expect_jobs <label> <expected> <actual>: the described matrices match exactly.
expect_jobs() {
  if [[ "$3" == "$2" ]]; then
    ok "$1"
  else
    fail "$1"
    printf 'expected:\n%s\nactual:\n%s\n' "$2" "$3"
  fi
}

expect_jobs "docs-only change runs no ci job" "" "$(jobs_for docs/src/index.mdx)"
expect_jobs "planning-only change runs no ci job" "" "$(jobs_for changes/active/example/spec.md)"

expect_jobs "Bifrost-only change runs the Bifrost gate, which saves the test cache" \
  "bifrost: verify:bifrost (cache test, saves cache)" \
  "$(jobs_for crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs)"

expect_jobs "Rust-only leaf runs hosted check and family shards only" \
  "checks: check check:deps (cache clippy, saves cache)
rust:families: test:wyrd (cache test, saves cache)" \
  "$(jobs_for crates/wyrd/wyrd/src/lib.rs)"

expect_jobs "identity fixture runs protocol, SPA identity, and board journeys on ubuntu-24.04" \
  "checks: check check:deps (cache clippy, saves cache)
rust:journeys: test:identity:journey test:identity:ui test:board:ui (cache test, saves cache)" \
  "$(jobs_for tests/fixtures/identity/dex-config.yaml)"

expect_jobs "TypeScript SDK change runs its lanes on napi cache and protocol identity journey on test cache" \
  "checks: check check:deps codegen:check (cache clippy, saves cache)
rust:journeys: test:identity:journey (cache test, saves cache)
typescript: ts:napi:check ts:format:check ts:lints ts:test:integration (cache napi, saves cache)" \
  "$(jobs_for sdks/wyrd-sdk-ts/wyrd/src/index.ts)"

expect_jobs "server change runs hosted shard jobs with one writer per cache" \
  "checks: check check:deps check:examples codegen:check (cache clippy, saves cache)
rust:families: test:wyrd test:shared (cache test, saves cache)
rust:gateway: test:gateway:gate (cache test)
rust:bifrost: test:bifrost:gate (cache test)
rust:journeys: test:identity:journey test:identity:ui test:rust-sdk:journey test:local-dev:journey test:quickstarts test:examples (cache test)
storage: test:storage:matrix (cache test)
python: py:test:integration (cache test)
typescript: ts:napi:check ts:test:integration (cache napi, saves cache)" \
  "$(jobs_for crates/wyrd/wyrd-server/src/state.rs)"

# The complete gate runs every gate shard in mise.toml exactly once as eight
# hosted ubuntu-24.04 jobs with one writer per cache.
full_gate_jobs="gate:checks: gate:checks (cache clippy, saves cache)
gate:rust:families: gate:rust:families (cache test, saves cache)
gate:rust:gateway: gate:rust:gateway (cache test)
gate:rust:bifrost: gate:rust:bifrost (cache test)
gate:rust:journeys: gate:rust:journeys (cache test)
gate:storage: gate:storage (cache test)
gate:python: gate:python (cache test)
gate:typescript: gate:typescript (cache napi, saves cache)"
expect_jobs "global change runs the full gate as eight hosted jobs" \
  "$full_gate_jobs" "$(jobs_for Cargo.lock)"
expect_jobs "unknown path falls back to the full gate's jobs" \
  "$full_gate_jobs" "$(jobs_for scripts/postgres/with-test-postgres.sh)"
expect_jobs "nightly runs the full gate's jobs" "$full_gate_jobs" \
  "$(cd "$SCRIPT_DIR/../../.." && GITHUB_OUTPUT=/dev/stdout python3 .github/scripts/select-ci.py --gate \
    | cut -d= -f2- | describe_jobs)"

# No real change selects TypeScript lanes without the identity journey, so the
# planner is called directly: the lanes run alone on the napi cache.
typescript_only="$(cd "$SCRIPT_DIR/.." && python3 -c '
import importlib.util, json
spec = importlib.util.spec_from_file_location("select_ci", "select-ci.py")
select_ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(select_ci)
print(json.dumps(select_ci.plan_jobs([("gate:typescript", "typescript", ["ts:test:unit"])])))
' | describe_jobs)"
expect_jobs "TypeScript-only selection runs as a hosted napi-cached job" \
  "typescript: ts:test:unit (cache napi, saves cache)" \
  "$typescript_only"

zero_outputs="$(mktemp)"
run_detect_clean "WYRD_EVENT_NAME=push" "GITHUB_OUTPUT=$zero_outputs" -- "$(printf '%040d' 0)" "$(git rev-parse HEAD)" > /dev/null
if grep -qx 'full_gate=true' "$zero_outputs" && grep -qx 'any=true' "$zero_outputs"; then
  ok "first push selects the full gate"
else
  fail "first push must select the full gate"
fi
rm -f "$zero_outputs"

zero_pr_env_outputs="$(mktemp)"
(
  export GITHUB_EVENT_NAME=pull_request
  export GITHUB_SHA="0123456789abcdef0123456789abcdef01234567"
  export GITHUB_RUN_ID=99999
  export GITHUB_RUN_ATTEMPT=1
  env -u WYRD_CHANGED_FILES -u WYRD_CHANGE_BASE -u WYRD_CHANGE_HEAD -u WYRD_MERGE_SHA -u WYRD_TESTED_SHA -u WYRD_PLAN_FILE \
    WYRD_EVENT_NAME=push GITHUB_OUTPUT="$zero_pr_env_outputs" \
    bash "$DETECT" "$(printf '%040d' 0)" "$(git rev-parse HEAD)" > /dev/null
)
if grep -qx 'full_gate=true' "$zero_pr_env_outputs" \
  && grep -qx 'any=true' "$zero_pr_env_outputs" \
  && grep -qx 'event_name=push' "$zero_pr_env_outputs"; then
  ok "first push selects the full gate even when ambient GITHUB_EVENT_NAME=pull_request is exported"
else
  fail "first push must stay isolated from ambient GITHUB_EVENT_NAME=pull_request"
fi
rm -f "$zero_pr_env_outputs"

# job <workflow> <job>: prints one job block of a workflow.
job() {
  awk -v name="  $2:" '$0==name{p=1;next} p&&/^  [a-z-]+:$/{p=0} p' "$WORKFLOWS/$1"
}

# The Linux ci job runs the gate for a full-gate change and otherwise runs
# check, boundary checks, and exactly the selected lanes; SDK platform jobs run
# on Linux and macOS, and the full gate also selects them.
ci_job="$(job lints-test.yml ci)"
if grep -q 'fromJSON(needs.changes.outputs.ci_jobs)' <<< "$ci_job" \
  && grep -q 'run: python3 .github/scripts/ci_report.py lanes \$CI_LANES$' <<< "$ci_job" \
  && grep -q 'WYRD_TEST_PACKAGES' <<< "$ci_job"; then
  ok "ci runs each selected job's lanes in parallel"
else
  fail "ci must run the ci_jobs matrix and each job's lanes"
fi
# Every CI and nightly shard job runs on GitHub-hosted ubuntu-24.04 without
# RunsOn; every job starts after selection, with no warm-up job, and the
# required check aggregates them.
for workflow in lints-test.yml:ci nightly.yml:gate; do
  block="$(job "${workflow%%:*}" "${workflow#*:}")"
  if grep -q 'runs-on: ubuntu-24.04' <<< "$block" \
    && ! grep -q 'runs-on/action' <<< "$block" \
    && ! grep -q 'runs-on=' <<< "$block" \
    && grep -q 'run: python3 .github/scripts/ci_report.py lanes \$CI_LANES$' <<< "$block"; then
    ok "$workflow runs all shards on hosted ubuntu-24.04 without RunsOn, lane by lane"
  else
    fail "$workflow must run all shards on hosted ubuntu-24.04 without RunsOn, lane by lane"
  fi
done
ci_complete="$(job lints-test.yml ci-complete)"
if ! grep -q '^  deps:' "$WORKFLOWS/lints-test.yml" "$WORKFLOWS/nightly.yml" \
  && ! grep -q '^  matrix-plan:' "$WORKFLOWS/lints-test.yml" \
  && ! grep -q 'matrix-plan' "$WORKFLOWS/lints-test.yml" \
  && ! grep -q 'needs\.deps' <<< "$ci_complete" \
  && grep -q 'needs: \[changes, ci, rust-client, typescript, python, docs, ui, image, build-rocky-bundle, image-rocky\]' <<< "$ci_complete"; then
  ok "no warm-up or matrix-plan job; ci complete aggregates every job directly including Debian and Rocky images"
else
  fail "ci complete must aggregate every job directly without matrix-plan or deps"
fi
# Verify test:identity:journey:suite never indirectly runs test:identity:ui:suite
# so SDK-only changes stay decoupled from the SPA identity browser suite.
if python3 - "$SCRIPT_DIR/../../../mise.toml" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    tasks = tomllib.load(f)["tasks"]
suite = tasks["test:identity:journey:suite"]["run"]
commands = [line.strip() for line in suite.splitlines() if line.strip() and not line.lstrip().startswith("#")]
assert all("test:identity:ui" not in cmd for cmd in commands), f"test:identity:journey:suite must not invoke test:identity:ui: {commands}"
assert "test:identity:ui" in tasks["gate:rust:journeys"]["depends"], "gate:rust:journeys must include test:identity:ui"
PY
then
  ok "test:identity:journey:suite stays decoupled from SPA identity suite while gate:rust:journeys includes both"
else
  fail "test:identity:journey:suite must not invoke test:identity:ui and gate:rust:journeys must include test:identity:ui"
fi
# `cargo test` exits 0 when its filter matches nothing; nextest fails. No task
# the complete or Bifrost gate reaches may select tests through it.
if python3 - "$SCRIPT_DIR/../../../mise.toml" <<'PY'
import re, sys, tomllib
with open(sys.argv[1], "rb") as f:
    tasks = tomllib.load(f)["tasks"]
pending, reached = ["gate", "verify:bifrost"], set()
while pending:
    name = pending.pop()
    if name in reached or name not in tasks:
        continue
    reached.add(name)
    run = str(tasks[name].get("run", ""))
    assert "cargo test " not in run, f"{name} runs cargo test: {run}"
    pending += [*tasks[name].get("depends", []), *re.findall(r"mise run ([\w:-]+)", run)]
assert "test:gateway:journey:surfaces:inner" in reached
PY
then
  ok "gate lanes fail when a Rust test selection is empty"
else
  fail "gate lanes must select Rust tests with cargo nextest, not cargo test"
fi
# A Bifrost-only change runs this lint on hosts that hold no fork checkout of
# their own. Whether a file exceeds the ceiling is the lint's own result.
file_lines="$(WYRD_VORTEX_FORK_DIR='' mise run lint:bifrost:file-lines 2>&1 || true)"
if grep -qE 'file-lines: (OK|.*exceed the)' <<< "$file_lines"; then
  ok "the Bifrost line lint finds the pinned Vortex source without a local fork"
else
  fail "the Bifrost line lint must find the pinned Vortex source: $file_lines"
fi
if grep -q 'test:postgres:contract test:postgres:concurrency test:postgres:inventory' <<< "$(job nightly.yml postgres)"; then
  ok "nightly runs the isolated Postgres checks"
else
  fail "nightly must run the Postgres contract, concurrency, and inventory checks"
fi
# Verify mixed build script + TypeScript native change produces a non-empty wyrd family intersection.
mixed_files="$(mktemp)"
mixed_outputs="$(mktemp)"
printf '%s\n' "scripts/build.sh" "sdks/wyrd-sdk-ts/native/src/lib.rs" > "$mixed_files"
run_detect_clean "WYRD_CHANGED_FILES=$mixed_files" "GITHUB_OUTPUT=$mixed_outputs" > /dev/null
mixed_pkgs="$(grep -m1 '^rust_packages=' "$mixed_outputs" | cut -d= -f2-)"
if python3 - "$mixed_pkgs" <<'PY'
import json, subprocess, sys
selected = set(sys.argv[1].split())
meta = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], text=True))
root = meta["workspace_root"] + "/"
wyrd_family = {
    pkg["name"] for pkg in meta["packages"]
    if pkg["manifest_path"].removeprefix(root).startswith(("crates/wyrd/", "crates/wyrd-spec/"))
}
inter = selected & wyrd_family
assert inter, f"empty wyrd family intersection for selected={sorted(selected)}"
PY
then
  ok "mixed build.sh + TypeScript native change yields a non-empty wyrd family package intersection"
else
  fail "mixed build.sh + TypeScript native change must yield a non-empty wyrd family package intersection"
fi
rm -f "$mixed_files" "$mixed_outputs"
# Verify lints-test.yml gates Debian and Rocky image jobs on their direct detection outputs.
image_debian_job="$(job lints-test.yml image)"
image_rocky_job="$(job lints-test.yml image-rocky)"
if grep -q 'needs.changes.outputs.image_debian_matrix' <<< "$image_debian_job" \
  && grep -q 'scripts/build.sh image debian' <<< "$image_debian_job" \
  && grep -q 'outputs.package_server_rocky' <<< "$image_rocky_job" \
  && grep -q 'docker/official/rocky/Dockerfile' <<< "$image_rocky_job"; then
  ok "Debian and Rocky image CI jobs map cleanly to their owning detection outputs and Dockerfiles"
else
  fail "image and image-rocky jobs must gate on image_debian_matrix / package_server_rocky"
fi
for sdk_entry in rust-client:rust_client_matrix typescript:typescript_matrix python:python_matrix; do
  sdk_job="${sdk_entry%%:*}"
  sdk_out="${sdk_entry#*:}"
  block="$(job lints-test.yml "$sdk_job")"
  if grep -q "needs: changes$" <<< "$block" \
    && grep -q "needs.changes.outputs.${sdk_out}" <<< "$block" \
    && ! grep -q 'matrix-plan' <<< "$block"; then
    ok "$sdk_job consumes direct detection matrix $sdk_out without matrix-plan"
  else
    fail "$sdk_job must consume needs.changes.outputs.$sdk_out directly without matrix-plan"
  fi
done
if ! grep -q "\\\${{ *secrets\\." "$WORKFLOWS/lints-test.yml"; then
  ok "lints-test.yml uses no secrets"
else
  fail "lints-test.yml must not reach secrets from pull-request code"
fi
# Verify parsed YAML contracts for lints-test.yml: permissions, concurrency,
# offline mise lock check, direct checkouts, and ci-complete reconciliation wiring.
if uv run --quiet --no-project --with pyyaml==6.0.3 python3 - "$WORKFLOWS/lints-test.yml" <<'PY'
import sys, yaml

with open(sys.argv[1], encoding="utf-8") as fh:
    wf = yaml.safe_load(fh)

assert wf.get("permissions") == {"contents": "read"}, f"unexpected top-level permissions: {wf.get('permissions')}"
conc = wf.get("concurrency", {})
assert conc.get("cancel-in-progress") == "${{ github.event_name == 'pull_request' }}", conc

jobs = wf["jobs"]
assert "matrix-plan" not in jobs, "matrix-plan must be removed"
for job_id, job_def in jobs.items():
    perms = job_def.get("permissions")
    if job_id == "ci-complete":
        assert perms == {"contents": "read", "actions": "read"}, f"ci-complete permissions wrong: {perms}"
    else:
        assert perms is None or "actions" not in perms, f"{job_id} must not have actions permission: {perms}"
    for step in job_def.get("steps", []):
        if str(step.get("uses", "")).startswith("actions/checkout@"):
            with_cfg = step.get("with") or {}
            assert "ref" not in with_cfg, f"{job_id} checkout overrides ref: {with_cfg}"
    if job_id != "changes":
        job_yaml = yaml.safe_dump(job_def)
        assert "WYRD_TESTED_SHA" in job_yaml or "WYRD_VERIFY_CHECKOUT" in job_yaml, (
            f"{job_id} must verify checkout against tested_sha"
        )

changes_steps = jobs["changes"]["steps"]
assert any(
    s.get("uses") == "./.github/actions/setup-mise"
    and (s.get("with") or {}).get("install") is False
    and (s.get("with") or {}).get("cache") is False
    for s in changes_steps
), "offline setup-mise check must be preserved"
assert any("mise lock --check" in str(s.get("run", "")) for s in changes_steps), "mise lock --check must be preserved"
assert any(
    str(s.get("uses", "")).startswith("actions/upload-artifact@")
    and "ci-plan-attempt-" in str((s.get("with") or {}).get("name", ""))
    for s in changes_steps
), "changes must upload ci-plan-attempt artifact"

ci_complete = jobs["ci-complete"]
assert ci_complete.get("if") == "${{ !cancelled() }}", ci_complete.get("if")
assert ci_complete.get("needs") == [
    "changes", "ci", "rust-client", "typescript", "python",
    "docs", "ui", "image", "build-rocky-bundle", "image-rocky",
], ci_complete.get("needs")
PY
then
  ok "lints-test.yml parsed YAML contracts (actions:read scope, concurrency, checkouts, offline lock check, plan artifact)"
else
  fail "lints-test.yml parsed YAML contracts failed"
fi
# Reads parsed YAML, so commented-out triggers, steps, and paths do not count.
if uv run --quiet --script "$SCRIPT_DIR/check-workflow-contracts.py"; then
  ok "cloud triggers, publisher evidence, and docs deploy paths hold"
else
  fail "cloud triggers, publisher evidence, and docs deploy paths must hold"
fi

# --- Scenario 3: the server image lane follows the server binary -------------

check_selection "leaf crate leaves the server image alone" \
  "package_server=false" \
  "crates/wyrd/wyrd/src/lib.rs"
check_selection "shared Skald change builds the server image" \
  "package_server=true" \
  "crates/skald/skald-cache/src/lib.rs"
check_selection "wire contract builds the server image" \
  "package_server=true" \
  "crates/wyrd-spec/src/lib.rs"
check_selection "shipped SPA source builds the server image" \
  "package_server=true" \
  "crates/wyrd/wyrd-server/wyrd-ui/spa/routes/tenant/AccountPage.tsx"
check_selection "browser test harness leaves the server image alone" \
  "package_server=false" \
  "crates/wyrd/wyrd-server/wyrd-ui/tests/account.integration.test.ts"
check_selection "TypeScript SDK change leaves the server image alone" \
  "package_server=false" \
  "sdks/wyrd-sdk-ts/wyrd/src/index.ts"
check_selection "docs change leaves the server image alone" \
  "package_server=false" \
  "docs/src/index.mdx"
check_selection "unknown impact builds the server image" \
  "package_server=true" \
  "scripts/postgres/with-test-postgres.sh"

# verify-release-artifacts.sh accepts exactly the recorded, verified bytes.
VERIFY_ARTIFACTS="$SCRIPT_DIR/../verify-release-artifacts.sh"
artifacts="$(mktemp -d)"
(cd "$artifacts" && printf 'wheel' > a.whl && printf 'sdist' > b.tar.gz \
  && sha256sum a.whl > SHA256SUMS.one && sha256sum b.tar.gz > SHA256SUMS.two)
if bash "$VERIFY_ARTIFACTS" "$artifacts" > /dev/null; then
  ok "recorded artifacts verify"
else
  fail "recorded artifacts must verify"
fi
printf 'rebuilt' > "$artifacts/a.whl"
if ! bash "$VERIFY_ARTIFACTS" "$artifacts" > /dev/null 2>&1; then
  ok "rebuilt artifact bytes are rejected"
else
  fail "rebuilt artifact bytes must be rejected"
fi
(cd "$artifacts" && sha256sum a.whl > SHA256SUMS.one && printf 'extra' > c.whl)
if ! bash "$VERIFY_ARTIFACTS" "$artifacts" > /dev/null 2>&1; then
  ok "unrecorded artifact is rejected"
else
  fail "unrecorded artifact must be rejected"
fi
rm -f "$artifacts"/SHA256SUMS.* "$artifacts/c.whl"
if ! bash "$VERIFY_ARTIFACTS" "$artifacts" > /dev/null 2>&1; then
  ok "missing digest record is rejected"
else
  fail "missing digest record must be rejected"
fi
rm -rf "$artifacts"

# Rocky image verification must provision Rust/mise via the shared setup action,
# and ci-complete must aggregate build-rocky-bundle directly so a failed bundle
# cannot slip past verify-required-jobs.sh when image-rocky is skipped.
image_rocky_block="$(job lints-test.yml image-rocky)"
if grep -q './.github/actions/setup-rust-ci' <<< "$image_rocky_block"; then
  ok "image-rocky provisions Rust/mise via setup-rust-ci"
else
  fail "image-rocky must invoke ./.github/actions/setup-rust-ci"
fi

ci_complete_block="$(job lints-test.yml ci-complete)"
if grep -q 'build-rocky-bundle' <<< "$ci_complete_block" \
  && grep -q 'build-rocky-bundle=\${{ needs\.build-rocky-bundle\.result }}' <<< "$ci_complete_block" \
  && grep -q 'image-rocky=\${{ needs\.image-rocky\.result }}' <<< "$ci_complete_block"; then
  ok "ci-complete aggregates build-rocky-bundle and image-rocky directly"
else
  fail "ci-complete must list and aggregate build-rocky-bundle and image-rocky"
fi

# --- Scenario 4: REQ-004 direct SDK/image matrices and single effective plan --

if python3 - "$DETECT" "$SCRIPT_DIR/.." <<'PY'
import json, os, subprocess, sys, tempfile
from pathlib import Path

detect = sys.argv[1]
scripts_dir = sys.argv[2]
sys.path.insert(0, scripts_dir)
from verify_required_jobs import parse_plan

def run_detect(event: str, *paths: str) -> dict[str, str]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        changed = root / "changed.txt"
        changed.write_text("\n".join(paths) + ("\n" if paths else ""), encoding="utf-8")
        out = root / "out.txt"
        plan_file = root / "plan.json"
        env = {
            k: v
            for k, v in os.environ.items()
            if k
            not in {
                "GITHUB_EVENT_NAME",
                "GITHUB_SHA",
                "GITHUB_RUN_ID",
                "GITHUB_RUN_ATTEMPT",
                "GITHUB_STEP_SUMMARY",
                "WYRD_EVENT_NAME",
                "WYRD_CHANGE_BASE",
                "WYRD_CHANGE_HEAD",
                "WYRD_MERGE_SHA",
                "WYRD_TESTED_SHA",
                "WYRD_CHANGED_FILES",
                "WYRD_PLAN_FILE",
                "WYRD_CARGO_METADATA",
            }
        }
        env.update(
            {
                "WYRD_CHANGED_FILES": str(changed),
                "WYRD_EVENT_NAME": event,
                "WYRD_CHANGE_BASE": "1" * 40,
                "WYRD_CHANGE_HEAD": "2" * 40,
                "WYRD_MERGE_SHA": "3" * 40 if event == "pull_request" else "",
                "GITHUB_RUN_ID": "42",
                "GITHUB_RUN_ATTEMPT": "1",
                "GITHUB_OUTPUT": str(out),
                "WYRD_PLAN_FILE": str(plan_file),
            }
        )
        subprocess.run(["bash", detect], env=env, check=True, stdout=subprocess.DEVNULL)
        parsed = dict(line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines() if "=" in line)
        assert parsed["ci_plan"] == plan_file.read_text(encoding="utf-8").strip()
        parse_plan(json.loads(parsed["ci_plan"]))
        return parsed

scoped_os = ["ubuntu-24.04", "macos-15"]
full_os = ["macos-15"]
py_scoped_push = [
    {"os": "ubuntu-24.04", "python-version": "3.13"},
    {"os": "macos-15", "python-version": "3.13"},
]
py_scoped_pr = [*py_scoped_push, {"os": "ubuntu-24.04", "python-version": "3.14"}]
py_full_push = [{"os": "macos-15", "python-version": "3.13"}]
py_full_pr = [*py_full_push, {"os": "ubuntu-24.04", "python-version": "3.14"}]

for event, py_scoped, py_full in (
    ("push", py_scoped_push, py_full_push),
    ("pull_request", py_scoped_pr, py_full_pr),
):
    # Scoped Rust client only
    r = run_detect(event, "sdks/wyrd-sdk-rust/src/lib.rs")
    assert json.loads(r["rust_client_matrix"]) == scoped_os
    assert json.loads(r["typescript_matrix"]) == []
    assert json.loads(r["python_matrix"]) == []

    # Scoped TypeScript only
    r = run_detect(event, "sdks/wyrd-sdk-ts/wyrd/src/index.ts")
    assert json.loads(r["rust_client_matrix"]) == []
    assert json.loads(r["typescript_matrix"]) == scoped_os
    assert json.loads(r["python_matrix"]) == []

    # Scoped Python only
    r = run_detect(event, "sdks/wyrd-sdk-python/python/wyrd/__init__.py")
    assert json.loads(r["rust_client_matrix"]) == []
    assert json.loads(r["typescript_matrix"]) == []
    assert json.loads(r["python_matrix"]) == py_scoped

    # All three SDKs together (shared client)
    r = run_detect(event, "crates/shared/wyrd-client/src/config.rs")
    assert json.loads(r["rust_client_matrix"]) == scoped_os
    assert json.loads(r["typescript_matrix"]) == scoped_os
    assert json.loads(r["python_matrix"]) == py_scoped

    # Full gate (global input): full Linux shards cover Linux 3.13 & docs, SDKs follow REQ-004
    r = run_detect(event, "Cargo.lock")
    assert json.loads(r["rust_client_matrix"]) == full_os
    assert json.loads(r["typescript_matrix"]) == full_os
    assert json.loads(r["python_matrix"]) == py_full
    assert json.loads(r["image_debian_matrix"]) == ["ubuntu-24.04", "ubuntu-24.04-arm"]
    full_plan = json.loads(r["ci_plan"])
    roles = {job["role"] for job in full_plan["jobs"]}
    assert "docs" not in roles, "full gate runs docs:check inside gate:checks, not standalone docs"
    assert {"ci", "rust-client", "typescript", "python", "ui", "image", "build-rocky-bundle", "image-rocky"} <= roles
    rocky_img = next(job for job in full_plan["jobs"] if job["role"] == "image-rocky")
    assert rocky_img["needs"] == ["build-rocky-bundle"]

    # Empty route (accounted)
    r = run_detect(event, "changes/active/example/spec.md")
    empty_plan = json.loads(r["ci_plan"])
    assert empty_plan["accounted_empty"] is True and empty_plan["jobs"] == []
    assert json.loads(r["rust_client_matrix"]) == []
    assert json.loads(r["typescript_matrix"]) == []
    assert json.loads(r["python_matrix"]) == []
    assert json.loads(r["image_debian_matrix"]) == []

    # Docs standalone vs UI vs Debian vs Rocky
    docs_plan = json.loads(run_detect(event, "docs/src/index.mdx")["ci_plan"])
    assert [job["name"] for job in docs_plan["jobs"]] == ["docs"]
    ui_plan = json.loads(run_detect(event, "crates/wyrd/wyrd-server/wyrd-ui/tests/account.integration.test.ts")["ci_plan"])
    assert "ui" in [job["name"] for job in ui_plan["jobs"]]
    deb_plan = json.loads(run_detect(event, "docker/official/debian/Dockerfile")["ci_plan"])
    assert [job["name"] for job in deb_plan["jobs"]] == ["image (ubuntu-24.04)", "image (ubuntu-24.04-arm)"]
    rocky_plan = json.loads(run_detect(event, "docker/official/rocky/Dockerfile")["ci_plan"])
    assert [job["name"] for job in rocky_plan["jobs"]] == ["rocky bundle (amd64)", "image (rocky-9-amd64)"]
PY
then
  ok "REQ-004 four-row SDK inventory, direct matrices, and single effective plan hold on PR and push"
else
  fail "REQ-004 four-row SDK inventory and effective plan check failed"
fi

# --- Scenario 5: REQ-001 real Git candidate verification and base..merge diff -

# Keep the subshell outside conditionals so errexit covers every assertion.
(
  REPO_ROOT="$(git rev-parse --show-toplevel)"
  git_sandbox="$(mktemp -d)"
  trap 'rm -rf "$git_sandbox"' EXIT
  trap 'echo "FAIL real Git candidate verification at line $LINENO" >&2' ERR
  git_meta="$git_sandbox/metadata.json"
  cargo metadata --no-deps --format-version 1 --locked > "$git_meta"
  cd "$git_sandbox"
  git init -q -b main
  cp "$REPO_ROOT/mise.toml" mise.toml
  mkdir -p crates/wyrd/wyrd-testing/tests/server_platform docs/src changes/active/example
  printf 'initial\n' > README.md
  printf 'lock-v1\n' > Cargo.lock
  printf '// identity_ui_e2e v1\n' > crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs
  printf '# guide v1\n' > docs/src/index.mdx
  printf 'seeded delivery note\n' > changes/active/example/seeded-note.md
  git add mise.toml README.md Cargo.lock \
    crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs \
    docs/src/index.mdx changes/active/example/seeded-note.md
  git -c user.name=Test -c user.email=test@example.com commit -q -m "base"
  base_sha="$(git rev-parse HEAD)"

  # PR branch predating a trunk-only global change edits identity_ui_e2e.rs + a delivery record.
  git checkout -q -b feature
  printf '// identity_ui_e2e v2\n' > crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs
  printf '# review record\n' > changes/active/example/review.md
  git add crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs changes/active/example/review.md
  git -c user.name=Test -c user.email=test@example.com commit -q -m "feature identity test and review record"
  head_sha="$(git rev-parse HEAD)"

  # Trunk advances with an unrelated global input (Cargo.lock).
  git checkout -q main
  printf 'lock-v2\n' > Cargo.lock
  git add Cargo.lock
  git -c user.name=Test -c user.email=test@example.com commit -q -m "trunk global Cargo.lock update"
  base2_sha="$(git rev-parse HEAD)"

  # Valid GitHub PR merge commit: parent 1 = base2_sha, parent 2 = head_sha
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$head_sha" -m "pr merge"
  merge_sha="$(git rev-parse HEAD)"

  # Merge-only conflict resolution edit present only in merge_edit_sha, not head_sha.
  git checkout -q -b merge-edit "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff --no-commit "$head_sha"
  printf '# guide merge resolution\n' > docs/src/index.mdx
  git add docs/src/index.mdx
  git -c user.name=Test -c user.email=test@example.com commit -q -m "pr merge with resolution edit"
  merge_edit_sha="$(git rev-parse HEAD)"

  # Pure rename (git mv) from a product file into changes/ (must retain old product owner).
  git checkout -q -b mv-into-changes "$base2_sha"
  git mv docs/src/index.mdx changes/active/example/moved-from-docs.md
  git -c user.name=Test -c user.email=test@example.com commit -q -m "move docs into changes"
  mv_into_head="$(git rev-parse HEAD)"
  git checkout -q -b mv-into-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$mv_into_head" -m "merge move into changes"
  mv_into_merge="$(git rev-parse HEAD)"

  # Pure rename (git mv) from changes/ out into a product path (must retain both paths and new owner).
  git checkout -q -b mv-out-of-changes "$base2_sha"
  git mv changes/active/example/seeded-note.md docs/src/moved-out.mdx
  git -c user.name=Test -c user.email=test@example.com commit -q -m "move note out of changes into docs"
  mv_out_head="$(git rev-parse HEAD)"
  git checkout -q -b mv-out-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$mv_out_head" -m "merge move out of changes"
  mv_out_merge="$(git rev-parse HEAD)"

  # Later evidence-only push to the PR branch merged onto a newer trunk with another Cargo.lock update.
  git checkout -q feature
  printf '# later evidence\n' > changes/active/example/evidence.md
  git add changes/active/example/evidence.md
  git -c user.name=Test -c user.email=test@example.com commit -q -m "evidence-only push"
  head2_sha="$(git rev-parse HEAD)"
  git checkout -q -b trunk3 "$base2_sha"
  printf 'lock-v3\n' > Cargo.lock
  git add Cargo.lock
  git -c user.name=Test -c user.email=test@example.com commit -q -m "trunk global Cargo.lock update 2"
  base3_sha="$(git rev-parse HEAD)"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$head2_sha" -m "pr merge after evidence push"
  merge2_sha="$(git rev-parse HEAD)"

  # Swapped parent order merge: parent 1 = head_sha, parent 2 = base2_sha
  git checkout -q -b swapped "$head_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$base2_sha" -m "swapped merge"
  swapped_sha="$(git rev-parse HEAD)"

  # 3-parent octopus merge
  git checkout -q -b side "$base_sha"
  printf 'side\n' > NOTES.md
  git add NOTES.md
  git -c user.name=Test -c user.email=test@example.com commit -q -m "side"
  side_sha="$(git rev-parse HEAD)"
  git checkout -q -b octopus "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$head_sha" "$side_sha" -m "octopus"
  octopus_sha="$(git rev-parse HEAD)"

  # 1. Verified base..merge excludes trunk-only Cargo.lock and retains identity_ui_e2e.rs obligations.
  git checkout -q "$merge_sha"
  out_ok="$git_sandbox/out_ok.txt"
  sum_ok="$git_sandbox/sum_ok.md"
  plan_ok="$git_sandbox/plan_ok.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$head_sha" \
    "WYRD_MERGE_SHA=$merge_sha" \
    "WYRD_PLAN_FILE=$plan_ok" \
    "GITHUB_OUTPUT=$out_ok" \
    "GITHUB_STEP_SUMMARY=$sum_ok" > /dev/null

  grep -qx "change_base=$base2_sha" "$out_ok"
  grep -qx "change_head=$head_sha" "$out_ok"
  grep -qx "tested_sha=$merge_sha" "$out_ok"
  grep -qx "event_name=pull_request" "$out_ok"
  grep -qx "full_gate=false" "$out_ok"
  grep -q "$base2_sha" "$sum_ok"
  grep -q "$head_sha" "$sum_ok"
  grep -q "$merge_sha" "$sum_ok"
  grep -q "crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs" "$sum_ok"
  grep -q "changes/active/example/review.md" "$sum_ok"
  if grep -q "Cargo.lock" "$sum_ok"; then
    echo "unexpected trunk-only Cargo.lock in $sum_ok" >&2
    exit 1
  fi
  grep -q "lane test:board:ui:" "$sum_ok"
  grep -q "lane test:identity:ui:" "$sum_ok"
  grep -q "neutral: changes/active/example/review.md" "$sum_ok"
  grep -q "Planned jobs" "$sum_ok"

  python3 - "$plan_ok" <<'PY'
import json, sys
plan = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert plan["full_gate"] is False and plan["bifrost_only"] is False
by_name = {job["name"]: job for job in plan["jobs"]}
expected_names = {
    "ci (checks)",
    "ci (rust:families)",
    "ci (rust:journeys)",
    "image (ubuntu-24.04)",
    "image (ubuntu-24.04-arm)",
    "rocky bundle (amd64)",
    "image (rocky-9-amd64)",
}
assert set(by_name) == expected_names, sorted(by_name)
assert set(by_name["ci (rust:journeys)"]["lanes"]) == {"test:board:ui", "test:identity:ui"}
assert "WYRD_UI_BOARD_SUITE=providers" in by_name["ci (rust:journeys)"]["filters"]
assert by_name["image (rocky-9-amd64)"]["needs"] == ["build-rocky-bundle"]
PY

  # 2. Merge-only conflict resolution edit is included without pulling in trunk-only Cargo.lock.
  git checkout -q "$merge_edit_sha"
  out_me="$git_sandbox/out_me.txt"
  sum_me="$git_sandbox/sum_me.md"
  plan_me="$git_sandbox/plan_me.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$head_sha" \
    "WYRD_MERGE_SHA=$merge_edit_sha" \
    "WYRD_PLAN_FILE=$plan_me" \
    "GITHUB_OUTPUT=$out_me" \
    "GITHUB_STEP_SUMMARY=$sum_me" > /dev/null
  grep -qx "full_gate=false" "$out_me"
  grep -qx "docs=true" "$out_me"
  grep -q "docs/src/index.mdx" "$sum_me"
  grep -q "docs: docs input docs/src/index.mdx" "$sum_me"
  if grep -q "Cargo.lock" "$sum_me"; then
    echo "unexpected trunk-only Cargo.lock in $sum_me" >&2
    exit 1
  fi
  python3 - "$plan_me" <<'PY'
import json, sys
plan = json.loads(open(sys.argv[1], encoding="utf-8").read())
names = {job["name"] for job in plan["jobs"]}
assert "docs" in names and "ci (rust:journeys)" in names and "image (rocky-9-amd64)" in names, sorted(names)
PY

  # 3a. Move from product path into changes/ retains both paths (--no-renames) and product jobs.
  git checkout -q "$mv_into_merge"
  out_mvi="$git_sandbox/out_mvi.txt"
  sum_mvi="$git_sandbox/sum_mvi.md"
  plan_mvi="$git_sandbox/plan_mvi.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$mv_into_head" \
    "WYRD_MERGE_SHA=$mv_into_merge" \
    "WYRD_PLAN_FILE=$plan_mvi" \
    "GITHUB_OUTPUT=$out_mvi" \
    "GITHUB_STEP_SUMMARY=$sum_mvi" > /dev/null
  grep -qx "full_gate=false" "$out_mvi"
  grep -qx "docs=true" "$out_mvi"
  grep -q "docs/src/index.mdx" "$sum_mvi"
  grep -q "changes/active/example/moved-from-docs.md" "$sum_mvi"
  python3 - "$plan_mvi" <<'PY'
import json, sys
plan = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert [job["name"] for job in plan["jobs"]] == ["docs"], plan["jobs"]
PY

  # 3b. Move from changes/ out into product path retains both paths (--no-renames) and product jobs.
  git checkout -q "$mv_out_merge"
  out_mvo="$git_sandbox/out_mvo.txt"
  sum_mvo="$git_sandbox/sum_mvo.md"
  plan_mvo="$git_sandbox/plan_mvo.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$mv_out_head" \
    "WYRD_MERGE_SHA=$mv_out_merge" \
    "WYRD_PLAN_FILE=$plan_mvo" \
    "GITHUB_OUTPUT=$out_mvo" \
    "GITHUB_STEP_SUMMARY=$sum_mvo" > /dev/null
  grep -qx "full_gate=false" "$out_mvo"
  grep -qx "docs=true" "$out_mvo"
  grep -q "changes/active/example/seeded-note.md" "$sum_mvo"
  grep -q "docs/src/moved-out.mdx" "$sum_mvo"
  python3 - "$plan_mvo" <<'PY'
import json, sys
plan = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert [job["name"] for job in plan["jobs"]] == ["docs"], plan["jobs"]
PY

  # 4. Later evidence-only push still checks the cumulative PR product diff identically.
  git checkout -q "$merge2_sha"
  out_ev="$git_sandbox/out_ev.txt"
  sum_ev="$git_sandbox/sum_ev.md"
  plan_ev="$git_sandbox/plan_ev.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base3_sha" \
    "WYRD_CHANGE_HEAD=$head2_sha" \
    "WYRD_MERGE_SHA=$merge2_sha" \
    "WYRD_PLAN_FILE=$plan_ev" \
    "GITHUB_OUTPUT=$out_ev" \
    "GITHUB_STEP_SUMMARY=$sum_ev" > /dev/null
  grep -qx "full_gate=false" "$out_ev"
  grep -q "crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs" "$sum_ev"
  grep -q "changes/active/example/review.md" "$sum_ev"
  grep -q "changes/active/example/evidence.md" "$sum_ev"
  grep -q "neutral: changes/active/example/evidence.md" "$sum_ev"
  if grep -q "Cargo.lock" "$sum_ev"; then
    echo "unexpected trunk-only Cargo.lock in $sum_ev" >&2
    exit 1
  fi
  python3 - "$plan_ok" "$plan_ev" <<'PY'
import json, sys
p1 = json.loads(open(sys.argv[1], encoding="utf-8").read())
p2 = json.loads(open(sys.argv[2], encoding="utf-8").read())
assert p1["jobs"] == p2["jobs"], (p1["jobs"], p2["jobs"])
assert p1["selection"] == p2["selection"], (p1["selection"], p2["selection"])
assert p1["full_gate"] == p2["full_gate"] is False
assert p1["bifrost_only"] == p2["bifrost_only"] is False
PY

  # Restore initial valid merge commit for ownership, push, and negative candidate checks.
  git checkout -q "$merge_sha"

  # A container may run as a different owner from the runner's checkout.
  (
    unset GIT_CONFIG_PARAMETERS
    export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_COUNT=0
    export GIT_TEST_ASSUME_DIFFERENT_OWNER=1 LC_ALL=C
    if git rev-parse --verify 'HEAD^{commit}' 2>ownership.err; then
      echo "expected Git to refuse the differently owned checkout" >&2
      exit 1
    fi
    grep -q "dubious ownership" ownership.err

    bash "$SCRIPT_DIR/../verify-checkout.sh" "$merge_sha"
    if bash "$SCRIPT_DIR/../verify-checkout.sh" "$head_sha" 2>mismatch.err; then
      echo "verify-checkout.sh accepted wrong HEAD" >&2
      exit 1
    fi
    grep -Fq "$merge_sha" mismatch.err
    grep -Fq "$head_sha" mismatch.err
  )

  # Push non-zero base..head works cleanly.
  out_push="$git_sandbox/out_push.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=push" \
    "WYRD_CHANGE_BASE=$base_sha" \
    "WYRD_CHANGE_HEAD=$head_sha" \
    "GITHUB_OUTPUT=$out_push" > /dev/null
  grep -qx "event_name=push" "$out_push"
  grep -qx "tested_sha=$head_sha" "$out_push"
  grep -qx "full_gate=false" "$out_push"
  grep -qx "package_server=true" "$out_push"

  # Real Git unusual-path regressions across PR (base..merge), push (before..head),
  # and zero-base (ls-tree -z): trailing space, whitespace-only, non-ASCII UTF-8,
  # and embedded-newline filenames.
  # 5a. Trailing space on a neutral-looking path -> full gate on PR and push.
  git checkout -q -b trailing-space "$base2_sha"
  mkdir -p changes/active/x
  printf '# trailing space\n' > 'changes/active/x/review.md '
  git add 'changes/active/x/review.md '
  git -c user.name=Test -c user.email=test@example.com commit -q -m "add trailing space file"
  ts_head="$(git rev-parse HEAD)"
  git checkout -q -b trailing-space-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$ts_head" -m "merge trailing space"
  ts_merge="$(git rev-parse HEAD)"

  out_ts_pr="$git_sandbox/out_ts_pr.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$ts_head" \
    "WYRD_MERGE_SHA=$ts_merge" \
    "GITHUB_OUTPUT=$out_ts_pr" > /dev/null
  grep -qx "any=true" "$out_ts_pr"
  grep -qx "full_gate=true" "$out_ts_pr"

  out_ts_push="$git_sandbox/out_ts_push.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=push" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$ts_head" \
    "GITHUB_OUTPUT=$out_ts_push" > /dev/null
  grep -qx "any=true" "$out_ts_push"
  grep -qx "full_gate=true" "$out_ts_push"

  # 5b. Whitespace-only filename ("   ") -> any=true, full_gate=true on PR and push.
  git checkout -q -b spaces-only "$base2_sha"
  printf 'spaces\n' > '   '
  git add '   '
  git -c user.name=Test -c user.email=test@example.com commit -q -m "add three-space file"
  sp_head="$(git rev-parse HEAD)"
  git checkout -q -b spaces-only-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$sp_head" -m "merge three-space file"
  sp_merge="$(git rev-parse HEAD)"

  out_sp_pr="$git_sandbox/out_sp_pr.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$sp_head" \
    "WYRD_MERGE_SHA=$sp_merge" \
    "GITHUB_OUTPUT=$out_sp_pr" > /dev/null
  grep -qx "any=true" "$out_sp_pr"
  grep -qx "full_gate=true" "$out_sp_pr"

  out_sp_push="$git_sandbox/out_sp_push.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=push" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$sp_head" \
    "GITHUB_OUTPUT=$out_sp_push" > /dev/null
  grep -qx "any=true" "$out_sp_push"
  grep -qx "full_gate=true" "$out_sp_push"

  # 5c. Non-ASCII UTF-8 neutral record (changes/active/café/review.md) -> accounted empty
  # on PR and push (unquoted via -z), and visible unquoted in zero-base ls-tree summary.
  git checkout -q -b utf8-neutral "$base2_sha"
  mkdir -p 'changes/active/café'
  printf '# utf8 review\n' > 'changes/active/café/review.md'
  git add 'changes/active/café/review.md'
  git -c user.name=Test -c user.email=test@example.com commit -q -m "add utf8 neutral review"
  utf8_head="$(git rev-parse HEAD)"
  git checkout -q -b utf8-neutral-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$utf8_head" -m "merge utf8 neutral review"
  utf8_merge="$(git rev-parse HEAD)"

  out_u8_pr="$git_sandbox/out_u8_pr.txt"
  sum_u8_pr="$git_sandbox/sum_u8_pr.md"
  plan_u8_pr="$git_sandbox/plan_u8_pr.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$utf8_head" \
    "WYRD_MERGE_SHA=$utf8_merge" \
    "WYRD_PLAN_FILE=$plan_u8_pr" \
    "GITHUB_OUTPUT=$out_u8_pr" \
    "GITHUB_STEP_SUMMARY=$sum_u8_pr" > /dev/null
  grep -qx "any=true" "$out_u8_pr"
  grep -qx "full_gate=false" "$out_u8_pr"
  grep -q 'changes/active/café/review.md' "$sum_u8_pr"
  python3 - "$plan_u8_pr" <<'PY'
import json, sys
p = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert p["accounted_empty"] is True and p["jobs"] == [], p
PY

  out_u8_push="$git_sandbox/out_u8_push.txt"
  plan_u8_push="$git_sandbox/plan_u8_push.json"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=push" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$utf8_head" \
    "WYRD_PLAN_FILE=$plan_u8_push" \
    "GITHUB_OUTPUT=$out_u8_push" > /dev/null
  grep -qx "any=true" "$out_u8_push"
  grep -qx "full_gate=false" "$out_u8_push"
  python3 - "$plan_u8_push" <<'PY'
import json, sys
p = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert p["accounted_empty"] is True and p["jobs"] == [], p
PY

  # 5d. Zero-base push (ls-tree -r -z) on a tree containing only UTF-8 neutral files
  # vs a tree containing a trailing-space file preserves exact paths without quoting.
  zb_repo="$git_sandbox/zb-repo"
  mkdir -p "$zb_repo/changes/active/café"
  (
    cd "$zb_repo"
    git init -q -b main
    cp "$REPO_ROOT/mise.toml" mise.toml
    printf '# utf8 only\n' > 'changes/active/café/review.md'
    git add 'changes/active/café/review.md'
    git -c user.name=Test -c user.email=test@example.com commit -q -m "utf8 neutral root"
    zb_u8="$(git rev-parse HEAD)"
    out_zb_u8="$git_sandbox/out_zb_u8.txt"
    sum_zb_u8="$git_sandbox/sum_zb_u8.md"
    plan_zb_u8="$git_sandbox/plan_zb_u8.json"
    run_detect_clean \
      "WYRD_CARGO_METADATA=$git_meta" \
      "WYRD_EVENT_NAME=push" \
      "WYRD_CHANGE_BASE=$(printf '%040d' 0)" \
      "WYRD_CHANGE_HEAD=$zb_u8" \
      "WYRD_PLAN_FILE=$plan_zb_u8" \
      "GITHUB_OUTPUT=$out_zb_u8" \
      "GITHUB_STEP_SUMMARY=$sum_zb_u8" > /dev/null
    grep -qx "any=true" "$out_zb_u8"
    grep -qx "full_gate=false" "$out_zb_u8"
    grep -q 'changes/active/café/review.md' "$sum_zb_u8"
    python3 - "$plan_zb_u8" <<'PY'
import json, sys
p = json.loads(open(sys.argv[1], encoding="utf-8").read())
assert p["accounted_empty"] is True and p["jobs"] == [], p
PY

    printf '# trailing space\n' > 'changes/active/café/review.md '
    git add 'changes/active/café/review.md '
    git -c user.name=Test -c user.email=test@example.com commit -q -m "add trailing space to zero-base tree"
    zb_ts="$(git rev-parse HEAD)"
    out_zb_ts="$git_sandbox/out_zb_ts.txt"
    run_detect_clean \
      "WYRD_CARGO_METADATA=$git_meta" \
      "WYRD_EVENT_NAME=push" \
      "WYRD_CHANGE_BASE=$(printf '%040d' 0)" \
      "WYRD_CHANGE_HEAD=$zb_ts" \
      "GITHUB_OUTPUT=$out_zb_ts" > /dev/null
    grep -qx "any=true" "$out_zb_ts"
    grep -qx "full_gate=true" "$out_zb_ts"
  )

  # 5e. Embedded-newline filename in real Git PR merge fails closed and cannot inject outputs.
  git checkout -q -b newline-name "$base2_sha"
  nl_path=$'changes/active/x/bad\nfull_gate=false'
  mkdir -p changes/active/x
  printf 'newline\n' > "$nl_path"
  git add "$nl_path"
  git -c user.name=Test -c user.email=test@example.com commit -q -m "add newline filename"
  nl_head="$(git rev-parse HEAD)"
  git checkout -q -b newline-name-merge "$base2_sha"
  git -c user.name=Test -c user.email=test@example.com merge -q --no-ff "$nl_head" -m "merge newline filename"
  nl_merge="$(git rev-parse HEAD)"

  out_nl_pr="$git_sandbox/out_nl_pr.txt"
  run_detect_clean \
    "WYRD_CARGO_METADATA=$git_meta" \
    "WYRD_EVENT_NAME=pull_request" \
    "WYRD_CHANGE_BASE=$base2_sha" \
    "WYRD_CHANGE_HEAD=$nl_head" \
    "WYRD_MERGE_SHA=$nl_merge" \
    "GITHUB_OUTPUT=$out_nl_pr" > /dev/null
  grep -qx "any=true" "$out_nl_pr"
  grep -qx "full_gate=true" "$out_nl_pr"
  if grep -qx "full_gate=false" "$out_nl_pr"; then
    echo "newline filename injected full_gate=false into GITHUB_OUTPUT" >&2
    exit 1
  fi

  # Restore merge_sha before negative PR candidate checks.
  git checkout -q "$merge_sha"

  # Negative PR candidate checks: every mismatch must exit non-zero with a diagnostic.
  expect_candidate_fail() {
    local desc="$1" b="$2" h="$3" m="$4" co="$5"
    git checkout -q "$co"
    local err
    if err="$(run_detect_clean \
      "WYRD_CARGO_METADATA=$git_meta" \
      "WYRD_EVENT_NAME=pull_request" \
      "WYRD_CHANGE_BASE=$b" \
      "WYRD_CHANGE_HEAD=$h" \
      "WYRD_MERGE_SHA=$m" \
      "GITHUB_OUTPUT=/dev/null" 2>&1 >/dev/null)"; then
      echo "expected candidate verification failure for $desc" >&2
      exit 1
    fi
    if [[ "$err" != *"candidate verification failed"* ]]; then
      echo "missing diagnostic for $desc: $err" >&2
      exit 1
    fi
  }

  expect_candidate_fail "missing base commit" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "$head_sha" "$merge_sha" "$merge_sha"
  expect_candidate_fail "missing head commit" "$base2_sha" "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" "$merge_sha" "$merge_sha"
  expect_candidate_fail "missing merge commit" "$base2_sha" "$head_sha" "cccccccccccccccccccccccccccccccccccccccc" "$merge_sha"
  expect_candidate_fail "wrong checkout HEAD" "$base2_sha" "$head_sha" "$merge_sha" "$head_sha"
  expect_candidate_fail "1-parent non-merge commit" "$base_sha" "$head_sha" "$head_sha" "$head_sha"
  expect_candidate_fail "3-parent octopus merge" "$base2_sha" "$head_sha" "$octopus_sha" "$octopus_sha"
  expect_candidate_fail "swapped parent order" "$base2_sha" "$head_sha" "$swapped_sha" "$swapped_sha"
  expect_candidate_fail "wrong parent value" "$base_sha" "$head_sha" "$merge_sha" "$merge_sha"
)
ok "real Git PR base..merge diff, moves, evidence pushes, push range, and candidate mismatches pass"

echo ""
echo "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
