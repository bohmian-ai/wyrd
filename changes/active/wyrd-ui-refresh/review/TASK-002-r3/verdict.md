# TASK-002 r3 verdict

FIX_REQUIRED

## Immutable subject and scope

Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-002-r3`.
Original base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Prior candidate: `c7cdcc3b736893402069b4e5d5ef276c9de4fc17`.
Remediation implementation: `3ed9e48794ecbd4eceb4860a9b487171f532a760`.
Reviewed candidate: `24d7c7118b0c1fa01ca0bb3a2ca81dc5d9503ae5`, detached HEAD.
Approved contract: SPEC-wyrd-ui-refresh revision 4.
Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
Prior records: `review/TASK-002-r2/` within this change packet, including
`TASK-002-R2-visible-descriptions-and-trend-identity.md`.

Reviewed `git diff c7cdcc3b7 3ed9e4879` and its affected consumers. The remaining
`3ed9e4879` to candidate difference contains only TASK-008 review records; source
is identical. The cumulative comparison remains available as
`git diff 7a875f1fb 24d7c7118`. This is a focused remediation review of FIND-3
and FIND-4 and fix-induced regressions. Unchanged r2 acceptance evidence is
carried forward; task-wide discovery was not restarted.

## Authority and independent assignments

Applied the maintainer-designated revised task-review skill at
`/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md`,
current user instructions, root AGENTS.md, SQL AGENTS.md, spec-driven development,
maintainer-style and Rust guidance, TESTING.md, wyrd-ui conventions, approved
spec revision 4 and mock, Card identity/list-summary authority in
`architecture/wyrd-design.md`, and Postgres tenant binding in
`architecture/wyrd-security-posture.md`. The maintainer's current
implementation-plan.md in the `wyrd-ui-refresh` worktree supplies the existing
Service-description ruling at lines 415–418 and conventional-UI proportionality
ruling at lines 482–487. The older task frontmatter and historical RED prose do
not supersede revision 4 or the revised review procedure.

One fresh remediation validator independently reviewed closure, changed source,
assertions, affected callers, SQL tenancy/kind/binding/validation and prior proof.
A second fresh reviewer independently checked the newly identified filter-length
failure and confirmed it before retention. The orchestrating role consolidated
their evidence; it did not validate its own finding. Additional discovery and
domain/invariant/system/repo/maintainer specialists were omitted: this extends an
existing filter resolver and chart renderer, with no new tenant capability,
persistent-data model, coordination protocol, recovery owner or broad tier change.
Actual SQL capability types and authorization paths were covered directly, not
inferred from a scanner. No selected reviewer or material boundary is missing.

Navigation map: `loadObserveOverview` produces exact identities from the three
listed signal populations; the Node executor calls the existing SDK Cards list;
ListCardsRequest parses the filter; the authorized registry reaches query_cards
through TenantConn, CardFieldResolver and the shared typed compiler; CardSummary
descriptions return to the Overview version line. Chart's TREND/style/marker
supplies plotted lines, markers and legends; existing non-trend consumers share
the renderer. Proof owners remain ui-pages.test.ts and
ui-library.integration.test.ts. CodeGraph was consulted before source tracing.

## Reconciled acceptance matrix

Rows retain existing requirement/scenario references; PASS applies to the scoped
claim. The retained finding and full source validation appear once in
`findings-validation.md`.

| Requirement / scenarios | Implementation / consumers | Assertions and evidence | Result |
| --- | --- | --- | --- |
| REQ-001/005, S04a: fifth trend identity | Chart.svelte TREND, style, marker and plot/legend sites | ui-pages.test.ts:1797–1821 checks all five dashes, shapes and stroked cross; recorded focused component run and ui:check | PASS; FIND-TASK-002-4 closed |
| REQ-001/005, S04a: visible exact Service descriptions past version history | observe.ts:1405–1411 exact identities; existing Card-list owner; Overview version line | Real seam registers 201 historical fast versions, then described fast/slow 1.0.0; ui-library.integration.test.ts:834–836 checks both descriptions and batches [5,2] | PASS for the original history-displacement case; FIND-3 remains open below |
| REQ-001/005/030, S04a: descriptions for supported listed populations | Same loader and native filter parser | Count-only chunking produces a 4,516-byte filter for 150 ordinary identities; parser accepts at most 4,096 bytes; existing short-name fixture does not exercise this | FAIL; FIND-TASK-002-3 |
| Card identity / SQL tenant rules: filter ownership, kind, binding and validation | CardFieldResolver static string expression; shared compiler; query_cards TenantConn; authenticated registry and route authorization | Existing AST/type validation and bound array compilation; new resolver test; kind/visible scopes remain conjunctive; no raw-pool path or interpolated values | PASS at shared filter owner; loader must respect its input limit |
| REQ-005, S01a/S01b/S02b: roots, exact percentiles, selected activity and independent source states | Unchanged overviewQueries/root/grouping owners | Carry forward r2 source-backed real-source, isolation and selection proof; recorded two seam tests and focused journeys remain applicable | PASS; FIND-1 and FIND-2 remain closed |
| REQ-005, S02a/S03a/S04a: URL context, drill-downs, saved copy and retry | Unchanged host, page, analytics and invalidateAll owners | Carry forward connected browser/copy/retry assertions; remediation records nine focused Observe/library journeys passing | PASS; FIND-5 remains closed |
| REQ-030: summary projection and validated role-name writer | Unchanged wire/Rust/Python/TypeScript projections and role writer | Carry forward r1/r2 SDK, codegen and sign-in evidence; remediation records codegen:check passing | PASS at unchanged boundary |
| Query audit / existing chart consumers / permanent-code rules | Five unchanged concurrent Bifrost reads; bounded dependent Card-list batch; non-trend marker modulo remains four | Updated unit read-request assertion; seam [5,2]; no new chart reads, telemetry SQL or saved-query change; prior source-backed non-trend and naming coverage retained | PASS structurally; Card request byte validity remains FIND-3; FIND-6 remains closed |

## Outcome and bounded correction

FIND-TASK-002-4 is closed. FIND-TASK-002-3 is not closed: exact filtering fixes
history displacement, but count-only batching violates the existing filter input
bound for ordinary supported identities. The independent focused validation is
CONFIRMED. No new finding ID or expanded product promise is introduced.

The next bounded scope is only the existing Overview description-request batching:
preserve exact identity filters while respecting both the existing request count
and encoded filter-byte limits. Preserve parser validation, tenant/kind/grant
scoping, missing/denied Card behavior, same-row description projection, five
concurrent Bifrost reads, and the closed trend correction. Do not increase the
parser limit, sweep histories, hydrate each row, add durable state or introduce a
lookup framework. Closure needs the focused existing real loader/registry seam
with the supported 150-Service population, all available descriptions, and
assertions that emitted requests fit both bounds. The precise scenario and runner
are recorded in findings-validation.md. No separate remediation file is created
because the current request permits only these two records.

This is the second unsuccessful remediation round. The original history-based
case is corrected; its replacement batching introduces the input-length failure.
The presentation correction is complete. This is an incomplete description fix
with a fix-induced regression, not an expanding expectation or a reason to
reopen unrelated Overview behavior. No spec revision is needed.

## Query waits and verification limits

The loader retains one concurrent batch of five Bifrost reads and then one
dependent batch of exact-version Card-list requests, each covering at most 200
distinct identities. At most 600 listed rows yield at most three requests in the
current count-based scheme. Empty results skip Cards. Those requests reuse the
existing authorized registry/Postgres wait; there is no per-row hydration,
additional telemetry query, chart query, Scribe/object-store/Vault wait or new
coordination wait. Byte-aware splitting may require more small requests without
changing that bounded dependency flow. No benchmark is requested for this UI.

The task's r2-remediation evidence records two resolver tests, six focused
component tests, two real-source Overview tests, ui:check with 167 tests,
codegen:check, format/lints, 23 Observe journeys and nine focused library/browser
journeys passing. Assertions were inspected; these passes do not cover the
ordinary longer-name population in FIND-3. The supplied r3 lint log ends `exit 0`.
`git diff --check c7cdcc3b7 24d7c7118` passed.

Independent execution attempts used the exact nextest selection
`test(=queries::cards::field_resolver::tests::name_version_in_compiles_to_one_bound_array)`,
the focused ui-pages selector `Overview|trend keys five`, and the real-source
Overview selector through the repository Postgres wrapper. All stopped before
launch because mise could not create its trusted-config symlink under
`/home/thorrester/.local/state/mise/` on the read-only filesystem, exit 1.
No independent runtime pass or assertion failure is claimed. Recorded runtime
evidence and source/assertion inspection were used as authorized. No independent
new screenshot comparison is claimed; the fifth-style closure uses direct
mock/source comparison, component assertions and recorded unchanged captures.

The known vala-sql usage.rs boundary-scanner red is outside this task and is
explicitly owned by the orchestrator; it does not count against TASK-002.

External input SHA-256: revised skill
`5f795b410fd4e33c46baa3ea975e53173e0ded3d9bd35bdbd5d3e7425d8b3961`;
supplied lint log
`39334af74699cb4958ce1a7ee9ddeb5ab1ea672d5ab92dfda530fa231446cc71`.

HEAD and tracked source remained unchanged. Only the two requested r3 review
records were written. No source/test edits, commits, pushes or Git configuration
changes occurred.
