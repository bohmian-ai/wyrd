#!/usr/bin/env bash
# Run every Bifrost test tier against the Postgres lifecycle owned by the caller.
set -uo pipefail

# Build shared prerequisites once so individual lanes do not re-run Cargo,
# maturin, pnpm install, or napi builds across separate `mise run` invocations.
prereqs=(
  build:server
  py:setup
  ts:install
)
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

for prereq in ts:build ts:build:testing; do
  printf '\n=== bifrost prereq: %s ===\n' "$prereq"
  if mise run --skip-deps "$prereq"; then
    :
  else
    status=$?
    printf '=== bifrost prereq: %s FAILED (exit %d) ===\n' "$prereq" "$status" >&2
    exit "$status"
  fi
done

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
