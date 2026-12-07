#!/usr/bin/env bash
# Run every Bifrost tier-1 capability binary against the Postgres the caller
# already stood up, in one cargo-nextest invocation so binaries share journey
# slots and steal work across tails while `fail-fast = false` reports all
# failures together.
#
# Usage: bash scripts/run-bifrost-journeys.sh
# Exit:  0 when every capability passed, non-zero when any failed.
set -euo pipefail

exec cargo nextest run --locked \
  -p wyrd-client --test integration \
  -p wyrd-ai --test integration \
  -p wyrd-testing --test forge --test scribe --test oracle --test otlp --test server \
  -p wyrd-mcp --test mcp \
  -P journey --run-ignored=all \
  -E '(package(wyrd-client) & test(/^pg_bifrost_e2e::/)) | (package(wyrd-ai) & test(/^(observe_a_run|query_bifrost|query_coverage|otel_export|local_development|support_desk|verify_in_real_time|verifier_building_blocks|scheduled_drift_alerts_operator)::/) & not test(=local_development::cli_bootstrap_saved_config_connects)) | (package(wyrd-testing) & not test(=qualification::scribe_512_mib_physical_object_qualifies)) | package(wyrd-mcp)'
