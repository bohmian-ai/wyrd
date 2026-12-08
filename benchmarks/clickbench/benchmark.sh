#!/usr/bin/env bash
# Self-contained ClickHouse ClickBench benchmark runner for Wyrd Bifrost.
#
# Supports two modes:
#   1. Official / production mode (zero env vars):
#      Uses installed or release-fetched `wyrd-server` + `capacity`, sets
#      `WYRD_USE_NATIVE_RESOURCES=1` (full native host resources, `tuned: no`),
#      loads all 100 Parquet partitions (~100M rows) via `--load-only
#      --keep-state`, drops OS page caches AFTER load (`sync && echo 3 >
#      /proc/sys/vm/drop_caches`) when root, runs all 43 queries x TRIES=3
#      (1 cold + 2 hot) via `--reuse-state`, and writes a ClickBench-format
#      JSON summary to `results/<machine>.json`.
#   2. Local development override mode (invoked by `mise run benchmark:bifrost:clickbench`):
#      Sets `WYRD_USE_NATIVE_RESOURCES=0` alongside `WYRD_CPU_LIMIT` /
#      `WYRD_MEMORY_LIMIT_BYTES`, respects `WYRD_SERVER_BIN`,
#      `WYRD_CAPACITY_BIN`, and `CLICKBENCH_*` overrides, and forwards all CLI
#      arguments cleanly to `capacity clickbench`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
readonly REPO_ROOT

readonly DEFAULT_TRIES=3
readonly CLICKBENCH_BASE_URL="https://datasets.clickhouse.com/hits_compatible/athena_partitioned"
readonly WYRD_RELEASE_REPO="${WYRD_RELEASE_REPO:-wyrd-ai/wyrd}"

OUTPUT_LOG=""
CLEANUP_STATE_DIR=""

trap 'rm -f "${OUTPUT_LOG:-}"; if [[ -n "${CLEANUP_STATE_DIR:-}" ]]; then rm -rf "${CLEANUP_STATE_DIR}"; fi' EXIT

usage() {
  cat <<'EOF'
Usage: benchmarks/clickbench/benchmark.sh [OPTIONS] [-- <capacity clickbench args>]

Self-contained ClickBench runner for Wyrd Bifrost (43 queries x 3 tries, tuned: no).

Official / production mode (zero env vars):
  benchmarks/clickbench/benchmark.sh
    - Uses installed `capacity` + `wyrd-server` (or downloads pinned WYRD_VERSION)
    - Exports WYRD_USE_NATIVE_RESOURCES=1 (full native host CPU and memory)
    - Downloads missing ClickBench Parquet partitions (hits_{0..99}.parquet)
    - Starts isolated PostgreSQL (if DATABASE_URL is unset) and `wyrd-server`
    - When root (or CLICKBENCH_DROP_CACHES=1): runs 2-step sequence
      (1) `capacity clickbench --load-only --keep-state <dir>`
      (2) `sync && echo 3 > /proc/sys/vm/drop_caches` AFTER load finishes
      (3) `capacity clickbench --reuse-state <dir>` for cold + hot queries
    - Runs all 43 queries x TRIES=3 (1 cold + 2 hot)
    - Writes ClickBench JSON summary to benchmarks/clickbench/results/<machine>.json

Local development mode (via mise):
  mise run benchmark:bifrost:clickbench -- [--files N] [--queries 0,20,42] \
    [--runs N] [--data-dir PATH] [--keep-state DIR | --reuse-state DIR] \
    [--verify] [--profile cpu|heap|both] [--allow-dirty]

Options:
  -h, --help                Show this help text and exit.
  All other flags are forwarded directly to `capacity clickbench`.

Environment variables:
  WYRD_VERSION              Release tag to fetch when binaries are absent (default: latest)
  WYRD_CAPACITY_BIN         Path to `capacity` binary (default: local dist or PATH)
  WYRD_SERVER_BIN           Path to `wyrd-server` binary (default: beside capacity or PATH)
  WYRD_CPU_LIMIT            Optional vCPU cap (sets WYRD_USE_NATIVE_RESOURCES=0 and WYRD_BIFROST_EFFECTIVE_CPU)
  WYRD_MEMORY_LIMIT_BYTES   Optional memory cap in bytes (sets WYRD_USE_NATIVE_RESOURCES=0 and WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES)
  DATABASE_URL              Existing PostgreSQL DSN (if unset, wraps with local Postgres)
  TRIES                     Tries per query in prod mode (default: 3)
  CLICKBENCH_DATA_DIR       Parquet cache directory (default: ~/.cache/wyrd/clickbench/hits_partitioned)
  CLICKBENCH_RESULTS_DIR    Output directory for <machine>.json (default: benchmarks/clickbench/results)
  CLICKBENCH_MACHINE        Machine name for results/<machine>.json (default: auto-detected)
  CLICKBENCH_DROP_CACHES    auto (default: drop when root), 1 (force), or 0 (skip)
  CLICKBENCH_REUSE_STATE    Equivalent to --reuse-state <dir>
  CLICKBENCH_FILES          Equivalent to --files <1..=100>
  CLICKBENCH_QUERIES        Equivalent to --queries <list>
  CLICKBENCH_RUNS           Equivalent to --runs <N>
  CLICKBENCH_VERIFY         Set 1/true to pass --verify
  CLICKBENCH_PROFILE        Equivalent to --profile <cpu|heap|both>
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
    if [[ "$arg" == "$needle" ]]; then
      return 0
    fi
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

should_drop_caches() {
  local setting="${CLICKBENCH_DROP_CACHES:-auto}"
  if is_falsy "$setting"; then
    return 1
  fi
  if is_truthy "$setting"; then
    return 0
  fi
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
    if [[ -z "$SERVER_BIN" ]]; then
      SERVER_BIN="${cache_dir}/wyrd-server"
    fi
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
  if [[ -z "$SERVER_BIN" ]]; then
    SERVER_BIN="${cache_dir}/wyrd-server"
  fi
}

resolve_binaries() {
  CAPACITY_BIN="${WYRD_CAPACITY_BIN:-}"
  SERVER_BIN="${WYRD_SERVER_BIN:-}"

  if [[ -z "$CAPACITY_BIN" ]]; then
    if [[ -x "${REPO_ROOT}/target/profiling/dist/capacity" ]]; then
      CAPACITY_BIN="${REPO_ROOT}/target/profiling/dist/capacity"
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
    elif [[ -x "${REPO_ROOT}/target/profiling/dist/wyrd-server" ]]; then
      SERVER_BIN="${REPO_ROOT}/target/profiling/dist/wyrd-server"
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

prefetch_partitions_if_requested() {
  local data_dir="$1"
  local file_count="$2"

  if ! is_truthy "${CLICKBENCH_PREFETCH:-0}"; then
    return 0
  fi

  mkdir -p "$data_dir"
  local i dest url
  for ((i = 0; i < file_count; i++)); do
    dest="${data_dir}/hits_${i}.parquet"
    if [[ ! -s "$dest" ]]; then
      url="${CLICKBENCH_BASE_URL}/hits_${i}.parquet"
      echo "[clickbench] downloading ${url} -> ${dest}" >&2
      curl -fsSL "$url" -o "${dest}.part"
      mv "${dest}.part" "$dest"
    fi
  done
}

build_capacity_cmd() {
  CAPACITY_CMD=()
  if [[ -n "${DATABASE_URL:-}" ]]; then
    CAPACITY_CMD=("$CAPACITY_BIN" clickbench "$@")
  elif [[ -x "${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" ]]; then
    CAPACITY_CMD=("${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" -- "$CAPACITY_BIN" clickbench "$@")
  else
    echo "[clickbench] DATABASE_URL is unset and scripts/postgres/with-test-postgres.sh is unavailable." >&2
    echo "[clickbench] Start PostgreSQL and export DATABASE_URL, WYRD_DATABASE_URL, and WYRD_PLATFORM_DATABASE_URL." >&2
    exit 1
  fi
}

emit_clickbench_json() {
  local src_json="$1"
  local dest_json="$2"
  local machine="$3"

  mkdir -p "$(dirname "$dest_json")"

  if command -v python3 >/dev/null 2>&1; then
    python3 - "$src_json" "$dest_json" "$machine" <<'PY'
import json
import sys

src_path, dest_path, machine = sys.argv[1], sys.argv[2], sys.argv[3]
with open(src_path, "r", encoding="utf-8") as fh:
    raw = json.load(fh)

tags = list(raw.get("tags") or [])
if not tags:
    tags = ["Rust", "Vortex", "Apache Iceberg", "tuned: no"]

out = {
    "system": raw.get("system") or "Wyrd Bifrost",
    "date": raw.get("date") or "",
    "machine": machine or raw.get("machine") or "unknown",
    "cluster_size": raw.get("cluster_size", 1),
    "comment": raw.get("comment") or "Wyrd Bifrost (tuned: no)",
    "tags": tags,
    "load_time": raw.get("load_time", 0.0),
    "data_size": raw.get("data_size", 0),
    "result": raw.get("result") or [],
}

with open(dest_path, "w", encoding="utf-8") as fh:
    json.dump(out, fh, indent=2)
    fh.write("\n")
PY
  elif command -v jq >/dev/null 2>&1; then
    jq --arg machine "$machine" '{
      system: (.system // "Wyrd Bifrost"),
      date: (.date // ""),
      machine: (if $machine != "" then $machine else (.machine // "unknown") end),
      cluster_size: (.cluster_size // 1),
      comment: (.comment // "Wyrd Bifrost (tuned: no)"),
      tags: (if ((.tags // []) | length) > 0 then .tags else ["Rust", "Vortex", "Apache Iceberg", "tuned: no"] end),
      load_time: (.load_time // 0),
      data_size: (.data_size // 0),
      result: (.result // [])
    }' "$src_json" > "$dest_json"
  else
    cp "$src_json" "$dest_json"
  fi
}

main() {
  local cli_args=()
  local debug_mode=0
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
      --)
        ;;
      *)
        cli_args+=("$arg")
        ;;
    esac
  done

  if is_truthy "${WYRD_CLICKBENCH_AUTO_BUILD:-0}"; then
    if [[ "$debug_mode" -eq 1 ]]; then
      mise run bench:build:debug
      export WYRD_SERVER_BIN="${REPO_ROOT}/target/debug/wyrd-server"
      export WYRD_CAPACITY_BIN="${REPO_ROOT}/target/debug/capacity"
    else
      mise run bench:build
      export WYRD_SERVER_BIN="${REPO_ROOT}/target/profiling/dist/wyrd-server"
      export WYRD_CAPACITY_BIN="${REPO_ROOT}/target/profiling/dist/capacity"
    fi
  elif [[ "$debug_mode" -eq 1 ]]; then
    export WYRD_SERVER_BIN="${WYRD_SERVER_BIN:-${REPO_ROOT}/target/debug/wyrd-server}"
    export WYRD_CAPACITY_BIN="${WYRD_CAPACITY_BIN:-${REPO_ROOT}/target/debug/capacity}"
  fi

  resolve_binaries

  # Resource limits: official prod mode uses full native host resources
  # (WYRD_USE_NATIVE_RESOURCES=1); local dev / mise overrides disable native
  # auto-detection and forward explicit CPU/memory limits.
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

  local data_dir="${CLICKBENCH_DATA_DIR:-${WYRD_CLICKBENCH_DATA_DIR:-${HOME}/.cache/wyrd/clickbench/hits_partitioned}}"
  export WYRD_CLICKBENCH_DATA_DIR="$data_dir"

  # Assemble arguments from environment overrides (without duplicating explicit CLI flags).
  local env_args=()
  if [[ -n "${CLICKBENCH_FILES:-}" ]] && ! has_flag --files "${cli_args[@]}"; then
    env_args+=(--files "$CLICKBENCH_FILES")
  fi
  if [[ -n "${CLICKBENCH_QUERIES:-}" ]] && ! has_flag --queries "${cli_args[@]}"; then
    env_args+=(--queries "$CLICKBENCH_QUERIES")
  fi
  local desired_runs="${CLICKBENCH_RUNS:-${TRIES:-$DEFAULT_TRIES}}"
  if [[ -n "$desired_runs" ]] && ! has_flag --runs "${cli_args[@]}"; then
    env_args+=(--runs "$desired_runs")
  fi
  if [[ -n "${CLICKBENCH_REUSE_STATE:-}" ]] \
    && ! has_flag --reuse-state "${cli_args[@]}" \
    && ! has_flag --keep-state "${cli_args[@]}" \
    && ! has_flag --save-state "${cli_args[@]}"; then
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
    env_args+=("${extra[@]}")
  fi

  local all_args=("${env_args[@]}" "${cli_args[@]}")

  local target_files="${CLICKBENCH_FILES:-100}"
  prefetch_partitions_if_requested "$data_dir" "$target_files"

  OUTPUT_LOG="$(mktemp)"
  local run_status=0

  if has_flag --reuse-state "${all_args[@]}"; then
    # Pre-loaded state: drop OS page cache right before measured cold+hot queries.
    if should_drop_caches; then
      drop_os_page_caches
    fi
    build_capacity_cmd "${all_args[@]}"
    set +e
    "${CAPACITY_CMD[@]}" 2>&1 | tee "$OUTPUT_LOG"
    run_status="${PIPESTATUS[0]}"
    set -e
  elif should_drop_caches && ! has_flag --load-only "${all_args[@]}"; then
    # Fresh load with OS page-cache drop: 2-step sequence so caches are dropped
    # AFTER load writes finish and BEFORE measured cold queries start.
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
        --queries | --runs)
          query_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
          i=$((i + 2))
          ;;
        --verify)
          query_args+=("${all_args[$i]}")
          i=$((i + 1))
          ;;
        --profile)
          if [[ $((i + 1)) -lt ${#all_args[@]} && "${all_args[$((i + 1))]}" != --* ]]; then
            query_args+=("${all_args[$i]}" "${all_args[$((i + 1))]}")
            i=$((i + 2))
          else
            query_args+=("${all_args[$i]}")
            i=$((i + 1))
          fi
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

    load_args+=(--load-only --keep-state "$state_dir")
    query_args+=(--reuse-state "$state_dir")

    echo "[clickbench] step 1/3: loading dataset and saving state to ${state_dir}..." >&2
    build_capacity_cmd "${load_args[@]}"
    "${CAPACITY_CMD[@]}"

    echo "[clickbench] step 2/3: dropping OS page cache after load..." >&2
    drop_os_page_caches

    echo "[clickbench] step 3/3: running measured cold+hot queries from ${state_dir}..." >&2
    build_capacity_cmd "${query_args[@]}"
    set +e
    "${CAPACITY_CMD[@]}" 2>&1 | tee "$OUTPUT_LOG"
    run_status="${PIPESTATUS[0]}"
    set -e
  else
    build_capacity_cmd "${all_args[@]}"
    set +e
    "${CAPACITY_CMD[@]}" 2>&1 | tee "$OUTPUT_LOG"
    run_status="${PIPESTATUS[0]}"
    set -e
  fi

  local result_json_path
  result_json_path="$(awk '/^result:[[:space:]]+/ { sub(/^result:[[:space:]]+/, ""); path=$0 } END { print path }' "$OUTPUT_LOG")"

  if [[ -n "$result_json_path" && -f "$result_json_path" ]]; then
    local machine machine_slug results_dir clickbench_json
    machine="$(detect_machine)"
    machine_slug="$(sanitize_filename "$machine")"
    results_dir="${CLICKBENCH_RESULTS_DIR:-${SCRIPT_DIR}/results}"
    clickbench_json="${results_dir}/${machine_slug}.json"
    emit_clickbench_json "$result_json_path" "$clickbench_json" "$machine"
    echo "clickbench_json: ${clickbench_json}"
  fi

  exit "$run_status"
}

main "$@"
