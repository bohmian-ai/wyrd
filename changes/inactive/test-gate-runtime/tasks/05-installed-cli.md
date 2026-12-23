---
id: TASK-005
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-11, REQ-13]
depends_on: [TASK-004]
---

# Reuse the installed CLI environment and recording windows

Use TASK-004's verified embedded and unembedded inputs. Follow the [installed CLI design](../../../initiatives/test-gate-runtime/research/other.md#start-with-the-installed-cli) from `mise.toml` through `scripts/postgres/with-test-postgres.sh`, `scripts/check_ts_package.mjs` and `sdks/wyrd-sdk-python/tests/integration/test_local_development.py`. Preserve the installed CLI, wheel and packed Node entry points. Keep `ts:pack:check` usable independently.

## Acceptance

1. **Developer installs and reconnects (REQ-11, REQ-13).** Exercise the existing Rust selection in its own Postgres project and all ten explicit pytest invocations sequentially in a second project. Count two wrapper lifetimes and one clean packed install for the three TS consumers. Keep separate processes, empty owned databases from `UnmigratedDatabase`, fresh homes, ports, mailbox state and credentials. Observe CLI-driven migration, retained state on restart and both installer binary modes. Reorder independent invocations and fail a child mid-setup. Require nonzero status, no orphan resources or state transfer. Keep extra isolation where installation or cluster state is under test and document why.
2. **Developer starts the standalone examples (REQ-03).** Supply the actual `EXAMPLE_REPOS` checkouts at known revisions through `WYRD_EXAMPLES_DIR` in required local and CI runs. Exercise each repository's gateway configuration with fresh saved-settings clients. Check tenant convergence and no provider key in files or output. Missing checkouts, installed-only prerequisites or skipped Node children must fail the required selection. Do not replace them with synthetic example files.
3. **On-call readers observe a failure across restart (REQ-11).** Start the three actual dispatch programs from `examples/respond-to-a-failed-verification/` concurrently within each recording minute. Assert the real authenticated page, each reader's exit and output, and no leaked tokens. Restart once against retained state and repeat. Count two windows in place of six. A stale page, missing reader or bypassed scheduler fails. Terminate and reap all readers on timeout or failure.

Compare selected and executed identities with `mise run test:local-dev:journey`. Include `mise run ts:pack:check`, `mise run test:postgres:inventory`, `mise run py:format:check` and `mise run py:lints`. Keep independent deployments for separate writers.
