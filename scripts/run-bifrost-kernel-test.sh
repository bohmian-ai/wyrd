#!/usr/bin/env bash
# Run one exact unit test in its owning Bifrost library, failing closed on
# missing arguments or empty test selection, and reporting compilation time
# separately from test execution time.
#
# Usage:
#   scripts/run-bifrost-kernel-test.sh <package> <exact_test> [--features <csv>] [--cargo-profile <profile>]
set -euo pipefail

usage() {
  printf 'usage: %s <package> <exact_test> [--features <csv>] [--cargo-profile <profile>]\n' \
    "$(basename "${BASH_SOURCE[0]}")" >&2
}

if [[ $# -lt 2 ]]; then
  usage
  exit 2
fi

package="$1"
exact_test="$2"
shift 2

if [[ -z "$package" || -z "$exact_test" || "$package" == -* || "$exact_test" == -* ]]; then
  printf 'test:bifrost:kernel: package and exact_test must be non-empty positional arguments\n' >&2
  usage
  exit 2
fi

features=""
cargo_profile=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --features)
      if [[ $# -lt 2 || -z "$2" ]]; then
        printf 'test:bifrost:kernel: --features requires a non-empty value\n' >&2
        exit 2
      fi
      features="$2"
      shift 2
      ;;
    --cargo-profile)
      if [[ $# -lt 2 || -z "$2" ]]; then
        printf 'test:bifrost:kernel: --cargo-profile requires a non-empty value\n' >&2
        exit 2
      fi
      cargo_profile="$2"
      shift 2
      ;;
    *)
      printf 'test:bifrost:kernel: unknown argument: %s\n' "$1" >&2
      usage
      exit 2
      ;;
  esac
done

now_ms() {
  python3 -c 'import time; print(time.monotonic_ns() // 1_000_000)'
}

fmt_duration() {
  local ms="$1"
  printf '%d.%03ds (%dms)' "$((ms / 1000))" "$((ms % 1000))" "$ms"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM
cargo_meta="$tmp/cargo-metadata.json"
bin_meta="$tmp/binaries-metadata.json"

list_args=(nextest list --locked -p "$package" --lib --list-type binaries-only --message-format json)
if [[ -n "$cargo_profile" ]]; then
  list_args+=(--cargo-profile "$cargo_profile")
fi
if [[ -n "$features" ]]; then
  list_args+=(--features "$features")
fi

t_start="$(now_ms)"
cargo metadata --format-version 1 --locked --no-deps >"$cargo_meta"
if ! cargo "${list_args[@]}" >"$bin_meta"; then
  t_fail="$(now_ms)"
  printf 'test:bifrost:kernel: build failed for package=%s compile=%s\n' \
    "$package" "$(fmt_duration "$((t_fail - t_start))")" >&2
  exit 1
fi
t_compiled="$(now_ms)"
compile_ms=$((t_compiled - t_start))

exec_status=0
cargo nextest run \
  --cargo-metadata "$cargo_meta" \
  --binaries-metadata "$bin_meta" \
  --no-tests=fail \
  -E "test(=$exact_test)" || exec_status=$?
t_done="$(now_ms)"
exec_ms=$((t_done - t_compiled))
total_ms=$((t_done - t_start))

printf 'test:bifrost:kernel: package=%s test=%s compile=%s exec=%s total=%s status=%d\n' \
  "$package" "$exact_test" \
  "$(fmt_duration "$compile_ms")" \
  "$(fmt_duration "$exec_ms")" \
  "$(fmt_duration "$total_ms")" \
  "$exec_status"

exit "$exec_status"
