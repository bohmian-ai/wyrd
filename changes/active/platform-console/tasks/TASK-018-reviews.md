---
id: TASK-018
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [WF-3, REG-2, Q-4, ADM-1, AC-4]
depends_on: [TASK-013]
---

# Connect a Repository and inspect two reviews of one head

Reuse 013’s Repository selection, `GithubConnections`, extraction, retained membership and 004’s execution reader. Supply real GitHub integration state and links to 025. Keep the authored judgment with its execution.

**[Focused proof](README.md#focused-checks)** — Focus `server_registry/pg_github_*` and Board with `GithubAppMock`. Retain incremental extraction, denied membership and delivery evidence. Measure history, member, report and feedback separately under WF-3.

## Acceptance

1. **WF-3, Q-4** — Install, select and register a Repository. Distinguish readiness and active version. Extract real changes and preview authorized executions across versions with one filtered page.

2. **WF-3** — Review one head twice with admitted and refused Verifiers. Check order and cursors, latest versus pinned loads, empty history, independent continuation, scope changes, refresh and Back. Follow Verify and execution links to the admitting generation.

3. **WF-3, ADM-1** — Inspect retained context, steps, source, findings, suggestions and selected feedback. Exercise incomplete and zero-finding reports, advisory and enforced judgments independently of completion. Deny identifiers, counts and content outside recorded scope in raw responses.

## Candidate evidence (base `e08e54fa1`)

No migration. Two new reads, HTTP and console only: `POST …/verification/reviews/search` lists reviews for a time range or for one pull request, and `POST …/verification/reviews/members` pages one exact review. New SPA paths: `/pulls/{host}/{repositoryId}/{number}`, `/repositories`, `/repositories/declare/{repositoryId}` and `/settings/integrations`.

Browser journeys are in `tests/board.integration.test.ts`. The review journeys use their own Wyrd server (`server_platform/board_reviews.rs`): a policy of 51 Verifiers, five of them admitted, reviews one head twice. The first review runs under the real Verifier runtime. The server then restarts without a runtime, so the second review stays queued and cancels the approval the first left waiting.

1. **Connect and register** — `Repositories connect through GitHub to a declared Card`. The browser installs the App through the GitHub mock. A reachable repository starts without a Card, then has a selected version with no binding, then a ready one. A Repository Card's page previews executions with one repository-filtered search. Source extraction is checked by the finding excerpts in item 3 and by `pg_github_pull_request_extraction`.
2. **Two reviews of one head** — `Reviews page the latest and a pinned set of Verifiers`, `Reviews open a pinned report and return to the latest`, `Reviews open from Verify and an execution at the admitting set`. Order and membership are compared with the recorded Bifrost rows. Paging moves only its own section, Refresh rereads each section once, First page, Follow latest and Back read nothing, and an unreviewed pull request asks for no Verifiers. A cancelled and a queued execution each open the review that admitted them.
3. **Reports and refusals** — `Reviews keep completed reports, feedback and Verify in agreement`, `Reviews deny a Repository outside the reader's scope`. Covers marked retained source, the suggested change, one feedback read per opened finding, and one save that survives a reload. An advisory requirement passes beside a critical finding, and an enforced one fails on findings. An incomplete report fails with none, and a complete empty one passes. A reader of another Repository receives no identifier, count or content in any response body.

`pg_github_pull_requests::typed_review_reads_keep_each_review_apart_within_budget` covers history cursors, foreign and malformed cursors, page bounds and four restricted callers at the HTTP boundary.

**Read budget** — the list and the history each cost one request and one Bifrost statement. A member page costs one request and at most three statements, and two when no judgment exists. The same test pins these at 1 and 50 rows with no Card or product metadata statement once warm. `pg_verify_search::verify_statements_bound_every_scan_and_sort` checks the plans. A report is one details read, and feedback one read per opened finding.

**Hot paths** — no wait on PostgreSQL, Scribe, object storage or Vault is added or moved.

**Repository preview** — executions record the Card name, not the GitHub name, so the preview filters by Card name; the journey uses `acme/policy` against Card `policy`. A repository-filtered Verify page now also joins the review columns, still in one Bifrost statement, so each row links to the review that admitted it. Verifier names come from the existing `include_labels` batch, one lookup per page whatever its size.

**Differences from the studies**

- GitHub's callback answers with JSON, the contract `connect-github.mdx` documents. The page therefore opens GitHub in a new tab and offers Refresh.
- The study's GitHub delivery tab is not built. WF-3 does not ask for it on this page; the execution read already carries the delivery outcome.

**Checks**

| Command | Result |
|---|---|
| `mise run dev:journey server_registry 'test(pg_github_)'` | 73 passed |
| `mise run dev:journey server_verification 'test(verify_)'` | 2 passed |
| `mise run dev:journey server_transport 'test(openapi)'` | passed |
| `mise run dev:test wyrd-server 'test(/http::spa::/)'` | 5 passed |
| `mise run dev:lint <crate>` for `wyrd-spec`, `wyrd-server-analytics`, `wyrd-server-verification`, `wyrd-server`, `wyrd-testing` | passed |
| `WYRD_REQUIRE_SPA=1 mise exec -- cargo clippy --locked -p wyrd-testing --test server_platform --test server_registry --test server_transport --test server_verification --no-deps -- -D warnings` | passed |
| `mise run codegen:check`, `mise run ui:check`, `mise run fmt:check` | passed |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_BOARD_SUITE=account 'WYRD_UI_BOARD_FILTER=^(Repositories\|Reviews\|Registry exact\|Gateway pages) ?' mise run test:board:ui` | 8 passed |

### Review round 1 corrections (on `3efb0a64b`)

1. **Refresh with a newer review.** Following the latest, Refresh reads the history first and then only the latest review's Verifiers. A choice made inside a review now names that review in the URL (`latest=` while following), so a cursor, open Verifier or report from an earlier review is dropped, including from a saved address. `Reviews follow a newer review under another policy version` admits a third review while the second page is open: one history read, one member read, and an empty query string.
2. **Stale directory.** Refresh on Integrations, Check again on the declare page and Disconnect invalidate every cached repository list. The connection journey now moves through console links with no reload.
3. **Member 51.** The members read takes an optional `execution_id` and answers with the page holding it, in the same single membership statement. It excludes `cursor`, and an unknown or unreadable execution opens the first page. Execution and Repository preview links use it. The journey opens member 51 from its execution in one read; `typed_review_reads_keep_each_review_apart_within_budget` compares located pages with cursor pages and holds the statement budget at 1 and 50 rows, and the plan test covers the statement.
4. **Cross-version preview.** The same new journey reviews under `policy@1.2.0` after `1.1.0`. Opened from either version, the preview links equal the eight newest recorded executions: three of `1.2.0` and five of `1.1.0`.

| Command | Result |
|---|---|
| `mise run dev:journey server_verification 'test(verify_statements_bound_every_scan_and_sort)'` | passed |
| `mise run dev:journey server_registry 'test(typed_review_reads_keep_each_review_apart_within_budget)'` | passed |
| `mise run dev:lint wyrd-spec`, `mise run dev:lint wyrd-server-verification` | passed |
| `WYRD_REQUIRE_SPA=1 mise exec -- cargo clippy --locked -p wyrd-testing --test server_platform --test server_registry --test server_verification --no-deps -- -D warnings` | passed |
| `mise run codegen:check`, `mise run ui:check`, `mise run fmt:check` | passed |
| `flock /tmp/wyrd-identity-providers.lock env WYRD_UI_BOARD_SUITE=account 'WYRD_UI_BOARD_FILTER=^(Repositories\|Reviews) ?' mise run test:board:ui` | 7 passed |

### Review round 2 correction (on `e7eb13095`)

**Member lookup measured at one size.** `typed_review_reads_keep_each_review_apart_within_budget` now locates the first member at limits 1 and 50, which returns 1 and 50 rows for three statements each. The member-51 case stays, at one row and two statements. Every budget case asserts how many rows it returned. That also exposed the history case, whose pull request had only two reviews; it now reads one with 51.

| Command | Result |
|---|---|
| `mise run dev:journey server_registry 'test(typed_review_reads_keep_each_review_apart_within_budget)'` | passed |
| `WYRD_REQUIRE_SPA=1 mise exec -- cargo clippy --locked -p wyrd-testing --test server_registry --no-deps -- -D warnings` | passed |
| `mise run fmt:check` | passed |
