#!/usr/bin/env bash
# Build and run all mandatory Bifrost executable cost contracts in their owning
# packages (`bifrost-execution` and `bifrost-storage`) separately so Cargo never
# unifies `test-support` into `bifrost-storage`.
#
# For each package:
#   1. Compile the package's lib test binary once and capture nextest metadata.
#   2. Validate every mandatory selector independently against that metadata
#      (fail closed on discovery errors or empty selection).
#   3. Execute the validated union once, reusing the compiled binary metadata.
#
# Usage:
#   scripts/run-bifrost-cost-contracts.sh --profile <release|release-fast>
set -euo pipefail

profile=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      if [[ $# -lt 2 || -z "$2" ]]; then
        printf 'cost-contracts: --profile requires a non-empty value\n' >&2
        exit 2
      fi
      profile="$2"
      shift 2
      ;;
    *)
      printf 'cost-contracts: unknown argument: %s\n' "$1" >&2
      printf 'usage: %s --profile <release|release-fast>\n' "$(basename "${BASH_SOURCE[0]}")" >&2
      exit 2
      ;;
  esac
done

case "$profile" in
  release|release-fast)
    ;;
  *)
    printf 'cost-contracts: --profile must be release or release-fast (got %q)\n' "$profile" >&2
    exit 2
    ;;
esac

# Authoritative list of all 23 mandatory cost-contract selectors
# (20 bifrost-execution + 3 bifrost-storage). Keep each selector independently
# fail-on-empty; never collapse them into a single unchecked OR filter.
execution_selectors=(
  'test(byte_governed_morsel_limit_and_dict_eval_contract)'
  'test(byte_governed_memory_depot_and_engine_ingest_contract)'
  'test(distinct_countwalk_topk_and_scalar_agg_contract)'
  'test(/fused::cost_contracts::|fused::contract_tests::/)'
  'test(/test_front_coded_direct_decode_and_scan_reuse_budget|test_native_fingerprint_collector_and_predicate_pushdown_contract/)'
  'test(/test_wave_r2_compact_fixed64_carried_hash_zero_rehash_budget|test_wave_s4_fixed_plus_str_fp128_zero_byte_eq_and_zero_arena_copy|fixed_plus_str_compact_scatter/)'
  'test(/derived_countwalk_96m_rows|dictionary_topk_100m_rows/)'
  'test(topk_immutable_sortedness_cache)'
  'test(cross_query_fp128_cache_and_budget_derived_recycler)'
  'test(=vortex_scan::tests::compressed_restart_resolution_physical_work_budget)'
  'test(=vortex_scan::tests::prepared_index_budget::prepared_index_shared_owner_budget)'
  'test(=vortex_scan::tests::front_coded_predicate_and_grouping_decode_each_dictionary_once)'
  'test(=fused::grouped_exec::tests::count_topk_renders_only_global_survivors)'
  'test(=engine::owner::retirement_tests::partition_merge_folds_source_runs_without_destination_slabs)'
  'test(=vortex_scan::tests::front_coded_consumers_materialize_only_required_dictionary_state)'
  'test(=fused::dictionary::countwalk::tests::derived_dictionary_keys_build_images_in_one_pass)'
  'test(=engine::t1::retirement_tests::record_ingest_cancellation_polls_only_at_block_boundaries)'
  'test(=fused::dictionary::countwalk::tests::grouping_reuses_resolution_scratch_on_hits_and_misses)'
  'test(=fused::distinct_exec::tests::composite_grouped_distinct_materializes_only_winners)'
  'test(=fused::distinct_exec::tests::plan_admission_and_live_parallel_morsel_scan_width_invariance)'
)

storage_selectors=(
  'test(=storage::range_cache::tests::segment_cache_adoption_copy_budget)'
  'test(=resources::memory::tests::region_depot_reuses_compatible_storage_across_key_types)'
  'test(=resources::tests::transition_metrics::memory_transitions_reuse_handles_and_preserve_accounting)'
)

now_ms() {
  python3 -c 'import time; print(time.monotonic_ns() // 1_000_000)'
}

fmt_duration() {
  local ms="$1"
  printf '%d.%03ds' "$((ms / 1000))" "$((ms % 1000))"
}

# Parse `cargo nextest list --message-format json` and print the count of
# runnable (non-ignored) matching test cases. Fails closed on invalid schema.
count_matched_runnable_tests() {
  python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception as exc:
    print(f"invalid nextest JSON: {exc}", file=sys.stderr)
    sys.exit(1)
if not isinstance(data, dict) or not isinstance(data.get("rust-suites"), dict):
    print("missing rust-suites object in nextest JSON", file=sys.stderr)
    sys.exit(1)
count = 0
for suite in data["rust-suites"].values():
    if not isinstance(suite, dict):
        print("invalid suite entry in nextest JSON", file=sys.stderr)
        sys.exit(1)
    status = suite.get("status")
    if status != "listed":
        print(f"nextest suite did not list cleanly: {status!r}", file=sys.stderr)
        sys.exit(1)
    testcases = suite.get("testcases")
    if not isinstance(testcases, dict):
        print("missing testcases object in nextest suite", file=sys.stderr)
        sys.exit(1)
    for tc in testcases.values():
        if not isinstance(tc, dict):
            print("invalid testcase entry in nextest suite", file=sys.stderr)
            sys.exit(1)
        fm = tc.get("filter-match")
        if isinstance(fm, dict) and fm.get("status") == "matches" and not tc.get("ignored", False):
            count += 1
print(count)
'
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM
cargo_meta="$tmp/cargo-metadata.json"

t_meta_start="$(now_ms)"
if ! cargo metadata --format-version 1 --locked --no-deps >"$cargo_meta"; then
  printf 'cost-contracts: cargo metadata failed\n' >&2
  exit 1
fi
t_meta_done="$(now_ms)"
printf 'cost-contracts: profile=%s metadata=%s\n' "$profile" "$(fmt_duration "$((t_meta_done - t_meta_start))")"

run_package() {
  local pkg="$1"
  shift
  local -a selectors=("$@")
  local bin_meta="$tmp/${pkg}.binaries.json"
  local list_json="$tmp/${pkg}.list.json"

  printf '\n=== cost-contracts: %s (profile=%s, selectors=%d) ===\n' "$pkg" "$profile" "${#selectors[@]}"

  local t0 t1 t2 t3
  t0="$(now_ms)"
  if ! cargo nextest list --locked \
    --cargo-profile "$profile" \
    -p "$pkg" \
    --lib \
    --list-type binaries-only \
    --message-format json >"$bin_meta"; then
    printf 'cost-contracts: build failed for %s (profile=%s)\n' "$pkg" "$profile" >&2
    return 1
  fi
  t1="$(now_ms)"

  local union_expr=""
  local selector matched
  for selector in "${selectors[@]}"; do
    if ! cargo nextest list \
      --cargo-metadata "$cargo_meta" \
      --binaries-metadata "$bin_meta" \
      --message-format json \
      -E "$selector" >"$list_json"; then
      printf 'cost-contracts: discovery failed for %s selector: %s\n' "$pkg" "$selector" >&2
      return 1
    fi
    if ! matched="$(count_matched_runnable_tests <"$list_json")"; then
      printf 'cost-contracts: malformed discovery output for %s selector: %s\n' "$pkg" "$selector" >&2
      return 1
    fi
    if [[ ! "$matched" =~ ^[0-9]+$ ]] || (( matched == 0 )); then
      printf 'cost-contracts: empty selection for mandatory %s selector: %s\n' "$pkg" "$selector" >&2
      return 1
    fi
    printf 'ok   %s (%d test(s)): %s\n' "$pkg" "$matched" "$selector"
    if [[ -z "$union_expr" ]]; then
      union_expr="(${selector})"
    else
      union_expr="${union_expr} | (${selector})"
    fi
  done
  t2="$(now_ms)"

  local exec_status=0
  cargo nextest run \
    --cargo-metadata "$cargo_meta" \
    --binaries-metadata "$bin_meta" \
    --no-tests=fail \
    -E "$union_expr" || exec_status=$?
  t3="$(now_ms)"

  printf 'cost-contracts: %s summary: compile=%s validate=%s exec=%s status=%d\n' \
    "$pkg" \
    "$(fmt_duration "$((t1 - t0))")" \
    "$(fmt_duration "$((t2 - t1))")" \
    "$(fmt_duration "$((t3 - t2))")" \
    "$exec_status"

  return "$exec_status"
}

overall_status=0
if ! run_package bifrost-execution "${execution_selectors[@]}"; then
  overall_status=1
fi
if ! run_package bifrost-storage "${storage_selectors[@]}"; then
  overall_status=1
fi

exit "$overall_status"
