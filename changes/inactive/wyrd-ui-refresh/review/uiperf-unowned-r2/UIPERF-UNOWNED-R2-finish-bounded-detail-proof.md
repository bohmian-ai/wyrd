---
id: UIPERF-UNOWNED-R2
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
original_task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md
status: proposed
---

# Finish bounded detail loads and required proof

Opening a highly connected Prompt, Verifier or Agent must load a bounded
related page without first downloading the full reverse graph or waiting for
independent version history. Complete that existing performance promise and
supply the remaining Repository-policy measurement and Python gate results.

Reviewed base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d.
Reviewed candidate: f6d660ef23f6b7adf23f892394db78e2e770d0d3.
Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
Authority: approved revision 6 and the maintainer's 2026-11-26 scope ruling;
implementation-plan.md hard rule 2; original UNOWNED-2 bounded-related target;
r1 FIND-1 root-payload requirement; root/SDK AGENTS.md testing and Python gates.
Validated findings are defined in findings-validation.md in this directory:
FIND-UIPERF-UNOWNED-1, -4, -6 and -7.

## Corrections at the existing owners

1. FIND-1: finish the affected root/header read boundary. CardHeader still
   requests cards.get_by_ref before cards.related. The exact-read server owner
   calls inbound_relationships, whose fetch_all has no bound; hydration places
   the complete reverse graph in the root response. More than 1000 related
   Cards therefore still produce an unbounded root read even though the new
   related statement returns only 50 rows. Reuse the registry's bounded
   projection owner for this UI root/header path, preserving exact identity,
   required spec/status, visibility and error behavior. Preserve other callers'
   full-read semantics and keep all permitted related rows reachable through
   the existing continuation. Do not silently truncate the ordinary full-read
   contract, raise a cutoff or add another orchestration layer.
2. FIND-6: remove the host's independent version-history dependency. The
   detail route awaits all of CardHeader, including listVersions, before
   starting UsedBy, RunsOn or Agent Prompts. After the root succeeds, version
   history and the known related request can overlap. Reuse the existing
   request context and bounded concurrency mechanism. Preserve the root
   missing/denied gate: no dependent related request when the root is refused.
   The memoized root await inside panel loaders is not an additional HTTP
   request and does not need removal merely to satisfy this finding.
3. FIND-4: complete the explicitly added UNOWNED-6 Repository-policy proof.
   Viewing a non-selected version correctly uses status.repository's selected
   binding count and removes the second exact read. Its table row still says
   latency was not measured. Supply comparable before/after medians through
   the existing GitHub mock journey with HTTP counts, Card statement
   provenance and sequential waves. This is added scope, not a failure to
   supply r1's original related/Account measurements, which are now present.
   No production change is required solely to close this evidence gap.
4. FIND-7: run py:lints and py:typecheck against the corrected immutable
   candidate in a prepared environment. Record passing results and diagnose
   any actual failures. The review's default-cache and dependency-download
   failures occurred before checker execution; neither establishes a source
   defect. No production change is required solely for missing proof.

Affected consumers are the Card detail host and its existing loaders,
UsedBy/RunsOn/Agent Prompts, plus any shipped projection changed to avoid the
unbounded root. Repository policy already has the conventional production fix;
its remaining work is measurement. Preserve selected-version truthfulness,
one statement per related page, nested source bounds, exact pins, cursor
ordering, tenant/source visibility, cards:read and nonblocking audit behavior.

## Observable closure and focused verification

| Finding | Scenario and required observation | Cheapest sufficient proof |
|---|---|---|
| FIND-1 | A detail page with more than 1000 inbound sources returns bounded root/header and related payloads. First page has 50 rows; continuation reaches all permitted rows without artificial error rows or earlier-page replay. No per-row HTTP/SQL reads appear. Exact identity/status and hidden/missing-root behavior remain correct. | Extend the existing real UI detail journey through WyrdTestServer and repository Postgres; assert the actual root projection and per-page request budget. Retain production SQL statement/bound assertions at their owner. Exercise any changed shipped contract through its actual client journey rather than mocks alone. |
| FIND-6 | With an authorized root and the version-list response pending, the related request has started. With denied or absent root it has not started. Cursor and one-related-call pins remain true. | Existing UI page unit owner with deferred executor responses pins dependency order; existing focused real detail journey verifies behavior and updated measured waves/medians. Do not test wall-clock thresholds in unit tests. |
| FIND-4 | Open a non-selected Repository version while a selected version has bindings. Before/after runs use the same fixture and GitHub mock; record warm-up, five or other explicitly justified samples, median, actual HTTP counts, statement provenance and waves. | Existing functional measurement harness and Repository policy integration setup; update the original task table honestly. No new benchmark file, lane or framework. |
| FIND-7 | Python public exports and authored stubs pass Ruff/check_stubs and ty for the candidate consumed by downstream branches. | mise run py:lints and mise run py:typecheck, with exact result and candidate recorded. |

Discover existing commands in mise.toml and run them through mise. Keep the
focused SQL selector at queries::cards::lookup::pg_tests, and the existing UI
owners src/lib/ui-library.test.ts, ui-pages.test.ts and their integration files.
Use the repository Postgres wrapper for real dependencies. Confirm exact test
names after implementation and record exact focused selectors for every named
test, as AGENTS.md and TESTING.md require. Shared paging machinery is tested
once at its owner; do not duplicate every SQL case in every language. If a new
wire projection is necessary, keep wyrd-spec ownership, thin SDK projections,
typed WyrdError, rustdoc with Errors sections and codegen parity, with focused
journeys on each shipped surface.

Run applicable format/lint, UI and generated-output checks for changed files,
plus both mandatory Python gates. No full journey suite or broad gate is
requested for this bounded remediation. Required environment failures must be
reported honestly; absent mandatory proof cannot be represented as a pass.

## Preserved scope and return

FIND-3 and FIND-5 are closed and their assertions must remain intact.
FIND-2, UNOWNED-11 and the Verify-label part of UNOWNED-16 stay with
UIPERF-VERIFY; do not add a Verifier-label lookup. The version-list redesign
remains separately owned. No caches, materialized views, frameworks, synthetic
load, benchmark, expanded audit scope or unrelated refactor.

Return an immutable candidate and focused evidence for these four findings.
This task does not authorize implementation in the review checkout, commit,
push, merge or another review launch.
