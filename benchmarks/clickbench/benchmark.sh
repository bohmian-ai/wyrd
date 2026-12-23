#!/usr/bin/env bash
# Self-contained ClickHouse ClickBench benchmark runner for Wyrd Bifrost.
#
# Supports two modes:
#   1. Official standalone mode (zero env vars, copy-and-run on any host):
#      Uses installed `capacity` + `wyrd-server` (or downloads the latest
#      GitHub release), sets `WYRD_USE_NATIVE_RESOURCES=1` (`tuned: no`),
#      loads all 100 Parquet partitions (~100M rows), drops OS page cache
#      after load when root, runs all 43 queries x TRIES=3 (1 cold + 2 hot),
#      and writes ClickBench-format JSON to `results/<machine>.json`.
#   2. Local development mode (via `mise run benchmark:bifrost:clickbench`):
#      Sets `WYRD_CLICKBENCH_AUTO_BUILD=1` and `WYRD_CPU_LIMIT` /
#      `WYRD_MEMORY_LIMIT_BYTES`, builds `bench:build:debug` (with `--debug`)
#      or `bench:build` (default dist), and forwards all other flags directly
#      to `capacity clickbench`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
readonly REPO_ROOT

readonly DEFAULT_TRIES=3
readonly WYRD_RELEASE_REPO="${WYRD_RELEASE_REPO:-wyrd-ai/wyrd}"

OUTPUT_LOG=""
CLEANUP_STATE_DIR=""

trap 'rm -f "${OUTPUT_LOG:-}"; if [[ -n "${CLEANUP_STATE_DIR:-}" ]]; then rm -rf "${CLEANUP_STATE_DIR}"; fi' EXIT

usage() {
  cat <<'EOF'
Usage: benchmarks/clickbench/benchmark.sh [OPTIONS] [-- <capacity clickbench args>]

Self-contained ClickBench runner for Wyrd Bifrost (43 queries x 3 tries, tuned: no).

Standalone / official mode (zero env vars):
  benchmarks/clickbench/benchmark.sh
    - Uses installed `capacity` + `wyrd-server` or downloads the latest GitHub release
    - Uses full native host CPU and memory (WYRD_USE_NATIVE_RESOURCES=1)
    - Downloads missing ClickBench Parquet partitions (hits_{0..99}.parquet)
    - Drops OS page cache after load when root (or CLICKBENCH_DROP_CACHES=1)
    - Runs all 43 queries x TRIES=3 and writes results/<machine>.json

Local development mode (via mise):
  mise run benchmark:bifrost:clickbench -- [--debug | --release] [--files N] \
    [--queries 0,20,42 | --family F1..F6] [--runs N] [--data-dir PATH] \
    [--keep-state DIR | --reuse-state DIR] [--verify] \
    [--diagnostics | --profile cpu|heap | --allocations | --hardware] \
    [--run-id ID] [--reuse-regime disabled|enabled] [--allow-dirty]

Options:
  -h, --help                Show this help text and exit.
  --debug                   Use/build debug binaries (target/debug) instead of dist.
  --release                 Use/build non-LTO release binaries (target/profiling/release) for fast triage.
  All other flags are forwarded directly to `capacity clickbench`.

Environment variables:
  WYRD_VERSION              GitHub release tag to fetch when binaries are absent (default: latest)
  WYRD_CAPACITY_BIN         Explicit path to `capacity` binary
  WYRD_SERVER_BIN           Explicit path to `wyrd-server` binary
  WYRD_CPU_LIMIT            Optional vCPU cap (disables native resource auto-detection)
  WYRD_MEMORY_LIMIT_BYTES   Optional memory cap in bytes (disables native resource auto-detection)
  DATABASE_URL              Existing PostgreSQL DSN (if unset, wraps with local Postgres)
  TRIES                     Tries per query when CLICKBENCH_RUNS and --runs are omitted (default: 3)
  CLICKBENCH_RUNS           Equivalent to --runs <N> (overrides TRIES)
  CLICKBENCH_DATA_DIR       Parquet cache directory (default: ~/.cache/wyrd/clickbench/hits_partitioned)
  CLICKBENCH_RESULTS_DIR    Output directory for <machine>.json (default: benchmarks/clickbench/results)
  CLICKBENCH_MACHINE        Machine name for results/<machine>.json (default: auto-detected)
  CLICKBENCH_DROP_CACHES    auto (default: drop when root), 1 (force), or 0 (skip)
  CLICKBENCH_REUSE_STATE    Equivalent to --reuse-state <dir>
  CLICKBENCH_FILES          Equivalent to --files <1..=100>
  CLICKBENCH_QUERIES        Equivalent to --queries <list>
  CLICKBENCH_FAMILY         Equivalent to --family <F1..F6> (scalar/distinct/group/pred/topk/expr)
  CLICKBENCH_VERIFY         Set 1/true to pass --verify
  CLICKBENCH_PROFILE        Equivalent to --profile <cpu|heap>
  CLICKBENCH_ALLOW_DIRTY    Set 1/true to pass --allow-dirty
  CLICKBENCH_EXTRA_ARGS     Additional space-separated flags forwarded to `capacity clickbench`
EOF
}

is_truthy() {
  case "${1:-}" in
    1 | true | TRUE | yes | YES | on | ON) return 0 ;;
    *) return 1 ;;
  esac
}

is_falsy() {
  case "${1:-}" in
    0 | false | FALSE | no | NO | off | OFF) return 0 ;;
    *) return 1 ;;
  esac
}

has_flag() {
  local needle="$1"
  shift
  local arg
  for arg in "$@"; do
    [[ "$arg" == "$needle" ]] && return 0
  done
  return 1
}

extract_flag_value() {
  local needle="$1"
  shift
  local args=("$@")
  local i
  for ((i = 0; i < ${#args[@]}; i++)); do
    if [[ "${args[$i]}" == "$needle" && $((i + 1)) -lt ${#args[@]} ]]; then
      printf '%s\n' "${args[$((i + 1))]}"
      return 0
    fi
  done
  return 1
}

validate_canary_family() {
  local raw="$1"
  local upper
  upper="$(printf '%s' "$raw" | tr '[:lower:]' '[:upper:]')"
  case "$upper" in
    F1 | F2 | F3 | F4 | F5 | F6)
      printf '%s\n' "$upper"
      return 0
      ;;
    *)
      echo "[clickbench] unknown canary family '${raw}'; expected one of F1, F2, F3, F4, F5, F6" >&2
      return 1
      ;;
  esac
}

should_drop_caches() {
  local setting="${CLICKBENCH_DROP_CACHES:-auto}"
  is_falsy "$setting" && return 1
  is_truthy "$setting" && return 0
  [[ "$(id -u)" -eq 0 && -w /proc/sys/vm/drop_caches ]]
}

drop_os_page_caches() {
  if [[ -w /proc/sys/vm/drop_caches ]]; then
    echo "[clickbench] dropping OS page cache (sync && echo 3 > /proc/sys/vm/drop_caches)" >&2
    sync
    echo 3 > /proc/sys/vm/drop_caches
  else
    echo "[clickbench] warning: /proc/sys/vm/drop_caches is not writable (run as root to drop OS page cache)" >&2
  fi
}

detect_machine() {
  if [[ -n "${CLICKBENCH_MACHINE:-}" ]]; then
    printf '%s\n' "$CLICKBENCH_MACHINE"
    return 0
  fi

  # Detect AWS EC2 instance type via IMDSv2 when running on EC2 (e.g., c6a.4xlarge).
  if command -v curl >/dev/null 2>&1; then
    local token instance_type
    token="$(curl -fsS --connect-timeout 1 --max-time 1 -X PUT \
      -H "X-aws-ec2-metadata-token-ttl-seconds: 60" \
      "http://169.254.169.254/latest/api/token" 2>/dev/null || true)"
    if [[ -n "$token" ]]; then
      instance_type="$(curl -fsS --connect-timeout 1 --max-time 1 \
        -H "X-aws-ec2-metadata-token: ${token}" \
        "http://169.254.169.254/latest/meta-data/instance-type" 2>/dev/null || true)"
      if [[ -n "$instance_type" ]]; then
        printf '%s\n' "$instance_type"
        return 0
      fi
    fi
  fi

  local host_label
  host_label="$(hostname -s 2>/dev/null || uname -n)"
  printf '%s-%s\n' "$host_label" "$(uname -m)"
}

sanitize_filename() {
  printf '%s' "$1" | tr '[:upper:] /' '[:lower:]--' | tr -cd 'a-z0-9._-'
}

fetch_release_binaries() {
  local version="${WYRD_VERSION:-latest}"
  local os arch target cache_dir url archive
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"
  case "${os}/${arch}" in
    linux/x86_64) target="x86_64-unknown-linux-gnu" ;;
    linux/aarch64 | linux/arm64) target="aarch64-unknown-linux-gnu" ;;
    darwin/arm64) target="aarch64-apple-darwin" ;;
    *)
      echo "[clickbench] unsupported platform ${os}/${arch} for release download; set WYRD_CAPACITY_BIN and WYRD_SERVER_BIN" >&2
      return 1
      ;;
  esac

  cache_dir="${HOME}/.cache/wyrd/releases/${version}/${target}"
  if [[ -x "${cache_dir}/capacity" && -x "${cache_dir}/wyrd-server" ]]; then
    CAPACITY_BIN="${cache_dir}/capacity"
    SERVER_BIN="${SERVER_BIN:-${cache_dir}/wyrd-server}"
    return 0
  fi

  if ! command -v curl >/dev/null 2>&1; then
    echo "[clickbench] curl is required to download release ${version}; set WYRD_CAPACITY_BIN and WYRD_SERVER_BIN" >&2
    return 1
  fi

  mkdir -p "$cache_dir"
  if [[ "$version" == "latest" ]]; then
    url="https://github.com/${WYRD_RELEASE_REPO}/releases/latest/download/wyrd-clickbench-${target}.tar.gz"
  else
    url="https://github.com/${WYRD_RELEASE_REPO}/releases/download/${version}/wyrd-clickbench-${target}.tar.gz"
  fi
  archive="${cache_dir}/wyrd-clickbench-${target}.tar.gz"

  echo "[clickbench] fetching release binaries (${version}, ${target}) from ${url}..." >&2
  if ! curl -fsSL "$url" -o "$archive"; then
    rm -f "$archive"
    echo "[clickbench] failed to download ${url}. Build locally with \`mise run benchmark:bifrost:clickbench\` or set WYRD_CAPACITY_BIN and WYRD_SERVER_BIN." >&2
    return 1
  fi

  tar -xzf "$archive" -C "$cache_dir"
  rm -f "$archive"

  if [[ ! -x "${cache_dir}/capacity" || ! -x "${cache_dir}/wyrd-server" ]]; then
    echo "[clickbench] downloaded archive did not contain executable capacity and wyrd-server in ${cache_dir}" >&2
    return 1
  fi

  CAPACITY_BIN="${cache_dir}/capacity"
  SERVER_BIN="${SERVER_BIN:-${cache_dir}/wyrd-server}"
}

resolve_binaries() {
  local local_bin_dir="$1"
  CAPACITY_BIN="${WYRD_CAPACITY_BIN:-}"
  SERVER_BIN="${WYRD_SERVER_BIN:-}"

  if [[ -z "$CAPACITY_BIN" ]]; then
    if [[ -x "${local_bin_dir}/capacity" ]]; then
      CAPACITY_BIN="${local_bin_dir}/capacity"
    elif command -v capacity >/dev/null 2>&1; then
      CAPACITY_BIN="$(command -v capacity)"
    else
      fetch_release_binaries
    fi
  fi

  if [[ ! -x "$CAPACITY_BIN" ]]; then
    echo "[clickbench] capacity binary not found or not executable: ${CAPACITY_BIN}" >&2
    exit 1
  fi

  if [[ -z "$SERVER_BIN" ]]; then
    local beside
    beside="$(dirname "$CAPACITY_BIN")/wyrd-server"
    if [[ -x "$beside" ]]; then
      SERVER_BIN="$beside"
    elif [[ -x "${local_bin_dir}/wyrd-server" ]]; then
      SERVER_BIN="${local_bin_dir}/wyrd-server"
    elif command -v wyrd-server >/dev/null 2>&1; then
      SERVER_BIN="$(command -v wyrd-server)"
    fi
  fi

  if [[ -n "$SERVER_BIN" && ! -x "$SERVER_BIN" ]]; then
    echo "[clickbench] wyrd-server binary not found or not executable: ${SERVER_BIN}" >&2
    exit 1
  fi

  if [[ -n "$SERVER_BIN" ]]; then
    export WYRD_SERVER_BIN="$SERVER_BIN"
  fi
}

run_capacity() {
  local cmd=()
  if [[ -n "${DATABASE_URL:-}" ]]; then
    cmd=("$CAPACITY_BIN" clickbench "$@")
  elif [[ -x "${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" ]]; then
    cmd=("${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" -- "$CAPACITY_BIN" clickbench "$@")
  else
    echo "[clickbench] DATABASE_URL is unset and scripts/postgres/with-test-postgres.sh is unavailable." >&2
    echo "[clickbench] Start PostgreSQL and export DATABASE_URL, WYRD_DATABASE_URL, and WYRD_PLATFORM_DATABASE_URL." >&2
    exit 1
  fi
  "${cmd[@]}"
}

run_capacity_logged() {
  local status=0
  set +e
  run_capacity "$@" 2>&1 | tee "$OUTPUT_LOG"
  status="${PIPESTATUS[0]}"
  set -e
  return "$status"
}

result_has_no_failures() {
  local json_path="$1"
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$json_path" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    data = json.load(fh)
failures = (data.get("wyrd") or {}).get("failures") or []
sys.exit(0 if len(failures) == 0 else 1)
PY
  elif command -v jq >/dev/null 2>&1; then
    jq -e '((.wyrd.failures // []) | length) == 0' "$json_path" >/dev/null 2>&1
  else
    return 1
  fi
}

emit_clickbench_json() {
  local src_json="$1"
  local dest_json="$2"
  local machine="$3"

  mkdir -p "$(dirname "$dest_json")"
  if [[ -n "$machine" ]] && command -v python3 >/dev/null 2>&1; then
    python3 - "$src_json" "$dest_json" "$machine" <<'PY'
import json, sys
src, dest, machine = sys.argv[1], sys.argv[2], sys.argv[3]
with open(src, "r", encoding="utf-8") as fh:
    data = json.load(fh)
data["machine"] = machine
with open(dest, "w", encoding="utf-8") as fh:
    json.dump(data, fh, indent=2)
    fh.write("\n")
PY
  elif [[ -n "$machine" ]] && command -v jq >/dev/null 2>&1; then
    jq --arg machine "$machine" '.machine = $machine' "$src_json" > "$dest_json"
  else
    cp "$src_json" "$dest_json"
  fi
}

main() {
  local cli_args=()
  local debug_mode=0
  local release_mode=0
  local arg
  for arg in "$@"; do
    case "$arg" in
      -h | --help)
        usage
        exit 0
        ;;
      --debug)
        debug_mode=1
        ;;
      --release)
        release_mode=1
        ;;
      --)
        ;;
      *)
        cli_args+=("$arg")
        ;;
    esac
  done

  if has_flag --family "${cli_args[@]}"; then
    local cli_family
    if ! cli_family="$(extract_flag_value --family "${cli_args[@]}")"; then
      echo "[clickbench] --family requires one of F1, F2, F3, F4, F5, F6" >&2
      exit 1
    fi
    validate_canary_family "$cli_family" >/dev/null || exit 1
  fi

  local local_bin_dir="${REPO_ROOT}/target/profiling/dist"
  local build_task="bench:build"
  if [[ "$debug_mode" -eq 1 ]]; then
    local_bin_dir="${REPO_ROOT}/target/debug"
    build_task="bench:build:debug"
  elif [[ "$release_mode" -eq 1 ]]; then
    local_bin_dir="${REPO_ROOT}/target/profiling/release"
    build_task="bench:build:release"
  fi
  if is_truthy "${WYRD_CLICKBENCH_AUTO_BUILD:-0}"; then
    mise run "$build_task"
  fi

  resolve_binaries "$local_bin_dir"

  # Official standalone mode uses full native host resources; local mise runs
  # pass explicit CPU/memory limits.
  if [[ -z "${WYRD_CPU_LIMIT:-}" && -z "${WYRD_MEMORY_LIMIT_BYTES:-}" ]]; then
    export WYRD_USE_NATIVE_RESOURCES=1
  else
    export WYRD_USE_NATIVE_RESOURCES=0
    if [[ -n "${WYRD_CPU_LIMIT:-}" ]]; then
      export WYRD_CPU_LIMIT
      export WYRD_BIFROST_EFFECTIVE_CPU="${WYRD_BIFROST_EFFECTIVE_CPU:-$WYRD_CPU_LIMIT}"
    fi
    if [[ -n "${WYRD_MEMORY_LIMIT_BYTES:-}" ]]; then
      export WYRD_MEMORY_LIMIT_BYTES
      export WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES="${WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES:-$WYRD_MEMORY_LIMIT_BYTES}"
    fi
  fi

  export WYRD_CLICKBENCH_DATA_DIR="${CLICKBENCH_DATA_DIR:-${WYRD_CLICKBENCH_DATA_DIR:-${HOME}/.cache/wyrd/clickbench/hits_partitioned}}"

  local env_args=()
  if [[ -n "${CLICKBENCH_FILES:-}" ]] && ! has_flag --files "${cli_args[@]}"; then
    env_args+=(--files "$CLICKBENCH_FILES")
  fi
  if ! has_flag --queries "${cli_args[@]}" && ! has_flag --family "${cli_args[@]}"; then
    if [[ -n "${CLICKBENCH_FAMILY:-}" && -n "${CLICKBENCH_QUERIES:-}" ]]; then
      echo "[clickbench] CLICKBENCH_FAMILY and CLICKBENCH_QUERIES cannot be used together" >&2
      exit 1
    elif [[ -n "${CLICKBENCH_FAMILY:-}" ]]; then
      local env_family
      env_family="$(validate_canary_family "$CLICKBENCH_FAMILY")" || exit 1
      env_args+=(--family "$env_family")
    elif [[ -n "${CLICKBENCH_QUERIES:-}" ]]; then
      env_args+=(--queries "$CLICKBENCH_QUERIES")
    fi
  fi
  local desired_runs="${CLICKBENCH_RUNS:-${TRIES:-$DEFAULT_TRIES}}"
  if [[ -n "$desired_runs" ]] && ! has_flag --runs "${cli_args[@]}"; then
    env_args+=(--runs "$desired_runs")
  fi
  if [[ -n "${CLICKBENCH_REUSE_STATE:-}" ]] \
    && ! has_flag --reuse-state "${cli_args[@]}" \
    && ! has_flag --keep-state "${cli_args[@]}" \
    && ! has_flag --save-state "${cli_args[@]}" \
    && ! has_flag --load-only "${cli_args[@]}"; then
    env_args+=(--reuse-state "$CLICKBENCH_REUSE_STATE")
  fi
  if is_truthy "${CLICKBENCH_VERIFY:-0}" && ! has_flag --verify "${cli_args[@]}"; then
    env_args+=(--verify)
  fi
  if [[ -n "${CLICKBENCH_PROFILE:-}" ]] && ! has_flag --profile "${cli_args[@]}"; then
    env_args+=(--profile "$CLICKBENCH_PROFILE")
  fi
  if is_truthy "${CLICKBENCH_ALLOW_DIRTY:-0}" && ! has_flag --allow-dirty "${cli_args[@]}"; then
    env_args+=(--allow-dirty)
  fi
  if [[ -n "${CLICKBENCH_EXTRA_ARGS:-}" ]]; then
    local extra=()
    read -r -a extra <<< "$CLICKBENCH_EXTRA_ARGS"
    if [[ ${#extra[@]} -gt 0 ]]; then
      env_args+=("${extra[@]}")
    fi
  fi

  local all_args=("${env_args[@]}" "${cli_args[@]}")

  # Validate exclusive ClickBench measurement mode and reject query diagnostics
  # in load-only mode before running any load or query step.
  local selected_mode="default"
  local is_load_only=0
  local has_control_diag=0
  local mode_count=0
  local j=0
  while [[ $j -lt ${#all_args[@]} ]]; do
    case "${all_args[$j]}" in
      --load-only)
        is_load_only=1
        j=$((j + 1))
        ;;
      --diagnostics)
        selected_mode="diagnostics"
        mode_count=$((mode_count + 1))
        j=$((j + 1))
        ;;
      --allocations)
        selected_mode="allocations"
        mode_count=$((mode_count + 1))
        j=$((j + 1))
        ;;
      --hardware)
        selected_mode="hardware"
        mode_count=$((mode_count + 1))
        j=$((j + 1))
        ;;
      --control-diagnostics)
        has_control_diag=1
        j=$((j + 2))
        ;;
      --profile)
        if [[ $((j + 1)) -ge ${#all_args[@]} || "${all_args[$((j + 1))]}" == --* ]]; then
          echo "[clickbench] --profile requires an explicit mode (cpu or heap); bare --profile (both) is not permitted" >&2
          exit 2
        fi
        local prof_val="${all_args[$((j + 1))]}"
        case "$prof_val" in
          cpu) selected_mode="profile-cpu" ;;
          heap) selected_mode="profile-heap" ;;
          both)
            echo "[clickbench] --profile both is not permitted for ClickBench; choose either --profile cpu or --profile heap" >&2
            exit 2
            ;;
          *)
            echo "[clickbench] unknown --profile mode '${prof_val}'; expected cpu or heap" >&2
            exit 2
            ;;
        esac
        mode_count=$((mode_count + 1))
        j=$((j + 2))
        ;;
      --files | --queries | --family | --runs | --data-dir | --keep-state | --reuse-state | --run-id | --reuse-regime)
        j=$((j + 2))
        ;;
      *)
        j=$((j + 1))
        ;;
    esac
  done

  if [[ "$mode_count" -gt 1 ]]; then
    echo "[clickbench] conflicting measurement mode flags; select exactly one of default, --diagnostics, --profile cpu, --profile heap, --allocations, or --hardware" >&2
    exit 2
  fi
  if [[ "$is_load_only" -eq 1 && ( "$selected_mode" != "default" || "$has_control_diag" -eq 1 ) ]]; then
    echo "[clickbench] query diagnostic flags (mode '${selected_mode}') are not permitted with --load-only" >&2
    exit 2
  fi

  OUTPUT_LOG="$(mktemp)"
  local run_status=0

  if has_flag --reuse-state "${all_args[@]}"; then
    if should_drop_caches; then
      drop_os_page_caches
    fi
    run_capacity_logged "${all_args[@]}" || run_status=$?
  elif should_drop_caches && ! has_flag --load-only "${all_args[@]}"; then
    # Fresh load with OS page-cache drop: load -> drop caches -> measured queries.
    local state_dir=""
    if state_dir="$(extract_flag_value --save-state "${all_args[@]}")"; then
      :
    elif state_dir="$(extract_flag_value --keep-state "${all_args[@]}")"; then
      :
    else
      state_dir="$(mktemp -d "${TMPDIR:-/tmp}/wyrd-clickbench-state.XXXXXX")"
      CLEANUP_STATE_DIR="$state_dir"
    fi

    local load_args=()
    local query_args=()
    local i=0
    while [[ $i -lt ${#all_args[@]} ]]; do
      case "${all_args[$i]}" in
        --queries | --family | --runs | --control-diagnostics | --run-id | --reuse-regime)
          query_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
          i=$((i + 2))
          ;;
        --verify | --diagnostics | --allocations | --hardware)
          query_args+=("${all_args[$i]}")
          i=$((i + 1))
          ;;
        --profile)
          query_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
          i=$((i + 2))
          ;;
        --save-state | --keep-state)
          i=$((i + 2))
          ;;
        --files | --data-dir)
          load_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
          query_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
          i=$((i + 2))
          ;;
        *)
          load_args+=("${all_args[$i]}")
          query_args+=("${all_args[$i]}")
          i=$((i + 1))
          ;;
      esac
    done

    echo "[clickbench] step 1/3: loading dataset and saving state to ${state_dir}..." >&2
    run_capacity "${load_args[@]}" --load-only --keep-state "$state_dir"

    echo "[clickbench] step 2/3: dropping OS page cache after load..." >&2
    drop_os_page_caches

    echo "[clickbench] step 3/3: running measured cold+hot queries from ${state_dir}..." >&2
    run_capacity_logged "${query_args[@]}" --reuse-state "$state_dir" || run_status=$?
  else
    run_capacity_logged "${all_args[@]}" || run_status=$?
  fi

  local result_json_path
  result_json_path="$(awk '/^result:[[:space:]]+/ { sub(/^result:[[:space:]]+/, ""); path=$0 } END { print path }' "$OUTPUT_LOG")"

  if [[ -n "$result_json_path" && -f "$result_json_path" ]]; then
    if [[ "$selected_mode" == "default" ]]; then
      if [[ "$run_status" -ne 0 ]]; then
        echo "[clickbench] warning: run exited with status ${run_status}; refusing to overwrite official machine results" >&2
      elif ! result_has_no_failures "$result_json_path"; then
        echo "[clickbench] warning: result contains query failures; refusing to overwrite official machine results" >&2
      else
        local machine machine_slug results_dir clickbench_json
        machine="$(detect_machine)"
        machine_slug="$(sanitize_filename "$machine")"
        results_dir="${CLICKBENCH_RESULTS_DIR:-${SCRIPT_DIR}/results}"
        clickbench_json="${results_dir}/${machine_slug}.json"
        emit_clickbench_json "$result_json_path" "$clickbench_json" "$machine"
        echo "clickbench_json: ${clickbench_json}"
      fi
    else
      echo "[clickbench] diagnostic mode '${selected_mode}'; preserving official machine results (not overwritten)" >&2
      echo "diagnostic_json: ${result_json_path}"
    fi
    if [[ -n "${WYRD_POST_BENCH_HOOK:-}" && -x "${WYRD_POST_BENCH_HOOK}" ]]; then
      "${WYRD_POST_BENCH_HOOK}" "$(dirname "$result_json_path")"
    fi
  fi

  exit "$run_status"
}

main "$@"
