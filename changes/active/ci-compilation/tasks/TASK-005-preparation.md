---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-003, REQ-004, REQ-006, REQ-007]
depends_on: [TASK-001]
---

# Share compatible preparation without stale outputs

A contributor running selected lanes together pays for compatible setup
once and still gets the right server, assets and per-lane results.
001 supplies the scoped worker consumer. Keep lifecycle and output safety
together because deduplicating setup can silently reuse incompatible builds.

## Ownership and limits

Trace [mise dependencies](../../../../mise.toml) and separate calls from
[ci_report.py](../../../../.github/scripts/ci_report.py) in PR and nightly
jobs. Reuse setup-rust-ci, ui:build:spa, build:server and existing lane
bodies. Remove duplicate work in impl:warm:server only after confirming equivalent
inputs and caller behavior.
Preserve the first launch and independent standalone setup. Include locked
tool preparation and other compatible repeats across selected lanes.

Keep Cargo freshness, the existing target directory, disk cleanup and
resource limits. Retain separate services, databases and migrations.
No new cache backend, cross-job archive, mutable fixture sharing or global
barrier between independent jobs.

## Acceptance

1. **Local and combined · REQ-003/007.** Run `mise run test:identity:ui`
   and `mise run test:board:ui` independently and together through the
   real job lane loop. Use repository Postgres, provider services, embedded
   SPA and Chromium. Count frozen installs, browser preparation, SPA and
   worker builds and first launches per compatible configuration.
   Distinguish full Chromium from shell requirements. Compare actual core,
   provider and other identity outcomes with standalone case records.
   Compare fixture counts, peak connections and cleanup. Repeated setup,
   shared state or a missing mode fails proof. Credit selected image CI
   for unchanged container coverage.
2. **Failure and retry · REQ-003/004.** Fail a required preparation in
   the combined path. Check nonzero status, affected consumers never
   starting, accurate lane records and cleanup. Restore current inputs
   and retry. Stale success must not bypass preparation.
3. **Reuse · REQ-004.** Exercise embedded, unembedded and embedded server
   consumers in sequence on shared outputs, changing SPA content before
   the last build. Observe served assets or absence and actual worker
   execution. Use build:server and the unembedded dev:journey path.
   Hold the embedded lane consumer open and request a conflicting build
   through standalone `mise run dev:journey -- server_registry` on the same
   checkout or target. Use incompatible feature or flag inputs. Two calls
   through ci_report.py alone would miss a standalone bypass. Observe admission,
   Cargo intervals and writes through consumer completion. No concurrent
   Cargo execution, early overwrite or reuse of incompatible output.
   Confirm the waiting journey proceeds with its intended worker after
   release. Use controlled coordination, never concurrent manual Cargo commands.
4. **Selected CI · REQ-004/006.** Compare real cold and cache-hit job
   evidence for locked setup, current binaries and executed journeys.
   Reuse check:ci-selection for one successful writer per compatible key
   and backend, PR scope and disk handling where covered. Inspect actual
   cache steps for any gaps. Keep nightly and full shard obligations.
   Report starts and elapsed costs separately for integrated comparison.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
