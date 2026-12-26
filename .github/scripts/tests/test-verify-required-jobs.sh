#!/usr/bin/env bash
# Self-tests for .github/scripts/verify-required-jobs.sh and verify_required_jobs.py.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VERIFY="$SCRIPT_DIR/../verify-required-jobs.sh"

# Empty invocation must fail with a usage diagnostic.
if bash "$VERIFY" > /dev/null 2>&1; then
  echo "FAIL no results must fail" >&2
  exit 1
fi
echo "OK  no results fails with usage"

exec python3 "$SCRIPT_DIR/test_verify_required_jobs.py"
