#!/usr/bin/env bash
# Regression test for scripts/run-bifrost-cost-contracts.sh against a controlled
# `cargo` on PATH: verifies separate package builds (never unified), profile
# forwarding, independent validation of all 23 mandatory selectors, and
# fail-closed behavior for empty selectors, failed discovery, malformed JSON,
# build failures, failing tests, and invalid CLI flags.
set -euo pipefail

runner="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/run-bifrost-cost-contracts.sh"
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
    is_bins_only=0
    pkg=""
    expr=""
    prev=""
    for arg in "$@"; do
      if [[ "$prev" == "-p" ]]; then
        if [[ -n "$pkg" ]]; then
          printf 'REFUSED: combined multiple -p packages (%s and %s)\n' "$pkg" "$arg" >&2
          exit 97
        fi
        pkg="$arg"
      elif [[ "$prev" == "-E" ]]; then
        expr="$arg"
      fi
      [[ "$arg" == "--list-type" ]] && :
      [[ "$prev" == "--list-type" && "$arg" == "binaries-only" ]] && is_bins_only=1
      prev="$arg"
    done
    if (( is_bins_only )); then
      if [[ -n "${FAKE_BUILD_FAIL_PKG:-}" && "$pkg" == "$FAKE_BUILD_FAIL_PKG" ]]; then
        exit 101
      fi
      printf '{"rust-build-meta":{},"rust-binaries":{"%s":{"binary-id":"%s"}}}\n' "$pkg" "$pkg"
      exit 0
    fi
    for arg in "$@"; do
      if [[ "$arg" == "--locked" ]]; then
        printf 'REFUSED: --locked cannot be combined with --binaries-metadata\n' >&2
        exit 96
      fi
    done
    if [[ -n "${FAKE_DISCOVERY_FAIL_EXPR:-}" && "$expr" == "$FAKE_DISCOVERY_FAIL_EXPR" ]]; then
      printf 'simulated discovery failure for %s\n' "$expr" >&2
      exit 77
    fi
    if [[ -n "${FAKE_BAD_JSON_EXPR:-}" && "$expr" == "$FAKE_BAD_JSON_EXPR" ]]; then
      printf '{not-json\n'
      exit 0
    fi
    if [[ -n "${FAKE_EMPTY_EXPR:-}" && "$expr" == "$FAKE_EMPTY_EXPR" ]]; then
      printf '{"test-count":1,"rust-suites":{"suite":{"status":"listed","testcases":{"other":{"ignored":false,"filter-match":{"status":"mismatch"}}}}}}\n'
      exit 0
    fi
    if [[ -n "${FAKE_IGNORED_ONLY_EXPR:-}" && "$expr" == "$FAKE_IGNORED_ONLY_EXPR" ]]; then
      printf '{"test-count":1,"rust-suites":{"suite":{"status":"listed","testcases":{"ignored_case":{"ignored":true,"filter-match":{"status":"matches"}}}}}}\n'
      exit 0
    fi
    printf '{"test-count":1,"rust-suites":{"suite":{"status":"listed","testcases":{"matched_case":{"ignored":false,"filter-match":{"status":"matches"}}}}}}\n'
    ;;
  nextest:run)
    prev=""
    bin_meta=""
    for arg in "$@"; do
      if [[ "$arg" == "--locked" ]]; then
        printf 'REFUSED: --locked cannot be combined with --binaries-metadata\n' >&2
        exit 96
      fi
      if [[ "$prev" == "--binaries-metadata" ]]; then
        bin_meta="$arg"
      fi
      prev="$arg"
    done
    if [[ -n "${FAKE_RUN_FAIL_MATCH:-}" && "$bin_meta" == *"$FAKE_RUN_FAIL_MATCH"* ]]; then
      exit 100
    fi
    exit 0
    ;;
  *)
    printf 'unexpected cargo invocation: %s\n' "$*" >&2
    exit 98
    ;;
esac
EOF
chmod +x "$work/bin/cargo"

failures=0

run_case() {
  local name="$1" want_exit="$2"
  shift 2
  local log="$work/$name.log" out="$work/$name.out" status=0
  : >"$log"
  if [[ $# -gt 0 ]]; then
    env FAKE_CARGO_LOG="$log" PATH="$work/bin:$PATH" bash "$runner" "$@" >"$out" 2>&1 || status=$?
  else
    env FAKE_CARGO_LOG="$log" PATH="$work/bin:$PATH" bash "$runner" >"$out" 2>&1 || status=$?
  fi
  if [[ "$status" -ne "$want_exit" ]]; then
    printf 'FAIL %s: exit %d (want %d)\n' "$name" "$status" "$want_exit" >&2
    cat "$out" >&2
    failures=$((failures + 1))
    return
  fi
  printf 'ok   %s (exit %d)\n' "$name" "$status"
}

run_case missing-profile 2
run_case invalid-profile 2 --profile debug

run_case success-release-fast 0 --profile release-fast
builds="$(grep -c -- '--list-type binaries-only' "$work/success-release-fast.log")"
discoveries="$(grep -c -- '--binaries-metadata' "$work/success-release-fast.log")"
runs="$(grep -c -- '^nextest run ' "$work/success-release-fast.log")"
# discoveries includes both 23 list calls and 2 run calls = 25
list_calls="$(grep '^nextest list ' "$work/success-release-fast.log" | grep -c -- '--binaries-metadata')"
profile_builds="$(grep -c -- '--cargo-profile release-fast' "$work/success-release-fast.log")"
if [[ "$builds" -ne 2 || "$list_calls" -ne 23 || "$runs" -ne 2 || "$profile_builds" -ne 2 ]]; then
  printf 'FAIL success-release-fast counts: builds=%s list_calls=%s runs=%s profile_builds=%s (want 2,23,2,2)\n' \
    "$builds" "$list_calls" "$runs" "$profile_builds" >&2
  failures=$((failures + 1))
fi

run_case success-release 0 --profile release
release_builds="$(grep -c -- '--cargo-profile release -p ' "$work/success-release.log")"
if [[ "$release_builds" -ne 2 ]]; then
  printf 'FAIL success-release: expected 2 builds with --cargo-profile release, got %s\n' "$release_builds" >&2
  failures=$((failures + 1))
fi

exec_sel='test(=vortex_scan::tests::compressed_restart_resolution_physical_work_budget)'
owner_sel='test(=engine::owner::retirement_tests::partition_merge_folds_source_runs_without_destination_slabs)'
t1_sel='test(=engine::t1::retirement_tests::record_ingest_cancellation_polls_only_at_block_boundaries)'
storage_sel='test(=storage::range_cache::tests::segment_cache_adoption_copy_budget)'

FAKE_EMPTY_EXPR="$exec_sel" run_case empty-exec-selector 1 --profile release-fast
if grep -q 'bifrost-execution.binaries.json' "$work/empty-exec-selector.log" && grep '^nextest run ' "$work/empty-exec-selector.log" | grep -q 'bifrost-execution'; then
  printf 'FAIL empty-exec-selector: executed bifrost-execution tests after empty selector\n' >&2
  failures=$((failures + 1))
fi

FAKE_EMPTY_EXPR="$owner_sel" run_case empty-owner-retirement-selector 1 --profile release-fast
FAKE_IGNORED_ONLY_EXPR="$owner_sel" run_case ignored-owner-retirement-selector 1 --profile release-fast
FAKE_EMPTY_EXPR="$t1_sel" run_case empty-t1-retirement-selector 1 --profile release-fast
FAKE_IGNORED_ONLY_EXPR="$t1_sel" run_case ignored-t1-retirement-selector 1 --profile release-fast

FAKE_EMPTY_EXPR="$storage_sel" run_case empty-storage-selector 1 --profile release-fast
if grep '^nextest run ' "$work/empty-storage-selector.log" | grep -q 'bifrost-storage'; then
  printf 'FAIL empty-storage-selector: executed bifrost-storage tests after empty selector\n' >&2
  failures=$((failures + 1))
fi

FAKE_IGNORED_ONLY_EXPR="$exec_sel" run_case ignored-only-selector 1 --profile release-fast
FAKE_DISCOVERY_FAIL_EXPR="$exec_sel" run_case failed-discovery 1 --profile release-fast
if grep '^nextest run ' "$work/failed-discovery.log" | grep -q 'bifrost-execution'; then
  printf 'FAIL failed-discovery: executed bifrost-execution tests after discovery failure\n' >&2
  failures=$((failures + 1))
fi

FAKE_BAD_JSON_EXPR="$storage_sel" run_case malformed-json 1 --profile release-fast
FAKE_BUILD_FAIL_PKG="bifrost-execution" run_case build-fail 1 --profile release-fast
if grep '^nextest run ' "$work/build-fail.log" | grep -q 'bifrost-execution'; then
  printf 'FAIL build-fail: executed tests after build failure\n' >&2
  failures=$((failures + 1))
fi

FAKE_RUN_FAIL_MATCH="bifrost-execution" run_case failing-test-exec 1 --profile release-fast
FAKE_RUN_FAIL_MATCH="bifrost-storage" run_case failing-test-storage 1 --profile release-fast

if [[ "$failures" -gt 0 ]]; then
  printf '%d cost-contracts runner case(s) failed\n' "$failures" >&2
  exit 1
fi
printf 'all cost-contracts runner cases passed\n'
