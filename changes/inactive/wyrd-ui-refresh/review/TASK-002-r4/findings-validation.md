# TASK-002 r4 findings validation

Recommendation: PASS. FIND-TASK-002-3 is closed. No new blocking finding is retained.

## Immutable subject and procedure

Candidate: `ab185f4d2c3861b960a75a5a4eff27be326408ec`.
Prior candidate: `24d7c7118b0c1fa01ca0bb3a2ca81dc5d9503ae5`.
Original base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Contract: SPEC-wyrd-ui-refresh revision 4.
Task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.

This is an independent focused remediation validation of the TASK-002 hunks in
`git diff 24d7c7118 ab185f4d2`, the prior r3 verdict and findings validation, and
the task's r3 remediation evidence. Unchanged source-backed acceptance evidence
is carried forward; task-wide discovery was not restarted. The merged vala-sql
guard correction and other review records are outside this task's judgment.

Applied the maintainer-designated revised review skill from the
`wyrd-ui-refresh` worktree, current instructions, root AGENTS.md, spec-driven
development, maintainer style, TESTING.md, UI conventions, approved REQ-001/005/030,
and the Card-summary description authority at `architecture/wyrd-design.md:3315`.
The current implementation-plan's Service-description ruling and conventional-UI
proportionality ruling remain applicable. No nested UI AGENTS.md adds requirements.
CodeGraph was consulted before source tracing; a targeted test query did not
return the requested test, so the relevant test ranges were read directly.

## FIND-TASK-002-3 — CLOSED

Closure disposition: CONFIRMED. The prior count-only request construction is
replaced at its existing owner, `packages/ui/src/lib/observe.ts:1413–1426`.

The loader retains deduplicated exact `name@version` identities from the displayed
Services, logs and metrics. It serializes each identity with JSON.stringify and
measures that serialized value using TextEncoder. Each page begins with the
ASCII frame length of `name_version in []`; subsequent identities add their
UTF-8 byte length plus the two-byte comma/space separator. An identity joins an
existing page only when both the resulting filter is at most 4096 bytes and the
page has fewer than 200 identities. The final request uses those same serialized
values, so accounting matches the actual filter rather than an approximation of
raw name length. The parser still rejects only inputs greater than 4096 bytes at
`crates/wyrd-spec/src/query/parse.rs:15`; its guard is unchanged.

This corrects the concrete r3 failure: 150 ordinary exact identities no longer
become one rejected 4516-byte filter. Pages preserve identity order and coverage,
and each request's limit equals its identity count. Exact filters avoid history
displacement; `kind: Service`, prerelease handling and cursor behavior are
unchanged. All pages run in one dependent executor batch after the same five
Bifrost reads. Empty results skip Cards, unsuccessful Card results remain local
to descriptions, and successful results merge into the same exact-identity map
consumed by the Overview's description/version line at `+page@[tenantKey].svelte:284`.

The changed component assertion at `src/lib/ui-pages.test.ts:1873–1898` supplies
200 realistic worker identities plus the two existing log/metric identities.
It checks batches `[5, 3]`, every emitted filter's UTF-8 byte bound, each count
and limit, and the complete ordered union of all 202 identities. This directly
protects the failure mechanism and catches omitted identities while exercising
the real loader and host route. Existing adjacent assertions still cover the
short exact filter, displayed description/version fallback, section failures
and empty-load zero Card reads.

The real SDK/server/registry seam at `src/lib/ui-library.integration.test.ts:733–849`
now produces 202 listed identities with realistic worker names, forcing three
pages. It retains 201 historical fast versions and checks the exact available
fast/slow descriptions and batches `[5, 3]`. The task records both focused
Overview seam tests passing. This independently exercises the existing native
parser and registry consumer rather than replacing them with a mock.

Proof qualification: the seam declares described Cards for fast and slow only;
it does not assert described worker Cards on every later page, nor independently
assert that every later result is successful. The report therefore does not
claim that observation. Together, the per-page byte/count/identity assertions,
the real exact-description seam, the unchanged request executor and response
merge, and their recorded executions provide credible proof for this bounded
UI request-construction correction. Requiring another lookup framework or
runtime harness would add no necessary acceptance boundary.

## Affected paths and carried-forward coverage

The actual diff changes only the loader's page construction and its two test
fixtures/assertions within TASK-002 source. The shared parser, SDK forwarding,
CardFieldResolver, typed bound-array compiler, authenticated registry,
TenantConn and CardSummary projection are unchanged. Prior r3 source-backed
tenant/kind/visibility validation therefore remains applicable. Direct checks
retain the registry's `registry_tenant_conn(caller.data_tenant_id)` and
`query_cards` path, and the query's conjunctive kind/filter/visible predicates.
There is no new capability, raw-pool query, authorization bypass or wire shape.

The wait flow is still five concurrent telemetry reads followed by one batch of
bounded existing Card-list/registry reads. Byte splitting can increase page
count; it adds no per-row hydration, history sweep, telemetry read, cache,
durable state, Scribe/object-store/Vault wait or coordination owner. No benchmark
was requested or required for this UI review.

FIND-TASK-002-4 remains closed: neither Chart.svelte nor its five-style assertion
changed. Prior findings 1, 2, 5 and 6 remain closed under the r3 carried-forward
evidence for exact pooled latency, selected activity, context/drill-downs,
saved-dashboard copy, retry and permanent-code rules. SDK summary projections,
role validation, formatting and responsive proof are unaffected. No new material
defect justifies reopening an unchanged area. No separate specialist boundary is
needed for this local byte-accounting correction.

## Verification limits and convergence

The task's r3 remediation section records six focused Overview/trend component
tests, two real-source Overview seam tests, ui:check with 167 tests, and nine
focused Observe/UI journeys passing. Actual assertions were inspected; these
records are implementation evidence rather than independent rerun results.
The supplied `review-TASK-002-r4-lints.log` ends `exit 0`.
`git diff --check 24d7c7118 ab185f4d2` passes.

An independent attempt to run
`mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Overview|trend keys five'`
exited 1 before launch: mise could not create its trusted-config symlink under
`/home/thorrester/.local/state/mise/trusted-configs` on the read-only filesystem.
The orchestration record reports the same pre-launch limit for the focused
real-source Overview runner. No independent runtime pass, assertion failure or
new screenshot comparison is claimed. Source/assertion inspection and available
execution evidence are used as explicitly authorized.

The prior rounds' original history-displacement issue and its fix-induced
filter-length failure now converge at the same bounded owner. The final change
preserves exact-version lookup and respects the existing parser limit without
expanding product promises or introducing machinery. No retained blocker,
specification revision or further remediation task remains. HEAD stayed at the
candidate; only this validation record was written by this review role.
