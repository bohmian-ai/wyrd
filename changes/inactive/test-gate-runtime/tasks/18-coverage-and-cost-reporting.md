---
id: TASK-018
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-04, REQ-15]
depends_on: []
---

# Show what ran and where the time went

Extend the existing summaries in `.github/workflows/lints-test.yml` and `.github/workflows/nightly.yml`, the selector's reasons and the owning `mise.toml` runners. Use [workflow timing](../../../initiatives/test-gate-runtime/research/workflow.md#proof-of-an-hour), [counting rules](../../../initiatives/test-gate-runtime/research/workflow.md#what-was-scanned) and [review guidance](../../../initiatives/test-gate-runtime/research/monorepo.md#keep-growth-proportional-to-new-behavior). Keep evidence in existing reports and review entries. No new timing-based merge check or package quota.

## Acceptance

1. **Maintainer reviews a changed selection (REQ-03, REQ-15).** Start from lane ownership in `TESTING.md`, actual package and target declarations, shipped journeys and prior case identities corrected for reviewed replacements. Match these expectations against discovery and actual nextest, pytest and Vitest results by surface, package, target, case and environment. Use an actual ordinary and ignored selection. Distinguish duplicate execution from required platform or suite variants and from retries. Detect an omitted consumer even when every selected job is green. Exercise incomplete, skipped and failing reports. Retain diagnostics and the original failing status when a lane exits early.
2. **Reviewer evaluates new expense (REQ-04, REQ-15).** Use the [existing census](../../../initiatives/test-gate-runtime/research/inventory.csv) with the same file universe rules and counting conventions. Report additions, deletions, consolidations and parameter expansion separately from executions, actual server starts, retries and slowest cases per lane. Check a server started inside a helper is counted and a reference to a helper alone is not. In the existing review flow show the distinct regression and need for fresh setup for a new expensive case. Use a comparable prior report when available and label unavailable evidence. No pre-change timed run.
3. **Maintainer locates the final required finish (REQ-03).** From workflow and job timestamps plus runner output, expose queueing, tools and cache state, build, provisioning, execution, teardown, cache save and reporting where applicable. Include failures, cancellations and cleanup errors without leaking credentials. Distinguish elapsed time from total runner-minutes. Verify the longest required path can be identified even when jobs overlap.

Check real reports and job summaries from affected lanes, including failure paths. Use `mise run check:ci-selection` for selection and required-result regressions. The integrated timing task consumes these observations.
