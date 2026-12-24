#!/usr/bin/env bash
# Regression test for scripts/run-family-tests.sh. The real workspace metadata
# decides each family's packages; only `cargo nextest` is replaced, by a stub
# that records its arguments one per line, so nothing is built or tested and a
# wrongly joined argument is visible.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

mkdir "$work/bin"
cat >"$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
if [[ "$1" == nextest ]]; then
  printf '%s\n' "$@" >"$FAKE_CARGO_LOG"
else
  exec "$REAL_CARGO" "$@"
fi
EOF
chmod +x "$work/bin/cargo"
REAL_CARGO="$(command -v cargo)"
export REAL_CARGO FAKE_CARGO_LOG="$work/nextest.log"

failures=0

# run_family <family> <packages>: leaves the exit status in $status and the
# recorded nextest arguments, if any, in $args.
run_family() {
  rm -f "$FAKE_CARGO_LOG"
  status=0
  WYRD_TEST_PACKAGES="$2" PATH="$work/bin:$PATH" \
    bash scripts/run-family-tests.sh "$1" >"$work/out" 2>&1 || status=$?
  args=""
  if [[ -f "$FAKE_CARGO_LOG" ]]; then args="$(cat "$FAKE_CARGO_LOG")"; fi
}

# check <name> <condition status>
check() {
  if [[ "$2" -eq 0 ]]; then
    printf 'ok   %s\n' "$1"
  else
    printf 'FAIL %s: exit %d, nextest args: %s\n' "$1" "$status" "$args" >&2
    cat "$work/out" >&2
    failures=$((failures + 1))
  fi
}

# expect_args <name> <family> <packages> <nextest argument>...
expect_args() {
  local name="$1" family="$2" packages="$3" want result=0
  shift 3
  want="$(printf '%s\n' "$@")"
  run_family "$family" "$packages"
  [[ "$status" -eq 0 && "$args" == "$want" ]] || result=1
  check "$name" "$result"
}

run_family vala ''
result=0
[[ "$status" -eq 0 && "$args" == *$'\n-p\nbifrost-oracle\n'* && "$args" == *$'\n-p\nvala-sql\n'* &&
  "$args" == *$'\n--features\nbifrost-oracle/test-support' ]] || result=1
check 'full vala runs the Oracle integration target' "$result"

expect_args 'scoped vala with Oracle enables its target and adds no package' \
  vala 'wyrd-server bifrost-oracle' \
  nextest run --locked -p bifrost-oracle --features bifrost-oracle/test-support
expect_args 'scoped vala without Oracle stays unchanged' \
  vala 'vala-sql wyrd-server' nextest run --locked -p vala-sql

# A mixed change selects Oracle alongside another family's members.
for member in wyrd:wyrd-spec skald:wyrd-skald-runtime shared:wyrd-client; do
  family="${member%%:*}"
  package="${member#*:}"
  run_family "$family" ''
  result=0
  [[ "$status" -eq 0 && "$args" == *$'\n-p\n'"$package"* && "$args" != *bifrost-oracle* &&
    "$args" != *--features* ]] || result=1
  check "full $family never selects Oracle" "$result"
  expect_args "scoped $family ignores a selected Oracle" \
    "$family" "$package bifrost-oracle" nextest run --locked -p "$package"
done

run_family vala 'wyrd-server'
result=0
[[ "$status" -ne 0 && -z "$args" ]] || result=1
check 'a selection with no vala package fails before nextest' "$result"

if ((failures > 0)); then
  printf '%d family runner case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all family runner cases passed\n'
