#!/usr/bin/env bash
# Run Bifrost test tiers against the Postgres lifecycle owned by the caller.
# Pass `--rust-only` to run only the Rust lanes and skip Python/TypeScript setup,
# builds, and journeys during development.
# Pass `--prepare-only` to build shared prerequisites before starting Postgres.
# Pass `--lanes-only` (or set WYRD_BIFROST_PREPARED=1) when prerequisites were
# already prepared ahead of the Postgres lifecycle.
set -uo pipefail

rust_only=0
prepare_only=0
lanes_only=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --rust-only)
      rust_only=1
      shift
      ;;
    --prepare-only)
      prepare_only=1
      shift
      ;;
    --lanes-only)
      lanes_only=1
      shift
      ;;
    *)
      printf 'run-bifrost-tests: unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

if (( prepare_only && lanes_only )); then
  printf 'run-bifrost-tests: --prepare-only and --lanes-only are mutually exclusive\n' >&2
  exit 2
fi

if [[ "${WYRD_BIFROST_PREPARED:-0}" == "1" && "$prepare_only" -eq 0 ]]; then
  lanes_only=1
fi

# Build shared prerequisites once so individual lanes do not re-run Cargo,
# pnpm install, or native SDK builds across separate `mise run` invocations.
if (( rust_only )); then
  prereqs=(
    build:server
  )
  skip_dep_prereqs=()
  lanes=(
    unit:rust
    integration:oracle
    integration:sql
    integration:server
    journey
  )
else
  prereqs=(
    build:server
    py:setup
    ts:install
  )
  skip_dep_prereqs=(
    ts:build:dev
    ts:build:testing
  )
  lanes=(
    unit:rust
    unit:typescript
    integration:oracle
    integration:sql
    integration:server
    journey
    journey:python
    journey:typescript
  )
fi

if (( ! lanes_only )); then
  for prereq in "${prereqs[@]}"; do
    printf '\n=== bifrost prereq: %s ===\n' "$prereq"
    if mise run "$prereq"; then
      :
    else
      status=$?
      printf '=== bifrost prereq: %s FAILED (exit %d) ===\n' "$prereq" "$status" >&2
      exit "$status"
    fi
  done

  if [[ ${#skip_dep_prereqs[@]} -gt 0 ]]; then
    for prereq in "${skip_dep_prereqs[@]}"; do
      printf '\n=== bifrost prereq: %s ===\n' "$prereq"
      if mise run --skip-deps "$prereq"; then
        :
      else
        status=$?
        printf '=== bifrost prereq: %s FAILED (exit %d) ===\n' "$prereq" "$status" >&2
        exit "$status"
      fi
    done
  fi
fi

if (( prepare_only )); then
  exit 0
fi

declare -a failed=()

for lane in "${lanes[@]}"; do
  printf '\n=== bifrost: %s ===\n' "$lane"
  task="test:bifrost:${lane}:inner"
  if mise run --skip-deps "$task"; then
    printf '=== bifrost: %s PASSED ===\n' "$lane"
  else
    status=$?
    printf '=== bifrost: %s FAILED (exit %d) ===\n' "$lane" "$status"
    failed+=("$lane")
  fi
done

printf '\n=== bifrost summary: %d/%d lanes passed ===\n' \
  "$(( ${#lanes[@]} - ${#failed[@]} ))" "${#lanes[@]}"

if [[ ${#failed[@]} -gt 0 ]]; then
  printf 'failed lanes: %s\n' "${failed[*]}"
  exit 1
fi
