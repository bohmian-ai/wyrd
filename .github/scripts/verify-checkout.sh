#!/usr/bin/env bash
# Verify that the current Git checkout HEAD matches the verified candidate SHA.
set -euo pipefail

expected="${1:-${WYRD_TESTED_SHA:-}}"
if [[ -z "$expected" ]]; then
  echo "checkout verification failed: expected candidate SHA is empty" >&2
  exit 2
fi

err_file="$(mktemp)"
trap 'rm -f "$err_file"' EXIT
actual="$(git -c "safe.directory=${PWD}" rev-parse --verify "HEAD^{commit}" 2>"$err_file" || true)"
if [[ -z "$actual" ]]; then
  git_err="$(tr '\n' ' ' < "$err_file" | sed 's/[[:space:]]*$//')"
  echo "checkout verification failed: unable to resolve HEAD commit (expected ${expected})${git_err:+: ${git_err}}" >&2
  exit 1
fi

if [[ "$actual" != "$expected" ]]; then
  echo "checkout verification failed: HEAD (${actual}) does not match verified candidate SHA (${expected})" >&2
  exit 1
fi
