---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 5
requirements: [WF-1, WF-2, WF-3, REG-2, VIS-1, AC-4, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-006]
---

# Configure notifications and review a pull request

Use 005’s existing scheduler, dispatch and destination APIs, 006’s versioned Card views and 004’s investigation pages. Start from the selected binding. Follow the [multi-step review](../design/new_style/review-workflow/review.md). Register the notification and GitHub routes in the 003B shell. Do not require the later Settings overview.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

Own `spa/features/{repositories,review,delivery}/`. Restore [007’s transfers](../acceptance.md#browser-assertion-transfer) through B, importing 004’s execution options and return state and 006’s exact Card identity. Check latest and pinned member continuation separately.

## Acceptance in delivery order

### 1. Configure and test a destination (WF-1/2)

Extend `crates/wyrd/wyrd-server-platform/src/operators/{service.rs::OperatorConnectionControl,routes.rs}`, `crates/wyrd/wyrd-server-auth/src/operators.rs` and workspace settings. Test `pg_operator_connection_routes.rs` and B with independent connection use, destination write and invoke grants. Reject wrong workspace, disabled, incompatible, disallowed origin, in-use deletion and rate excess.

From draft and saved configurations confirm target and real-page warning. Observe synthetic Slack confirmation, PagerDuty acceptance, ambiguous timeout and separate authorized history. Inspect the outbound body and read back config, bindings and executions. No draft save, verification content, execution or automatic resend.

Retain E’s `pg_operator_connection_routes::admin_manages_redacted_encrypted_connections` proof of redacted connection lifecycle.

From the selected Card, edit one binding and verify the new digest, unchanged sibling and prior version after reload. Reuse 005’s partial delivery fixture. Open history, page outcomes and inspect a retry after a destination change. Compare targets, current permissions, redaction, sibling visibility and provenance with the retained records. Count the directory batch and each selected read separately.

### 2. Review a commit twice (WF-3)

Use `wyrd-testing/src/github.rs::GithubAppMock` through `crates/wyrd/wyrd-server-github/src/{connections.rs::GithubConnections,extraction.rs}` and `crates/wyrd/wyrd-server-verification/src/{github_pull_requests,github_delivery}.rs`. Drive `pg_github_{connection,pull_requests,pull_request_extraction,delivery}.rs` and B from installation and selection through local declaration, readiness and real extraction. In `spa/features/repositories/` and Review distinguish selected versus active version, preview across versions via 004, then open `/t/:tenantKey/pulls`.

Verify 30-day, newest-first, 50-row paging and distinct generations for identical heads with multiple admitted and refused Verifiers. Count one list statement, one history and up to three dependent member statements, no empty fan-out. Compare pinned parallel loads with latest dependent loads, page one section, refresh, change scope, restore fresh history and close without fetches.

Retain E’s `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership` checks of current and historical membership and denied counts. R checks distinct admissions on one head and follows three generations through six members. The pre-002 baseline leaked all three generations to table-only and sibling-family readers. Repeat 002’s denial checks on the new reads. The authorized reader sees all seeded generations. Neither restricted reader nor a foreign tenant can retrieve their identifiers, counts, members, reports or feedback.

### 3. Explain the review (WF-3)

Follow each selected member into 004’s exact graph, step, invocation and report. Compare extracted context and highlighted source lines to the fixture commit. Exercise incomplete reports, findings by file, severity and search, suggestions, selected feedback only, direct links, narrow navigation and return. Assert completed delivery of a review with findings, independently recorded judgment and zero-finding case.

Compare advisory and authored enforcement policies. No inferred verdict, aggregate verdict or new merge switch. Repeat as Card-only, execution-only, unrelated tenant and platform operator. Verify denials in the HTTP response itself.

Retain E’s `pg_github_pull_request_extraction::successive_heads_extract_the_full_then_the_incremental_change` proof of full and incremental extraction from mock commits.

Extend `tests/board.integration.test.ts` for Verify → Card → review and review → execution, exact Verifier version, admitting generation, explicit report and fresh history reuse. Reassert exact selected identities and return state through all linked pages.

## Completion

An authorized reviewer follows a real mock commit from installation through distinct reviews, evidence and findings. Denied users cannot see the same history. Provide working GitHub state and notification links to Settings.
