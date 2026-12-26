#!/usr/bin/env bash
# Aggregates and reconciles required CI job results against the effective plan
# and the workflow run's paginated Actions job records.
set -euo pipefail

exec python3 "$(dirname "${BASH_SOURCE[0]}")/verify_required_jobs.py" "$@"
