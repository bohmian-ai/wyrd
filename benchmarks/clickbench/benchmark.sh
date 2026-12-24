#!/usr/bin/env bash
# ClickHouse ClickBench benchmark runner for Wyrd Bifrost.
#
# Supports two modes:
#   1. Standalone mode (zero env vars):
#      Uses installed `capacity` + `wyrd-server` (or builds/resolves local
#      binaries), sets `WYRD_USE_NATIVE_RESOURCES=1` (`tuned: no`), loads
#      monolithic `hits.parquet` (99,997,497 rows, sync inside timed load),
#      measures cold `startup_time` (median of 3 adjusted restarts), runs all
#      43 queries with per-query `stop -> flush-caches.sh -> start -> TRIES=3`
#      (1 true cold + 2 hot), measures final on-disk `data_size` before
#      shutdown, and writes dated ClickBench JSON under `results/YYYYMMDD/`.
#   2. Local development mode (via `mise run benchmark:bifrost:clickbench`):
#      Sets `WYRD_CLICKBENCH_AUTO_BUILD=1`, `CLICKBENCH_LINUX_CGROUP_CAP=1`,
#      `WYRD_CPU_LIMIT=16` (8 physical cores x 2 SMT threads on Linux), and
#      `WYRD_MEMORY_LIMIT_BYTES=34359738368` (32 GiB, zero swap) enforced
#      fail-closed for both load and queries; builds `bench:build:debug`
#      (`--debug`), `bench:build:release` (`--release`), or `bench:build`
#      (default dist); and forwards all other flags to `capacity clickbench`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
readonly REPO_ROOT

readonly DEFAULT_TRIES=3

OUTPUT_LOG=""

trap 'rm -f "${OUTPUT_LOG:-}"' EXIT

usage() {
  cat <<'EOF'
Usage: benchmarks/clickbench/benchmark.sh [OPTIONS] [-- <capacity clickbench args>]

Self-contained ClickBench runner for Wyrd Bifrost (43 queries x 3 tries, tuned: no).

Standalone / official mode (zero env vars):
  benchmarks/clickbench/benchmark.sh
    - Uses installed `capacity` + `wyrd-server` or downloads the latest GitHub release
    - Uses full native host CPU and memory (WYRD_USE_NATIVE_RESOURCES=1)
    - Downloads official monolithic `hits.parquet` (99,997,497 rows) if absent
    - Flushes OS page cache before every query via `flush-caches.sh` while stopped
    - Runs all 43 queries x TRIES=3 (1 true cold + 2 hot) and writes results/<machine>.json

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
  CLICKBENCH_DATA_DIR       Parquet cache directory (default: ~/.cache/wyrd/clickbench/hits_single)
  CLICKBENCH_RESULTS_DIR    Output directory for <machine>.json (default: benchmarks/clickbench/results)
  CLICKBENCH_MACHINE        Machine name for results/<machine>.json (default: auto-detected)
  CLICKBENCH_DROP_CACHES    1/auto (default: flush OS page cache via flush-caches.sh before every query), or 0 (disable; non-official)
  CLICKBENCH_REUSE_STATE    Equivalent to --reuse-state <dir>
  CLICKBENCH_FILES          Equivalent to --files <1..=100>
  CLICKBENCH_QUERIES        Equivalent to --queries <list>
  CLICKBENCH_FAMILY         Equivalent to --family <F1..F6> (scalar/distinct/group/pred/topk/expr)
  CLICKBENCH_VERIFY         Set 1/true to pass --verify
  CLICKBENCH_PROFILE        Equivalent to --profile <cpu|heap>
  CLICKBENCH_ALLOW_DIRTY    Set 1/true to pass --allow-dirty
  CLICKBENCH_LINUX_CGROUP_CAP Set 1/true on Linux to enforce WYRD_CPU_LIMIT / WYRD_MEMORY_LIMIT_BYTES via systemd-run + taskset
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
  local i found=0 val=""
  for ((i = 0; i < ${#args[@]}; i++)); do
    if [[ "${args[$i]}" == "$needle" && $((i + 1)) -lt ${#args[@]} ]]; then
      val="${args[$((i + 1))]}"
      found=1
    fi
  done
  if [[ "$found" -eq 1 ]]; then
    printf '%s\n' "$val"
    return 0
  fi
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

select_smt_cpu_list() {
  local target_vcpus="$1"
  if command -v python3 >/dev/null 2>&1 && [[ -d /sys/devices/system/cpu ]]; then
    python3 - "$target_vcpus" <<'PY'
import glob, os, sys

target = int(sys.argv[1])
seen_groups = set()
selected = []

def expand_range_list(spec: str) -> list[int]:
    out = []
    for part in spec.strip().split(","):
        if not part:
            continue
        if "-" in part:
            a, b = part.split("-", 1)
            out.extend(range(int(a), int(b) + 1))
        else:
            out.append(int(part))
    return out

def format_range_list(cpus: list[int]) -> str:
    cpus = sorted(set(cpus))
    if not cpus:
        return ""
    ranges = []
    start = prev = cpus[0]
    for c in cpus[1:]:
        if c == prev + 1:
            prev = c
        else:
            ranges.append(f"{start}-{prev}" if start != prev else f"{start}")
            start = prev = c
    ranges.append(f"{start}-{prev}" if start != prev else f"{start}")
    return ",".join(ranges)

cpu_ids = []
for path in glob.glob("/sys/devices/system/cpu/cpu[0-9]*"):
    base = os.path.basename(path)
    if base[3:].isdigit():
        cpu_ids.append(int(base[3:]))
cpu_ids.sort()

for cid in cpu_ids:
    if len(selected) >= target:
        break
    sib_path = f"/sys/devices/system/cpu/cpu{cid}/topology/thread_siblings_list"
    with open(sib_path, "r", encoding="utf-8") as fh:
        siblings = sorted(expand_range_list(fh.read()))
    if not siblings:
        raise SystemExit(f"[clickbench] error: empty thread_siblings_list for cpu{cid}")
    group_key = tuple(siblings)
    if group_key in seen_groups:
        continue
    seen_groups.add(group_key)
    for s in siblings:
        if len(selected) < target:
            selected.append(s)

print(format_range_list(selected))
PY
    return 0
  fi

  echo "[clickbench] error: python3 and /sys/devices/system/cpu are required to resolve exact SMT CPU topology for ${target_vcpus} vCPUs" >&2
  return 1
}

verify_linux_resource_cap() {
  local expected_mem="${1:-}"
  local expected_cpus="${2:-}"
  local expected_vcpus="${3:-}"
  python3 - "$expected_mem" "$expected_cpus" "$expected_vcpus" <<'PY'
import os, sys

exp_mem, exp_cpus, exp_vcpus = sys.argv[1], sys.argv[2], sys.argv[3]

if exp_cpus:
    allowed = ""
    with open("/proc/self/status", "r", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("Cpus_allowed_list:"):
                allowed = line.split(":", 1)[1].strip()
                break
    if allowed != exp_cpus:
        raise SystemExit(
            f"[clickbench] error: effective Cpus_allowed_list='{allowed}' != expected '{exp_cpus}'"
        )

if exp_vcpus:
    actual_vcpus = len(os.sched_getaffinity(0))
    if actual_vcpus != int(exp_vcpus):
        raise SystemExit(
            f"[clickbench] error: effective sched_getaffinity count={actual_vcpus} != expected {exp_vcpus}"
        )

if exp_mem:
    cg_rel = ""
    with open("/proc/self/cgroup", "r", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("0::"):
                cg_rel = line.split("::", 1)[1].strip()
                break
    if not cg_rel:
        raise SystemExit("[clickbench] error: could not resolve cgroup v2 path from /proc/self/cgroup")
    cg_dir = os.path.join("/sys/fs/cgroup", cg_rel.lstrip("/"))
    mem_max = open(os.path.join(cg_dir, "memory.max"), "r", encoding="utf-8").read().strip()
    swap_max = open(os.path.join(cg_dir, "memory.swap.max"), "r", encoding="utf-8").read().strip()
    if mem_max != exp_mem:
        raise SystemExit(
            f"[clickbench] error: effective cgroup memory.max='{mem_max}' != expected '{exp_mem}'"
        )
    if swap_max != "0":
        raise SystemExit(
            f"[clickbench] error: effective cgroup memory.swap.max='{swap_max}' != expected '0'"
        )
PY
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
      echo "[clickbench] capacity binary not found in ${local_bin_dir} or PATH; build via \`mise run bench:build\` or set WYRD_CAPACITY_BIN" >&2
      exit 1
    fi
  fi

  if [[ ! -x "$CAPACITY_BIN" ]]; then
    echo "[clickbench] capacity binary not found or not executable: ${CAPACITY_BIN}" >&2
    exit 1
  fi

  if [[ -n "$SERVER_BIN" ]]; then
    if [[ ! -x "$SERVER_BIN" ]]; then
      echo "[clickbench] wyrd-server binary not found or not executable: ${SERVER_BIN}" >&2
      exit 1
    fi
    export WYRD_SERVER_BIN="$SERVER_BIN"
  else
    local beside
    beside="$(dirname "$CAPACITY_BIN")/wyrd-server"
    if [[ -x "$beside" ]]; then
      export WYRD_SERVER_BIN="$beside"
    fi
  fi
}

run_capacity() {
  local cap_cmd=("$CAPACITY_BIN" clickbench "$@")
  if [[ "$(uname -s)" == "Linux" ]] && is_truthy "${CLICKBENCH_LINUX_CGROUP_CAP:-0}"; then
    local cap_prefix=()
    local expected_mem=""
    local expected_cpus=""
    local expected_vcpus=""
    if [[ -n "${WYRD_MEMORY_LIMIT_BYTES:-}" ]]; then
      if ! command -v systemd-run >/dev/null 2>&1 || ! systemd-run --user --scope true >/dev/null 2>&1; then
        echo "[clickbench] error: CLICKBENCH_LINUX_CGROUP_CAP=1 requires functional \`systemd-run --user --scope\` to enforce MemoryMax=${WYRD_MEMORY_LIMIT_BYTES}" >&2
        exit 1
      fi
      expected_mem="${WYRD_MEMORY_LIMIT_BYTES}"
      cap_prefix+=(systemd-run --user --scope -p "MemoryMax=${WYRD_MEMORY_LIMIT_BYTES}" -p MemorySwapMax=0 --)
    fi
    if [[ -n "${WYRD_CPU_LIMIT:-}" ]]; then
      if ! command -v taskset >/dev/null 2>&1; then
        echo "[clickbench] error: CLICKBENCH_LINUX_CGROUP_CAP=1 requires \`taskset\` to enforce WYRD_CPU_LIMIT=${WYRD_CPU_LIMIT}" >&2
        exit 1
      fi
      expected_cpus="$(select_smt_cpu_list "${WYRD_CPU_LIMIT}")"
      expected_vcpus="${WYRD_CPU_LIMIT}"
      cap_prefix+=(taskset -c "${expected_cpus}")
    fi
    if [[ ${#cap_prefix[@]} -gt 0 ]]; then
      echo "[clickbench] Linux resource cap active (reads & writes): ${cap_prefix[*]}" >&2
      local verifier_body
      verifier_body="$(declare -f verify_linux_resource_cap)"
      cap_cmd=(
        "${cap_prefix[@]}"
        bash -euo pipefail -c "${verifier_body}; verify_linux_resource_cap \"\$1\" \"\$2\" \"\$3\"; shift 3; exec \"\$@\""
        _ "$expected_mem" "$expected_cpus" "$expected_vcpus"
        "${cap_cmd[@]}"
      )
    fi
  fi

  local cmd=()
  if [[ -n "${DATABASE_URL:-}" ]]; then
    cmd=("${cap_cmd[@]}")
  elif [[ -x "${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" ]]; then
    cmd=("${REPO_ROOT}/scripts/postgres/with-test-postgres.sh" -- "${cap_cmd[@]}")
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

  if [[ "$debug_mode" -eq 1 && "$release_mode" -eq 1 ]]; then
    echo "[clickbench] --debug and --release cannot be used together" >&2
    exit 2
  fi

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

  local requested_files="${CLICKBENCH_FILES:-}"
  if has_flag --files "${cli_args[@]}"; then
    requested_files="$(extract_flag_value --files "${cli_args[@]}" || true)"
  fi
  if [[ -n "${CLICKBENCH_DATA_DIR:-}" ]]; then
    export WYRD_CLICKBENCH_DATA_DIR="${CLICKBENCH_DATA_DIR}"
  elif [[ -z "${WYRD_CLICKBENCH_DATA_DIR:-}" ]]; then
    if [[ -z "$requested_files" || "$requested_files" == "100" ]]; then
      local default_data_dir="${HOME}/.cache/wyrd/clickbench/hits_single"
      if [[ ! -s "${default_data_dir}/hits.parquet" && -s "${REPO_ROOT}/../.cache/clickbench/hits_single/hits.parquet" ]]; then
        default_data_dir="$(cd "${REPO_ROOT}/../.cache/clickbench/hits_single" && pwd)"
      elif [[ ! -s "${default_data_dir}/hits.parquet" && -s "${REPO_ROOT}/../../.cache/clickbench/hits_single/hits.parquet" ]]; then
        default_data_dir="$(cd "${REPO_ROOT}/../../.cache/clickbench/hits_single" && pwd)"
      fi
      export WYRD_CLICKBENCH_DATA_DIR="${default_data_dir}"
    else
      export WYRD_CLICKBENCH_DATA_DIR="${HOME}/.cache/wyrd/clickbench/hits_partitioned"
    fi
  fi

  if is_falsy "${CLICKBENCH_DROP_CACHES:-auto}"; then
    export WYRD_CLICKBENCH_FLUSH_CACHES_CMD="none"
  elif [[ -z "${WYRD_CLICKBENCH_FLUSH_CACHES_CMD:-}" && -x "${SCRIPT_DIR}/flush-caches.sh" ]]; then
    export WYRD_CLICKBENCH_FLUSH_CACHES_CMD="${SCRIPT_DIR}/flush-caches.sh"
  fi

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
  run_capacity_logged "${all_args[@]}" || run_status=$?

  local is_official_run=1
  local effective_runs=""
  effective_runs="$(extract_flag_value --runs "${all_args[@]}" || echo "$DEFAULT_TRIES")"
  if [[ "$selected_mode" != "default" || "$is_load_only" -eq 1 || "$debug_mode" -eq 1 || "$release_mode" -eq 1 ]] \
    || [[ "$effective_runs" != "$DEFAULT_TRIES" ]] \
    || has_flag --shared-server "${all_args[@]}" \
    || has_flag --queries "${all_args[@]}" \
    || has_flag --family "${all_args[@]}" \
    || has_flag --reuse-state "${all_args[@]}" \
    || has_flag --tuned "${all_args[@]}" \
    || has_flag --allow-dirty "${all_args[@]}" \
    || is_falsy "${CLICKBENCH_DROP_CACHES:-auto}" \
    || [[ "${WYRD_CLICKBENCH_FLUSH_CACHES_CMD:-}" != "${SCRIPT_DIR}/flush-caches.sh" ]] \
    || ! ([[ -w /proc/sys/vm/drop_caches ]] || (command -v sudo >/dev/null 2>&1 && sudo -n test -w /proc/sys/vm/drop_caches 2>/dev/null)); then
    is_official_run=0
  elif has_flag --files "${all_args[@]}"; then
    local req_files=""
    req_files="$(extract_flag_value --files "${all_args[@]}" || true)"
    if [[ "$req_files" != "100" ]]; then
      is_official_run=0
    fi
  fi

  local result_json_path
  result_json_path="$(awk '/^result:[[:space:]]+/ { sub(/^result:[[:space:]]+/, ""); path=$0 } END { print path }' "$OUTPUT_LOG")"

  if [[ -n "$result_json_path" && -f "$result_json_path" ]]; then
    if [[ "$is_official_run" -eq 1 ]]; then
      if [[ "$run_status" -ne 0 ]]; then
        echo "[clickbench] warning: run exited with status ${run_status}; refusing to overwrite official machine results" >&2
      elif ! result_has_no_failures "$result_json_path"; then
        echo "[clickbench] warning: result contains query failures; refusing to overwrite official machine results" >&2
      else
        local machine machine_slug results_dir clickbench_json
        machine="$(detect_machine)"
        machine_slug="$(sanitize_filename "$machine")"
        if [[ -n "${CLICKBENCH_RESULTS_DIR:-}" ]]; then
          results_dir="${CLICKBENCH_RESULTS_DIR}"
          clickbench_json="${results_dir}/${machine_slug}.json"
        else
          results_dir="${SCRIPT_DIR}/results/$(date -u +%Y%m%d)"
          clickbench_json="${results_dir}/${machine_slug}.json"
        fi
        emit_clickbench_json "$result_json_path" "$clickbench_json" "$machine"
        echo "clickbench_json: ${clickbench_json}"
      fi
    elif [[ -n "${CLICKBENCH_RESULTS_DIR:-}" && "$selected_mode" == "default" && "$run_status" -eq 0 ]] && result_has_no_failures "$result_json_path"; then
      local machine machine_slug clickbench_json
      machine="$(detect_machine)"
      machine_slug="$(sanitize_filename "$machine")"
      clickbench_json="${CLICKBENCH_RESULTS_DIR}/${machine_slug}.json"
      emit_clickbench_json "$result_json_path" "$clickbench_json" "$machine"
      echo "clickbench_json: ${clickbench_json}"
    else
      echo "[clickbench] non-official or diagnostic run ('${selected_mode}'); preserving official machine results (not overwritten)" >&2
      echo "diagnostic_json: ${result_json_path}"
    fi
    if [[ -n "${WYRD_POST_BENCH_HOOK:-}" && -x "${WYRD_POST_BENCH_HOOK}" ]]; then
      "${WYRD_POST_BENCH_HOOK}" "$(dirname "$result_json_path")"
    fi
  fi

  exit "$run_status"
}

main "$@"
