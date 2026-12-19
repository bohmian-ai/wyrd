#!/usr/bin/env bash
# Regression test for scripts/run-bifrost-kernel-test.sh against a controlled
# `cargo` on PATH: validates missing/invalid arguments, build failure, empty test
# selection (fail-closed), test execution failure, optional flags forwarding,
# and separate compile vs execution timing output.
set -euo pipefail

runner="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/run-bifrost-kernel-test.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM

mkdir "$work/bin"
cat >"$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$FAKE_CARGO_LOG"
case "${1:-}:${2:-}" in
  metadata:*)
    printf '{"packages":[]}\n'
    ;;
  nextest:list)
    if [[ "${FAKE_BUILD_FAIL:-0}" == "1" ]]; then
      exit 101
    fi
    printf '{"rust-build-meta":{},"rust-binaries":{}}\n'
    ;;
  nextest:run)
    has_no_tests=0
    has_cargo_meta=0
    has_bin_meta=0
    for arg in "$@"; do
      [[ "$arg" == "--no-tests=fail" ]] && has_no_tests=1
      [[ "$arg" == "--cargo-metadata" ]] && has_cargo_meta=1
      [[ "$arg" == "--binaries-metadata" ]] && has_bin_meta=1
      if [[ "$arg" == "--locked" ]]; then
        printf 'REFUSED: --locked cannot be combined with --binaries-metadata\n' >&2
        exit 96
      fi
    done
    if [[ "$has_no_tests" -ne 1 || "$has_cargo_meta" -ne 1 || "$has_bin_meta" -ne 1 ]]; then
      printf 'missing required reuse or fail-on-empty flags\n' >&2
      exit 99
    fi
    exit "${FAKE_RUN_EXIT:-0}"
    ;;
  *)
    printf 'unexpected cargo invocation: %s\n' "$*" >&2
    exit 98
    ;;
esac
EOF
chmod +x "$work/bin/cargo"

failures=0

check_case() {
  local name="$1" want_exit="$2" build_fail="$3" run_exit="$4" want_substr="$5"
  shift 5
  local log="$work/$name.log" out="$work/$name.out" status=0
  : >"$log"
  if [[ $# -gt 0 ]]; then
    FAKE_CARGO_LOG="$log" FAKE_BUILD_FAIL="$build_fail" FAKE_RUN_EXIT="$run_exit" \
      PATH="$work/bin:$PATH" bash "$runner" "$@" >"$out" 2>&1 || status=$?
  else
    FAKE_CARGO_LOG="$log" FAKE_BUILD_FAIL="$build_fail" FAKE_RUN_EXIT="$run_exit" \
      PATH="$work/bin:$PATH" bash "$runner" >"$out" 2>&1 || status=$?
  fi
  if [[ "$status" -ne "$want_exit" ]]; then
    printf 'FAIL %s: exit %d (want %d)\n' "$name" "$status" "$want_exit" >&2
    cat "$out" >&2
    failures=$((failures + 1))
    return
  fi
  if [[ -n "$want_substr" ]] && ! grep -q -- "$want_substr" "$out"; then
    printf 'FAIL %s: missing expected output %q\n' "$name" "$want_substr" >&2
    cat "$out" >&2
    failures=$((failures + 1))
    return
  fi
  printf 'ok   %s (exit %d)\n' "$name" "$status"
}

check_case missing-args 2 0 0 "usage:"
check_case missing-test 2 0 0 "usage:" bifrost-execution
check_case unknown-flag 2 0 0 "unknown argument" bifrost-execution mod::test --bogus
check_case missing-features-val 2 0 0 "--features requires" bifrost-execution mod::test --features
check_case build-fails 1 1 0 "compile=" bifrost-execution mod::test
check_case empty-selection-fails 4 0 4 "exec=" bifrost-execution mod::nonexistent
check_case test-fails 100 0 100 "status=100" bifrost-execution mod::failing
check_case success-reports-split-timing 0 0 0 "compile=" bifrost-execution mod::passing --features test-support --cargo-profile release-fast

if ! grep -q "exec=" "$work/success-reports-split-timing.out"; then
  printf 'FAIL success-reports-split-timing: missing exec= timing\n' >&2
  failures=$((failures + 1))
fi
if ! grep -q -- "--features test-support" "$work/success-reports-split-timing.log"; then
  printf 'FAIL success-reports-split-timing: missing --features forwarding\n' >&2
  failures=$((failures + 1))
fi
if ! grep -q -- "--cargo-profile release-fast" "$work/success-reports-split-timing.log"; then
  printf 'FAIL success-reports-split-timing: missing --cargo-profile forwarding\n' >&2
  failures=$((failures + 1))
fi
if ! grep -q -- "-E test(=mod::passing)" "$work/success-reports-split-timing.log"; then
  printf 'FAIL success-reports-split-timing: missing exact test selector\n' >&2
  failures=$((failures + 1))
fi
if [[ -s "$work/build-fails.log" ]] && grep -q "nextest run" "$work/build-fails.log"; then
  printf 'FAIL build-fails: must not execute nextest run after build failure\n' >&2
  failures=$((failures + 1))
fi

if [[ "$failures" -gt 0 ]]; then
  printf '%d kernel runner case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all kernel runner cases passed\n'
