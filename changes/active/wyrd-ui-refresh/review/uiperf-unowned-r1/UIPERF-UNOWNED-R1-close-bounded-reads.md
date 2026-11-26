---
id: UIPERF-UNOWNED-R1
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
original_task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md
status: proposed
---

# Complete the bounded read remediation and its proof

An engineer must be able to page related Cards without artificial error rows
and identify every readable Verifier in the visible execution list. Scoped
lookup must not disclose hidden referring Cards. Complete those existing
promises, then supply the missing MCP and latency evidence.

Reviewed base: `ea8f60ea19f586a800f8f8a9b4e098ac030947d3`.
Reviewed candidate: `a749d7b571dd830fde0ff65a31e956c5dd9c0e4d`.
Original audit: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/UNOWNED.md`.
Validated findings: FIND-UIPERF-UNOWNED-1 through FIND-UIPERF-UNOWNED-5,
defined in this directory's findings-validation.md.

## Corrections at the existing owners

1. **Bound and page related Cards** — FIND-UIPERF-UNOWNED-1, original -2.
   The batch helper slices at1000 and generates errors beyond it; root and
   nested inbound lists remain unpaged. Implement the original audit's bounded
   related-row projection and continuation in the registry contract/server/SQL
   owner, then consume it in UsedBy, RunsOn and Agent Prompts. Reuse Card
   visibility, exact identities and existing request/statement mechanisms.
   Bound both relationships and projected payload; do not merely batch more
   requests or raise the limit. Preserve ordinary lookup's combined1000-entry
   limit and stable error. Any public contract/projection change belongs in
   wyrd-spec and its shipped client surfaces, with required errors/rustdoc and
   generation. Implementation chooses private helpers and query shape.
2. **Label every displayed readable Verifier** — FIND-UIPERF-UNOWNED-2,
   original -11. Include visible-list UIDs with facet/chart UIDs in the matching
   bounded lookup, including continuation and refresh. Reuse existing support
   and label owners; preserve refusal fallback, distinct IDs and PR/activity
   behavior. Do not reopen the separately assigned list/discovery composition
   work or add per-row lookups.
3. **Filter inbound sources by the caller's Card visibility** —
   FIND-UIPERF-UNOWNED-3. Correct the reverse-source projection in
   `crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs`, where only target Cards
   currently receive the visibility predicate. Keep tenant RLS and the same
   single data statement; unreadable sources must not disclose kind/name/version/UID.
   Reuse the current visibility representation. Keep authorized source refs,
   deduplication and exact version semantics. Coordinate this with the relation
   bound so neither fix weakens the other.
4. **Supply missing performance proof** — FIND-UIPERF-UNOWNED-4. Extend the
   existing task's table with representative related-panel/Agent Prompt,
   Verify/PR/activity-label and Account Settings before/after medians against
   the base and corrected candidate. Record comparable fixtures, warm-up and
   sample methodology, actual HTTP counts, statement-count provenance and
   sequential waves. Explain any shared representative measurement explicitly.
   Measure the additional Verify label wave. Existing four measured flows
   remain usable where code/dependencies are unchanged. This gap alone calls
   for evidence, not production changes or a retained benchmark framework.
5. **Pin MCP lookup negative behavior** — FIND-UIPERF-UNOWNED-5. Extend the
   existing real MCP/Postgres journey in
   `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/github.rs`: over1000 must assert
   `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`; no Card read must assert
   `WYRD_PERMISSION_403_DENIED_RBAC`; scoped UID lookup must omit hidden Cards.
   Any generic transport error must fail these assertions. Preserve positive
   lookup/repositories tests. Production changes are needed only if those
   behavioral assertions reveal a defect.

## Observable closure and focused verification

| Finding / existing requirement | Scenario and expected observation | Narrowest proof and runner |
|---|---|---|
| -1 / UNOWNED-2 bounded related projection | More than1000 related Cards, duplicate edges, exact pins and a source with high inbound degree: first response and every continuation are bounded, no artificial cutoff error, all permitted rows reachable with constant per-page requests/statements. Include0/1/50/51 and scoped/missing sources without replaying earlier pages. | Owning SQL pg tests count actual statements and assert bounds/cursor results; focused real-server journey for any shipped new read contract; existing UI library/page tests plus a focused real UI journey assert the consumed continuation and HTTP budget. |
| -2 / UNOWNED-11 complete matching labels | At least12 in-range Verifiers; newest visible row's Verifier is outside top11 facet values/top3 chart series. It is named on initial load, relevant continuation and refresh. Exact lookup set includes displayed IDs, deduplicates overlaps and excludes unrelated Cards. Denied Cards remain unnamed. | Existing Verify UI unit and real-server integration owners; pin actual request body and HTTP count in the journey, not only a rendered label. Preserve PR/activity label regressions. |
| -3 / resource visibility and lookup contract | Readable Prompt with hidden referring Agent; Prompt-only reader cannot see Agent identity through inbound refs or direct lookup. Family/exact-scoped and authorized readers receive only their permitted sources. Cross-tenant lookups remain omitted. | Existing Rust real-server principal_roles journey and SQL scope tests; cover affected shipped representations in existing language/MCP journeys rather than emulating runtimes in Rust. Pin one SQL statement and authorized inbound behavior. |
| -4 / mandatory performance evidence | Comparable base/corrected-candidate fixtures for missing representative flows with measured medians and actual request/statement/wave budgets. Table matches the assertions and does not claim every path was measured when only one representative was. | Focused functional harness measurements; update original task evidence. No synthetic host load, cache, materialized view, benchmark lane or new framework. |
| -5 / MCP cards:read,1000-entry error and scoped lookup | Real MCP client observes exact limit and RBAC codes, readable UID result and hidden UID omission. Unrelated transport/tool errors cannot satisfy the assertions. | Existing wyrd-mcp github journey through WyrdTestServer and repository Postgres. |

Discover the owning tasks in mise.toml. Run commands through mise with the
repository Postgres wrapper where required, using exact confirmed selectors
for every named test. Existing SQL owner selection is
`queries::cards::lookup::pg_tests`; existing Rust journey owners are
`principal_roles` and `repository_declaration`; existing MCP owner is the
github journey; existing UI owners are ui-library/ui-pages unit and integration
files. Use the corresponding existing Python and TypeScript integration owners
for any changed shipped contracts. Do not run full journey suites or a broad
gate solely for this bounded remediation.

Run applicable formatting/lints, UI checks and contract regeneration/parity;
include Python authored-stub/type checks and TypeScript declarations when those
surfaces change. Record exact candidate-bound commands/results and material
environment limits. Reuse existing indexes and tenant capabilities; if a new
migration is necessary, follow approved-contract authority rather than editing
an applied migration. Preserve cards:read authorization and nonblocking audit,
tenant isolation, selected Repository version/readiness semantics and cursor
totals, inventory cursor behavior and request-local profile sharing.

## Non-goals and return

No caches, materialized views, new generic frameworks, per-row reads, batching
loops hidden behind one endpoint, expanded audit scope or unrelated refactors.
All reassigned UNOWNED findings remain outside this task. Declared Repository
Card status metadata remains readable under its existing Card grant; do not
implement the rejected connection-permission proposal.

Update the original task's closure/evidence section without rewriting historical
results. Return a new immutable candidate and focused proof for these five
findings for maintainer-initiated remediation review. This task does not
authorize commit, push, source changes in the review checkout, or final change
completion.
