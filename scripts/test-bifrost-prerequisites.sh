#!/usr/bin/env bash
# Regression test for scripts/run-bifrost-tests.sh status propagation and S06
# preparation ordering: exercises the actual outer `test:bifrost` and
# `test:bifrost:rust` task wiring copied verbatim from `mise.toml` against a
# controlled PostgreSQL lifecycle boundary so failed preparation never starts
# PostgreSQL and successful preparation reaches PostgreSQL with
# `WYRD_BIFROST_PREPARED=1`.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
runner="$repo_root/scripts/run-bifrost-tests.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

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

prereqs=(build:server py:setup ts:install ts:build:dev ts:build:testing)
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
      WYRD_BIFROST_PREPARED="${TEST_PREPARED:-0}" \
      PATH="$work/bin:$PATH" bash "$runner" "${runner_args[@]}" >"$work/$name.out" 2>&1 || status=$?
  else
    FAKE_MISE_LOG="$log" FAKE_MISE_FAIL_TASK="$fail_task" FAKE_MISE_FAIL_CODE="$fail_code" \
      WYRD_BIFROST_PREPARED="${TEST_PREPARED:-0}" \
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

run_case_with_args prepare-only-succeed "" 0 0 --prepare-only -- "${prereqs[@]}"
run_case_with_args prepare-only-fails py:setup 23 23 --prepare-only -- build:server py:setup
run_case_with_args lanes-only-succeed "" 0 0 --lanes-only -- "${lanes[@]}"
TEST_PREPARED=1 run_case_with_args env-prepared-skips-prereqs "" 0 0 -- "${lanes[@]}"

rust_only_all=(
  build:server
  test:bifrost:unit:rust:inner
  test:bifrost:integration:oracle:inner
  test:bifrost:integration:sql:inner
  test:bifrost:integration:server:inner
  test:bifrost:journey:inner
)
run_case_with_args rust-only-succeed "" 0 0 --rust-only -- "${rust_only_all[@]}"
run_case_with_args rust-only-prepare-only "" 0 0 --rust-only --prepare-only -- build:server
run_case_with_args rust-only-prereq-fails build:server 19 19 --rust-only -- build:server
run_case_with_args rust-only-lane-fails test:bifrost:integration:oracle:inner 7 1 --rust-only -- "${rust_only_all[@]}"
run_case_with_args unknown-flag "" 0 2 --bogus --

# Exercise the REAL `mise` orchestration of `test:bifrost` and `test:bifrost:rust`
# copied verbatim from `mise.toml` against a controlled `with-test-postgres.sh`
# boundary. Stub ONLY the leaf build/test tasks and the Postgres wrapper so a
# broken `depends` or no-op preparation command immediately fails this test.
real_mise="$(command -v mise)"
orch_repo="$work/orch-repo"
mkdir -p "$orch_repo/scripts/postgres"
cp "$runner" "$orch_repo/scripts/run-bifrost-tests.sh"
chmod +x "$orch_repo/scripts/run-bifrost-tests.sh"

cat >"$orch_repo/scripts/postgres/with-test-postgres.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'pg-start prepared=%s\n' "${WYRD_BIFROST_PREPARED:-0}" >>"$ORCH_EVENT_LOG"
shift # --
exec "$@"
EOF
chmod +x "$orch_repo/scripts/postgres/with-test-postgres.sh"

python3 - "$repo_root/mise.toml" "$orch_repo/mise.toml" <<'PY'
import json, sys, tomllib

src = tomllib.loads(open(sys.argv[1], encoding="utf-8").read())
tasks = src["tasks"]
copied = [
    "prepare:bifrost",
    "prepare:bifrost:rust",
    "test:bifrost",
    "test:bifrost:inner",
    "test:bifrost:rust",
    "test:bifrost:rust:inner",
]
leaf_tasks = [
    "build:server",
    "py:setup",
    "ts:install",
    "ts:build:dev",
    "ts:build:testing",
    "db:migrate:all:inner",
    "test:bifrost:unit:rust:inner",
    "test:bifrost:unit:typescript:inner",
    "test:bifrost:integration:oracle:inner",
    "test:bifrost:integration:sql:inner",
    "test:bifrost:integration:server:inner",
    "test:bifrost:journey:inner",
    "test:bifrost:journey:python:inner",
    "test:bifrost:journey:typescript:inner",
]

def toml_val(v):
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, list):
        return "[" + ", ".join(toml_val(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join(f"{k} = {toml_val(val)}" for k, val in v.items()) + " }"
    raise TypeError(type(v))

lines = ["[settings]", "jobs = 1", ""]
for name in copied:
    t = tasks[name]
    lines.append(f'[tasks."{name}"]')
    for key in ("depends", "env", "run"):
        if key in t:
            lines.append(f"{key} = {toml_val(t[key])}")
    lines.append("")

for name in leaf_tasks:
    lines.append(f'[tasks."{name}"]')
    cmd = (
        f'printf "task:{name}\\n" >> "$ORCH_EVENT_LOG"; '
        f'if [ "${{ORCH_FAIL_TASK:-}}" = "{name}" ]; then exit "${{ORCH_FAIL_CODE:-1}}"; fi'
    )
    lines.append(f"run = {toml_val(cmd)}")
    lines.append("")

open(sys.argv[2], "w", encoding="utf-8").write("\n".join(lines))
PY

run_orch_case() {
  local name="$1" task="$2" fail_task="$3" fail_code="$4" want_status="$5"
  shift 5
  local log="$work/$name.events" status=0
  : >"$log"
  (
    cd "$orch_repo"
    ORCH_EVENT_LOG="$log" ORCH_FAIL_TASK="$fail_task" ORCH_FAIL_CODE="$fail_code" \
      "$real_mise" trust --yes "$orch_repo/mise.toml" >/dev/null 2>&1 || true
    ORCH_EVENT_LOG="$log" ORCH_FAIL_TASK="$fail_task" ORCH_FAIL_CODE="$fail_code" \
      "$real_mise" run "$task" >"$work/$name.out" 2>&1
  ) || status=$?
  local want got
  want="$(printf '%s\n' "$@")"
  got="$(cat "$log")"
  if [[ "$status" -ne "$want_status" || "$got" != "$want" ]]; then
    printf 'FAIL %s: exit %d (want %d)\n  events:\n%s\n  expected:\n%s\n  output:\n%s\n' \
      "$name" "$status" "$want_status" "$got" "$want" "$(cat "$work/$name.out")" >&2
    failures=$((failures + 1))
  else
    printf 'ok   %s (exit %d, %d events)\n' "$name" "$status" "$#"
  fi
}

run_orch_case outer-bifrost-fail-never-starts-pg test:bifrost py:setup 23 23 \
  task:build:server \
  task:py:setup

run_orch_case outer-bifrost-rust-fail-never-starts-pg test:bifrost:rust build:server 19 19 \
  task:build:server

run_orch_case outer-bifrost-succeed-prepares-before-pg test:bifrost "" 0 0 \
  task:build:server \
  task:py:setup \
  task:ts:install \
  task:ts:build:dev \
  task:ts:build:testing \
  "pg-start prepared=1" \
  task:db:migrate:all:inner \
  task:test:bifrost:unit:rust:inner \
  task:test:bifrost:unit:typescript:inner \
  task:test:bifrost:integration:oracle:inner \
  task:test:bifrost:integration:sql:inner \
  task:test:bifrost:integration:server:inner \
  task:test:bifrost:journey:inner \
  task:test:bifrost:journey:python:inner \
  task:test:bifrost:journey:typescript:inner

run_orch_case outer-bifrost-rust-succeed-prepares-before-pg test:bifrost:rust "" 0 0 \
  task:build:server \
  "pg-start prepared=1" \
  task:db:migrate:all:inner \
  task:test:bifrost:unit:rust:inner \
  task:test:bifrost:integration:oracle:inner \
  task:test:bifrost:integration:sql:inner \
  task:test:bifrost:integration:server:inner \
  task:test:bifrost:journey:inner

if [[ "$failures" -gt 0 ]]; then
  printf '%d bifrost prerequisite case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all bifrost prerequisite cases passed\n'
