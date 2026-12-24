#!/usr/bin/env bash
# Bounded argument-capture regression tests for benchmarks/clickbench/benchmark.sh.
# Exercises CLICKBENCH_* environment overrides, explicit CLI precedence, and
# debug/dist binary selection without downloading datasets or running Postgres.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
readonly BENCHMARK_SH="${SCRIPT_DIR}/benchmark.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/wyrd-clickbench-test.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

CAPTURE_FILE="${TMP_ROOT}/captured_args.txt"
ENV_FILE="${TMP_ROOT}/captured_env.txt"
MISE_FILE="${TMP_ROOT}/captured_mise.txt"
BIN_USED_FILE="${TMP_ROOT}/captured_bin.txt"

make_fake_capacity() {
  local path="$1"
  local label="$2"
  mkdir -p "$(dirname "$path")"
  cat >"$path" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$label" >"\${TEST_BIN_USED_FILE}"
printf 'WYRD_SERVER_BIN=%s\n' "\${WYRD_SERVER_BIN:-}" >"\${TEST_ENV_FILE}"
printf 'WYRD_CLICKBENCH_DATA_DIR=%s\n' "\${WYRD_CLICKBENCH_DATA_DIR:-}" >>"\${TEST_ENV_FILE}"
printf 'WYRD_USE_NATIVE_RESOURCES=%s\n' "\${WYRD_USE_NATIVE_RESOURCES:-}" >>"\${TEST_ENV_FILE}"
: >"\${TEST_CAPTURE_FILE}"
for arg in "\$@"; do
  printf '%s\n' "\$arg" >>"\${TEST_CAPTURE_FILE}"
done
EOF
  chmod +x "$path"
}

make_fake_server() {
  local path="$1"
  mkdir -p "$(dirname "$path")"
  cat >"$path" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
  chmod +x "$path"
}

FAKE_BIN_DIR="${TMP_ROOT}/fake-bin"
mkdir -p "$FAKE_BIN_DIR"
make_fake_capacity "${FAKE_BIN_DIR}/capacity" "explicit"
make_fake_server "${FAKE_BIN_DIR}/wyrd-server"

cat >"${FAKE_BIN_DIR}/mise" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >"${TEST_MISE_FILE}"
EOF
chmod +x "${FAKE_BIN_DIR}/mise"

# Symlinked repo layout to test debug/dist local binary resolution without
# touching the real workspace's target/ directory.
FAKE_REPO="${TMP_ROOT}/repo"
mkdir -p "${FAKE_REPO}/benchmarks/clickbench"
ln -s "$BENCHMARK_SH" "${FAKE_REPO}/benchmarks/clickbench/benchmark.sh"
make_fake_capacity "${FAKE_REPO}/target/profiling/dist/capacity" "dist"
make_fake_server "${FAKE_REPO}/target/profiling/dist/wyrd-server"
make_fake_capacity "${FAKE_REPO}/target/debug/capacity" "debug"
make_fake_server "${FAKE_REPO}/target/debug/wyrd-server"

export TEST_CAPTURE_FILE="$CAPTURE_FILE"
export TEST_ENV_FILE="$ENV_FILE"
export TEST_MISE_FILE="$MISE_FILE"
export TEST_BIN_USED_FILE="$BIN_USED_FILE"

read_captured_args() {
  CAPTURED=()
  while IFS= read -r line; do
    CAPTURED+=("$line")
  done <"$CAPTURE_FILE"
}

count_flag() {
  local needle="$1"
  local count=0
  local arg
  for arg in "${CAPTURED[@]}"; do
    if [[ "$arg" == "$needle" ]]; then
      count=$((count + 1))
    fi
  done
  printf '%d\n' "$count"
}

has_captured_flag() {
  local needle="$1"
  [[ "$(count_flag "$needle")" -gt 0 ]]
}

has_captured_pair() {
  local flag="$1"
  local val="$2"
  local i
  for ((i = 0; i + 1 < ${#CAPTURED[@]}; i++)); do
    if [[ "${CAPTURED[$i]}" == "$flag" && "${CAPTURED[$((i + 1))]}" == "$val" ]]; then
      return 0
    fi
  done
  return 1
}

fail() {
  echo "FAIL: $*" >&2
  echo "Captured args: ${CAPTURED[*]:-<none>}" >&2
  exit 1
}

assert_pair() {
  local flag="$1"
  local val="$2"
  if ! has_captured_pair "$flag" "$val"; then
    fail "expected '${flag} ${val}' in captured args"
  fi
}

assert_flag() {
  local flag="$1"
  if ! has_captured_flag "$flag"; then
    fail "expected '${flag}' in captured args"
  fi
}

assert_absent() {
  local flag="$1"
  if has_captured_flag "$flag"; then
    fail "did not expect '${flag}' in captured args"
  fi
}

assert_count() {
  local flag="$1"
  local expected="$2"
  local actual
  actual="$(count_flag "$flag")"
  if [[ "$actual" -ne "$expected" ]]; then
    fail "expected '${flag}' count=${expected}, got ${actual}"
  fi
}

assert_env_line() {
  local expected="$1"
  if ! grep -Fxq "$expected" "$ENV_FILE"; then
    echo "FAIL: expected env line '${expected}' in ${ENV_FILE}" >&2
    cat "$ENV_FILE" >&2
    exit 1
  fi
}

run_clean_wrapper() {
  local script_path="$1"
  shift
  env -i \
    PATH="${FAKE_BIN_DIR}:${PATH}" \
    HOME="${TMP_ROOT}/home" \
    TMPDIR="${TMP_ROOT}" \
    DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
    CLICKBENCH_DROP_CACHES="0" \
    TEST_CAPTURE_FILE="$CAPTURE_FILE" \
    TEST_ENV_FILE="$ENV_FILE" \
    TEST_MISE_FILE="$MISE_FILE" \
    TEST_BIN_USED_FILE="$BIN_USED_FILE" \
    "$@" \
    bash "$script_path"
}

echo "[1/7] Testing documented CLICKBENCH_* env overrides..."
: >"$CAPTURE_FILE"
: >"$ENV_FILE"
run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FILES="1" \
  CLICKBENCH_VERIFY="1" \
  CLICKBENCH_QUERIES="0,20,42" \
  CLICKBENCH_RUNS="5" \
  TRIES="9" \
  CLICKBENCH_REUSE_STATE="/tmp/fake-state" \
  CLICKBENCH_PROFILE="cpu" \
  CLICKBENCH_ALLOW_DIRTY="1" \
  CLICKBENCH_EXTRA_ARGS="--tuned" \
  CLICKBENCH_DATA_DIR="/tmp/fake-data"
read_captured_args
[[ "${CAPTURED[0]:-}" == "clickbench" ]] || fail "expected first arg 'clickbench'"
missing=()
has_captured_pair --files 1 || missing+=("--files 1")
has_captured_flag --verify || missing+=("--verify")
has_captured_pair --queries "0,20,42" || missing+=("--queries 0,20,42")
has_captured_pair --runs 5 || missing+=("--runs 5")
has_captured_pair --reuse-state "/tmp/fake-state" || missing+=("--reuse-state /tmp/fake-state")
has_captured_pair --profile cpu || missing+=("--profile cpu")
has_captured_flag --allow-dirty || missing+=("--allow-dirty")
has_captured_flag --tuned || missing+=("--tuned")
if [[ ${#missing[@]} -gt 0 ]]; then
  fail "missing forwarded CLICKBENCH_* args: ${missing[*]}"
fi
assert_env_line "WYRD_CLICKBENCH_DATA_DIR=/tmp/fake-data"
assert_env_line "WYRD_USE_NATIVE_RESOURCES=1"

echo "[2/7] Testing TRIES fallback and falsy boolean flags..."
: >"$CAPTURE_FILE"
run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FILES="1" \
  CLICKBENCH_VERIFY="0" \
  CLICKBENCH_ALLOW_DIRTY="0" \
  TRIES="7"
read_captured_args
assert_pair --files 1
assert_pair --runs 7
assert_absent --verify
assert_absent --allow-dirty

echo "[3/7] Testing default --runs 3 when no runs env/CLI is set..."
: >"$CAPTURE_FILE"
run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0"
read_captured_args
assert_pair --runs 3

echo "[4/7] Testing explicit CLI precedence over CLICKBENCH_* env overrides..."
: >"$CAPTURE_FILE"
env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FILES="1" \
  CLICKBENCH_VERIFY="1" \
  CLICKBENCH_QUERIES="0,1" \
  CLICKBENCH_RUNS="5" \
  CLICKBENCH_REUSE_STATE="/tmp/env-state" \
  CLICKBENCH_PROFILE="heap" \
  CLICKBENCH_ALLOW_DIRTY="1" \
  bash "$BENCHMARK_SH" \
    --files 10 \
    --queries 20,28 \
    --runs 2 \
    --keep-state /tmp/cli-keep \
    --profile cpu \
    --verify \
    --allow-dirty
read_captured_args
assert_count --files 1
assert_pair --files 10
assert_count --queries 1
assert_pair --queries 20,28
assert_count --runs 1
assert_pair --runs 2
assert_pair --keep-state /tmp/cli-keep
assert_absent --reuse-state
assert_count --profile 1
assert_pair --profile cpu
assert_count --verify 1
assert_count --allow-dirty 1

: >"$CAPTURE_FILE"
env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_REUSE_STATE="/tmp/env-state" \
  bash "$BENCHMARK_SH" --reuse-state /tmp/cli-reuse
read_captured_args
assert_count --reuse-state 1
assert_pair --reuse-state /tmp/cli-reuse

echo "[5/7] Testing default dist vs --debug vs --release binary selection..."
: >"$CAPTURE_FILE"
: >"$MISE_FILE"
: >"$BIN_USED_FILE"
: >"$ENV_FILE"
run_clean_wrapper "${FAKE_REPO}/benchmarks/clickbench/benchmark.sh" \
  WYRD_CLICKBENCH_AUTO_BUILD="1" \
  CLICKBENCH_FILES="1" \
  CLICKBENCH_VERIFY="1"
read_captured_args
[[ "$(cat "$BIN_USED_FILE")" == "dist" ]] || { echo "FAIL: expected dist binary, got $(cat "$BIN_USED_FILE")" >&2; exit 1; }
[[ "$(cat "$MISE_FILE")" == "run bench:build" ]] || { echo "FAIL: expected 'run bench:build', got $(cat "$MISE_FILE")" >&2; exit 1; }
assert_env_line "WYRD_SERVER_BIN=${FAKE_REPO}/target/profiling/dist/wyrd-server"
assert_pair --files 1
assert_flag --verify
assert_absent --debug

: >"$CAPTURE_FILE"
: >"$MISE_FILE"
: >"$BIN_USED_FILE"
: >"$ENV_FILE"
env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CLICKBENCH_AUTO_BUILD="1" \
  CLICKBENCH_FILES="1" \
  CLICKBENCH_VERIFY="1" \
  bash "${FAKE_REPO}/benchmarks/clickbench/benchmark.sh" --debug
read_captured_args
[[ "$(cat "$BIN_USED_FILE")" == "debug" ]] || { echo "FAIL: expected debug binary, got $(cat "$BIN_USED_FILE")" >&2; exit 1; }
[[ "$(cat "$MISE_FILE")" == "run bench:build:debug" ]] || { echo "FAIL: expected 'run bench:build:debug', got $(cat "$MISE_FILE")" >&2; exit 1; }
assert_env_line "WYRD_SERVER_BIN=${FAKE_REPO}/target/debug/wyrd-server"
assert_pair --files 1
assert_flag --verify
assert_absent --debug

echo "[6/7] Testing canary family (--family / CLICKBENCH_FAMILY) validation and precedence..."
for fam in F1 F2 F3 F4 F5 F6; do
  : >"$CAPTURE_FILE"
  env -i \
    PATH="${FAKE_BIN_DIR}:${PATH}" \
    HOME="${TMP_ROOT}/home" \
    TMPDIR="${TMP_ROOT}" \
    DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
    CLICKBENCH_DROP_CACHES="0" \
    TEST_CAPTURE_FILE="$CAPTURE_FILE" \
    TEST_ENV_FILE="$ENV_FILE" \
    TEST_MISE_FILE="$MISE_FILE" \
    TEST_BIN_USED_FILE="$BIN_USED_FILE" \
    WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
    WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
    WYRD_CLICKBENCH_AUTO_BUILD="0" \
    CLICKBENCH_QUERIES="0,1" \
    bash "$BENCHMARK_SH" --family "$fam"
  read_captured_args
  assert_count --family 1
  assert_pair --family "$fam"
  assert_absent --queries
done

: >"$CAPTURE_FILE"
run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FAMILY="f4"
read_captured_args
assert_count --family 1
assert_pair --family "F4"
assert_absent --queries

: >"$CAPTURE_FILE"
env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FAMILY="F1" \
  bash "$BENCHMARK_SH" --queries 2,3
read_captured_args
assert_count --queries 1
assert_pair --queries "2,3"
assert_absent --family

if env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  bash "$BENCHMARK_SH" --family F9 >/dev/null 2>&1; then
  fail "expected --family F9 to fail closed"
fi

if run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FAMILY="INVALID" >/dev/null 2>&1; then
  fail "expected CLICKBENCH_FAMILY=INVALID to fail closed"
fi

if run_clean_wrapper "$BENCHMARK_SH" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_SERVER_BIN="${FAKE_BIN_DIR}/wyrd-server" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  CLICKBENCH_FAMILY="F1" \
  CLICKBENCH_QUERIES="0,1" >/dev/null 2>&1; then
  fail "expected CLICKBENCH_FAMILY + CLICKBENCH_QUERIES conflict to fail closed"
fi

echo "[7/7] Testing --debug + --release conflict rejection and --release selection..."
if env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  WYRD_CAPACITY_BIN="${FAKE_BIN_DIR}/capacity" \
  WYRD_CLICKBENCH_AUTO_BUILD="0" \
  bash "$BENCHMARK_SH" --debug --release >/dev/null 2>&1; then
  fail "expected --debug --release conflict to fail closed"
fi

make_fake_capacity "${FAKE_REPO}/target/profiling/release/capacity" "release"
make_fake_server "${FAKE_REPO}/target/profiling/release/wyrd-server"
: >"$CAPTURE_FILE"
: >"$MISE_FILE"
: >"$BIN_USED_FILE"
: >"$ENV_FILE"
env -i \
  PATH="${FAKE_BIN_DIR}:${PATH}" \
  HOME="${TMP_ROOT}/home" \
  TMPDIR="${TMP_ROOT}" \
  DATABASE_URL="postgres://unused:unused@127.0.0.1:5432/unused" \
  CLICKBENCH_DROP_CACHES="0" \
  TEST_CAPTURE_FILE="$CAPTURE_FILE" \
  TEST_ENV_FILE="$ENV_FILE" \
  TEST_MISE_FILE="$MISE_FILE" \
  TEST_BIN_USED_FILE="$BIN_USED_FILE" \
  WYRD_CLICKBENCH_AUTO_BUILD="1" \
  CLICKBENCH_FILES="1" \
  bash "${FAKE_REPO}/benchmarks/clickbench/benchmark.sh" --release
[[ "$(cat "$BIN_USED_FILE")" == "release" ]] || { echo "FAIL: expected release binary, got $(cat "$BIN_USED_FILE")" >&2; exit 1; }
[[ "$(cat "$MISE_FILE")" == "run bench:build:release" ]] || { echo "FAIL: expected 'run bench:build:release', got $(cat "$MISE_FILE")" >&2; exit 1; }

echo "PASS: all ClickBench wrapper argument and binary-selection checks succeeded"
