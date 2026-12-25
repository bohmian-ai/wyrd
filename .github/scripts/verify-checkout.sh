#!/usr/bin/env bash
# Verify that the current Git checkout HEAD matches the verified candidate SHA.
set -euo pipefail

expected="${1:-${WYRD_TESTED_SHA:-}}"
if [[ -z "$expected" ]]; then
  echo "checkout verification failed: expected candidate SHA is empty" >&2
  exit 2
fi

actual="$(git rev-parse --verify "HEAD^{commit}" 2>/dev/null || true)"
if [[ -z "$actual" ]]; then
  echo "checkout verification failed: unable to resolve HEAD commit (expected ${expected})" >&2
  exit 1
fi

if [[ "$actual" != "$expected" ]]; then
  echo "checkout verification failed: HEAD (${actual}) does not match verified candidate SHA (${expected})" >&2
  exit 1
fi
