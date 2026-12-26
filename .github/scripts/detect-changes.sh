#!/usr/bin/env bash
# Verifies the candidate commit (on pull_request events), lists the files a
# change touches, and hands them to select-ci.py, which classifies them into
# verification lanes, SDK/image matrices, and the single effective CI plan.
set -euo pipefail

base="${1:-${WYRD_CHANGE_BASE:-}}"
head="${2:-${WYRD_CHANGE_HEAD:-}}"
event_name="${WYRD_EVENT_NAME:-${GITHUB_EVENT_NAME:-}}"
merge_sha="${WYRD_MERGE_SHA:-}"

resolve_commit() {
  local label="$1"
  local ref="$2"
  local resolved=""
  if ! resolved="$(git rev-parse --verify "${ref}^{commit}" 2>/dev/null)"; then
    echo "candidate verification failed: ${label} commit '${ref}' does not exist" >&2
    exit 1
  fi
  printf '%s' "$resolved"
}

tmp_changed_files=""
cleanup() {
  if [[ -n "$tmp_changed_files" ]]; then
    rm -f "$tmp_changed_files"
  fi
}
trap cleanup EXIT

# WYRD_CHANGED_FILES names a prepared file list so the self-tests can classify
# fixed scenarios without constructing commits.
select_args=()
if [[ -n "${WYRD_CHANGED_FILES:-}" ]]; then
  changed_files="$WYRD_CHANGED_FILES"
  change_base="$base"
  change_head="$head"
  tested_sha="${merge_sha:-${GITHUB_SHA:-$head}}"
  if [[ -z "$event_name" ]]; then
    event_name="pull_request"
  fi
else
  tmp_changed_files="$(mktemp "${RUNNER_TEMP:-/tmp}/wyrd-changed-files.XXXXXX")"
  changed_files="$tmp_changed_files"
  if [[ -z "$base" || -z "$head" ]]; then
    echo "base and head SHAs are required" >&2
    echo "usage: $0 <base-sha> <head-sha>" >&2
    echo "or set WYRD_CHANGE_BASE and WYRD_CHANGE_HEAD" >&2
    exit 2
  fi

  if [[ "$event_name" == "pull_request" ]]; then
    expected_merge="${merge_sha:-${GITHUB_SHA:-}}"
    if [[ -z "$expected_merge" ]]; then
      echo "candidate verification failed: event merge SHA (WYRD_MERGE_SHA or GITHUB_SHA) is required for pull_request" >&2
      exit 2
    fi
    resolved_base="$(resolve_commit "event base" "$base")"
    resolved_head="$(resolve_commit "event reviewed head" "$head")"
    resolved_merge="$(resolve_commit "event merge" "$expected_merge")"
    checkout_head="$(resolve_commit "checkout HEAD" "HEAD")"

    if [[ "$checkout_head" != "$resolved_merge" ]]; then
      echo "candidate verification failed: checkout HEAD (${checkout_head}) does not match event merge SHA (${resolved_merge})" >&2
      exit 1
    fi

    read -ra parents <<< "$(git rev-list --parents -n 1 HEAD)"
    parent_count=$(( ${#parents[@]} - 1 ))
    if (( parent_count != 2 )); then
      echo "candidate verification failed: checkout HEAD (${checkout_head}) has ${parent_count} parent(s), expected exactly 2 (base ${resolved_base}, reviewed head ${resolved_head})" >&2
      exit 1
    fi
    if [[ "${parents[1]}" != "$resolved_base" || "${parents[2]}" != "$resolved_head" ]]; then
      echo "candidate verification failed: checkout HEAD (${checkout_head}) parents (${parents[1]}, ${parents[2]}) do not match expected ordered parents (base ${resolved_base}, reviewed head ${resolved_head})" >&2
      exit 1
    fi

    change_base="$resolved_base"
    change_head="$resolved_head"
    tested_sha="$checkout_head"
    # Compare base to the verified merge commit so unrelated trunk edits are
    # excluded while merge-specific edits and both sides of renames remain.
    # -z emits exact, unquoted NUL-delimited paths (preserving UTF-8 and spaces).
    git diff -z --no-renames --name-only "$resolved_base" "$checkout_head" > "$changed_files"
    select_args=(--null)
  else
    if [[ -z "$event_name" ]]; then
      event_name="push"
    fi
    resolved_head="$(resolve_commit "head" "$head")"
    change_head="$resolved_head"
    tested_sha="$resolved_head"
    if [[ "$base" =~ ^0+$ ]]; then
      change_base="$base"
      git ls-tree -r -z --name-only "$resolved_head" > "$changed_files"
      select_args=(--null)
    else
      resolved_base="$(resolve_commit "base" "$base")"
      change_base="$resolved_base"
      # --no-renames lists both sides of a rename so the old path's owner is
      # selected too; -z preserves exact unquoted paths.
      git diff -z --no-renames --name-only "$resolved_base" "$resolved_head" > "$changed_files"
      select_args=(--null)
    fi
  fi
fi

export WYRD_EVENT_NAME="$event_name"
export WYRD_CHANGE_BASE="$change_base"
export WYRD_CHANGE_HEAD="$change_head"
export WYRD_TESTED_SHA="$tested_sha"

python3 "$(dirname "${BASH_SOURCE[0]}")/select-ci.py" "${select_args[@]}" "$changed_files"
