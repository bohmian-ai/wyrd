---
id: TASK-004
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-13]
depends_on: []
---

# Prepare compatible tools and artifacts once per checkout

Follow [locked setup and execution](../../../initiatives/test-gate-runtime/research/workflow.md#time-evidence) and [SDK build inputs](../../../initiatives/test-gate-runtime/research/sdks.md#eliminate-repeated-work-first). Repair the generated `mise.lock` and referenced pnpm assets through their owner. Trace `.github/actions/setup-rust-ci/action.yml` used in `.github/workflows/{lints-test,nightly}.yml` into `mise.toml` prerequisite edges. Reuse compatible builds within a checkout. Preserve standalone entry points and serialize all Cargo work sharing a checkout or target directory.

## Acceptance

1. **A fresh worker provisions the locked toolchain (REQ-13).** Exercise the CI setup with an empty tool cache on supported runners, including the failed Linux CMake and pnpm inputs. Check actual checksum verification and sidecar availability. A missing or mismatched required asset must fail setup. A warm developer cache cannot establish success.
2. **A developer runs several consumers together and alone (REQ-03, REQ-13).** Trace server, Python testing wheel, native TS addons, SPA and Chromium preparation across identity, board, local development and SDK consumers. Compare actual invocations, queueing, setup, peak connections and cleanup. Preserve clean package checks and distinct wheel contents. Guard TS distribution rewrites and the embedded and unembedded server builds from other readers. Verify each binary through its consuming journey. On cache hits observe the actual tests. On setup failure propagate the cause and skip invalid consumption.
3. **Browser suites share compatible preparation (REQ-13).** Check `scripts/identity/with-identity-providers.sh` and `test:identity:journey`, `test:identity:ui` and `test:board:ui` sequentially. Keep fixed ports exclusive, database, mail and browser state independent and standalone protocol runs browser-free. Retain separate setup if users, sessions or policy leak. Reap processes after a failing suite. Preserve all existing worker and nextest limits.

Use `mise run test:identity:journey`, `mise run test:identity:ui`, `mise run test:board:ui`, `mise run ts:pack:check`, `mise run check:py-wheel-no-testing`, `mise run check:ci-selection` and affected SDK build and integration tasks. Verify both workflows use the corrected inputs. Do not change signing, packaging or release contracts.
