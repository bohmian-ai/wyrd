#!/usr/bin/env bash
# Regression test for scripts/run-bifrost-tests.sh status propagation: a failed
# prerequisite stops the runner with that prerequisite's exit status, and a
# failed lane never stops later lanes but fails the aggregate.
set -euo pipefail

runner="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/run-bifrost-tests.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

# A controlled `mise` that records each task it is asked to run and fails the
# task named by FAKE_MISE_FAIL_TASK with FAKE_MISE_FAIL_CODE.
mkdir "$work/bin"
cat >"$work/bin/mise" <<'EOF'
#!/usr/bin/env bash
task="${!#}"
printf '%s\n' "$task" >>"$FAKE_MISE_LOG"
if [[ "$task" == "${FAKE_MISE_FAIL_TASK:-}" ]]; then
  exit "$FAKE_MISE_FAIL_CODE"
fi
EOF
chmod +x "$work/bin/mise"

prereqs=(build:server py:setup ts:install ts:build ts:build:testing)
lanes=(
  test:bifrost:unit:rust:inner
  test:bifrost:unit:typescript:inner
  test:bifrost:integration:oracle:inner
  test:bifrost:integration:sql:inner
  test:bifrost:integration:server:inner
  test:bifrost:journey:inner
  test:bifrost:journey:python:inner
  test:bifrost:journey:typescript:inner
)
all=("${prereqs[@]}" "${lanes[@]}")

failures=0

# run_case NAME FAIL_TASK FAIL_CODE EXPECTED_STATUS [-- ARGS...] EXPECTED_TASK...
run_case_with_args() {
  local name="$1" fail_task="$2" fail_code="$3" want_status="$4"
  shift 4
  local -a runner_args=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    runner_args+=("$1")
    shift
  done
  if [[ $# -gt 0 && "$1" == "--" ]]; then
    shift
  fi
  local log="$work/$name.log" status=0
  : >"$log"
  if [[ ${#runner_args[@]} -gt 0 ]]; then
    FAKE_MISE_LOG="$log" FAKE_MISE_FAIL_TASK="$fail_task" FAKE_MISE_FAIL_CODE="$fail_code" \
      PATH="$work/bin:$PATH" bash "$runner" "${runner_args[@]}" >"$work/$name.out" 2>&1 || status=$?
  else
    FAKE_MISE_LOG="$log" FAKE_MISE_FAIL_TASK="$fail_task" FAKE_MISE_FAIL_CODE="$fail_code" \
      PATH="$work/bin:$PATH" bash "$runner" >"$work/$name.out" 2>&1 || status=$?
  fi
  local want got
  want="$(printf '%s\n' "$@")"
  got="$(cat "$log")"
  if [[ "$#" -eq 0 ]]; then
    want=""
  fi
  if [[ "$status" -ne "$want_status" || "$got" != "$want" ]]; then
    printf 'FAIL %s: exit %d (want %d)\n  launched: %s\n  expected: %s\n' \
      "$name" "$status" "$want_status" "$(echo $got)" "$(echo $want)" >&2
    failures=$((failures + 1))
  else
    printf 'ok   %s (exit %d, %d tasks)\n' "$name" "$status" "$#"
  fi
}

run_case() {
  local name="$1" fail_task="$2" fail_code="$3" want_status="$4"
  shift 4
  run_case_with_args "$name" "$fail_task" "$fail_code" "$want_status" -- "$@"
}

codes=(17 23 29 31 37)
for i in "${!prereqs[@]}"; do
  run_case "prereq-${prereqs[$i]//:/-}" "${prereqs[$i]}" "${codes[$i]}" "${codes[$i]}" \
    "${prereqs[@]:0:$((i + 1))}"
done
run_case all-succeed "" 0 0 "${all[@]}"
run_case lane-fails test:bifrost:journey:inner 5 1 "${all[@]}"

rust_only_all=(
  build:server
  test:bifrost:unit:rust:inner
  test:bifrost:integration:oracle:inner
  test:bifrost:integration:sql:inner
  test:bifrost:integration:server:inner
  test:bifrost:journey:inner
)
run_case_with_args rust-only-succeed "" 0 0 --rust-only -- "${rust_only_all[@]}"
run_case_with_args rust-only-prereq-fails build:server 19 19 --rust-only -- build:server
run_case_with_args rust-only-lane-fails test:bifrost:integration:oracle:inner 7 1 --rust-only -- "${rust_only_all[@]}"
run_case_with_args unknown-flag "" 0 2 --bogus --

if [[ "$failures" -gt 0 ]]; then
  printf '%d bifrost prerequisite case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all bifrost prerequisite cases passed\n'
