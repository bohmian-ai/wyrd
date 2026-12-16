# CLOSE-002 r2 independent findings validation

## Subject and method

Reviewed candidate `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c` against prior
candidate `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`, with cumulative base
`40fbc7387d50c9bb1c5e9a9369b3079623f65acc`. The approved contract is
`SPEC-wyrd-ui-refresh` revision 7; the original task is
`tasks/CLOSE-002-observe-verify-reconciliation.md`. Prior finding definitions,
verdict, navigation map and remediation evidence remain in `../CLOSE-002-r1/`.

This fresh validator inspected the complete remediation diff and affected
callers, producers, consumers and assertions, using CodeGraph before source
tracing. Root AGENTS.md, spec-driven development, maintainer style, TESTING.md,
wyrd-ui skill and brand rules, the approved spec and task, Traces and Metrics
page owners, and the Bifrost managed-schema/rebuild authority govern this
assessment. There are no narrower AGENTS.md files in the changed directories.
Uncommitted CLOSE-003 design drafts and prior review records are outside the
committed implementation subject. No implementation code was modified.

## Prior findings

### FIND-CLOSE-002-1 — CLOSED

The three trace-total presentation sites in Observe's layout now prefix
`totals.traces` / `totals.errorTraces` with `≈`; the list-bar count also has
`title="Estimated distinct traces"`. FacetRail marks counts only when
`input.signal === 'traces'`, preserving exact span/log/execution counts.
`ui-library.test.ts:1619` asserts every rendered trace facet has the prefix and
title; the span variant at `:1640` asserts exact unmarked counts. Independently
executed successfully below. Recorded real-browser assertions at
`ui-pages.integration.test.ts:284–286,1209,1225` cover the rendered layout's
estimated total and unchanged exact span total. The source change to error
trace totals is the same presentation operation, with no changed query or
population. This closes REQ-032's estimate-label obligation.

### FIND-CLOSE-002-2 — CLOSED

`tables/mod.rs:2038` expects all eight managed fields in physical order,
including non-null `wyrd_row_id: FixedSizeBinary(16)`. Width expectations at
`:2462` include the same new field without weakening the typed-value checks.
The specialist independently executed both exact tests successfully. Recorded
C1 evidence in the remediation file binds the full Postgres-backed library
lane to this candidate: 1053 passed. The focused independent result and full
recorded result establish closure; this review did not repeat the full lane.

### FIND-CLOSE-002-3 — CLOSED

`architecture/bifrost-design.md:2362` now says eight managed columns, matching
its table/row identity section. This is a verified content correction. Recorded
C6 reports `docs:check` passed at the candidate; no new runtime contract was
introduced.

### FIND-CLOSE-002-4 — REVISED / OPEN (`INCORRECT`)

The route now runs all four loader modes under existing `untilDeparted` and
passes its combined signal to the executor. The unit test at
`ui-pages.test.ts:1281` holds cadence/chart/keys/name-search executor calls,
emits socket close, and asserts every observed upstream signal aborted and the
listener was removed. It passed independently below. Browser assertions at
`ui-pages.integration.test.ts:837–870` hold real upstream cadence and group-key
answers: metric supersession abandons each answer, leaving Observe abandons a
cadence answer, and the newer chart renders. The recorded C4 result is valid
journey evidence through a real BFF, SDK, server and Postgres.

The disclosed mutation limitation is accepted: SvelteKit's current Node
`getRequest` already aborts the GET request signal on the observed connection
close, so the browser test need not distinguish two equivalent route wirings.
The unit test specifically proves the additional route-owned helper wiring;
the browser test proves the user-facing upstream cancellation. No new transport
scaffolding is required. The effect at Observe layout `:377–380` also cancels
group-key reads when the metric input changes or the component is destroyed.

The remaining retained finding is the range-only lifecycle path below. This
is incomplete correction of the existing stale-load requirement at its changed
owner, not a new product requirement or a newly numbered finding.

- **Requirement/authority:** REQ-032 incorporates
  `design/closeout-001-sql/observe/metrics.md:241–245`: range changes invalidate
  affected data, cancel stale loads and refresh already-open consumers.
- **Exact location:** `observe/+layout.svelte:337,374–392,683–685`, supported
  by `observe-host.ts:231–237`, `observe/+layout.server.ts:36–50` and
  `packages/ui/src/lib/observe.ts:1043–1049,1073–1095,1218–1288`.
- **Starting conditions/trigger:** The same selected metric exists in two
  hourly ranges with different dynamic attribute keys. The engineer opens
  “Add a group key” in range A, then applies range B while A's sample is held,
  keeping metric/filter/grouping unchanged. An already-settled A sample also
  exposes the same stale reuse.
- **Expected:** The obsolete sample stops upstream, its answer cannot populate
  B's picker, and suggestions are read for the selected range under the
  existing on-open/open-consumer policy and per-opening budgets.
- **Actual:** `seriesKey` serializes the outer `MetricProps.input`, which has
  no resolved range. The new cleanup effect observes only that key. Same-route
  range navigation reuses the layout and leaves this key unchanged, so A's
  request remains live. Its answer passes `offered?.for === at`, the datalist
  displays it, and a later focus exits early because the stored key still
  matches. `groupKeysQuery` actually filters the series index by range, so the
  returned dynamic keys can differ materially between those populations.
- **Evidence:** Direct caller-to-consumer tracing above, independently
  **CONFIRMED** in [range-validation.md](range-validation.md). The existing
  browser test changes metric or leaves Observe, and does not cover this
  range-only path. No runtime failure is claimed from the source-only range
  validation.
- **Consequence:** The engineer sees keys from an unrelated time population
  and misses keys newly present in the chosen range; the obsolete upstream
  sample also continues. Arbitrary key entry still works; this finding does
  not claim authorization failure or incorrect chart SQL.
- **Smallest correction/proof:** Correct the existing Observe group-key
  lifecycle identity, cancellation and accepted-answer state to include the
  selected resolved range. Reuse its AbortController, loader and BFF route;
  preserve lazy reading and request/statement ceilings. Extend the focused
  browser held-key scenario to change only range for the same metric, prove
  upstream abandonment and rejection of old keys, and show the current
  range's keys on the supported opening/refresh path. Keep the accepted route,
  metric-change and departure proof; no alternative transport test is needed.

### FIND-CLOSE-002-5 — CLOSED

Verify's success and error callbacks at `verify/+page.svelte:97–107` require
the controller still owned by `reading`. `forget()` and closing a facet both
abort/remove that ownership. A late success can no longer populate `extra` and
shadow newer support. The focused component test at `ui-pages.test.ts:1311`
opens the lazy Verifier facet, holds a response with sentinel 999 counts,
changes population, delivers the old response, and asserts 999 never appears.
It passed independently below. This exercises the shared ownership check;
separate cases for every way to remove that same ownership are unnecessary.

## Persistent-data specialist reconciliation

[task-review-domain.md](task-review-domain.md) is accepted after independent
source checks of its surviving replay test and helper assertions against
Bifrost architecture `:149–154`. The deleted fixture was an old built-in
schema without `wyrd_row_id`; the authority explicitly requires rebuilding
such a warehouse and supplies no migration/compatibility promise. Removing
that obsolete cross-schema assertion does not circumvent a supported recovery
gate. Current-schema WAL is still produced through real Scribe admission in
`nested_accepted_subset_replays_one_fence_and_digest` (`replay.rs:2301`) and
replayed with original batch/request/fence identity, complete physical fields,
canonical fingerprint and recomputed digest assertions, followed by a
byte-identical idempotent replay. The specialist's exact replay selector passed.
The remediation's name `assert_recovered_slices_authenticate` is a reference
typo: the actual helper is `assert_recovered_slices_are_canonical` at `:2409`.
The actual caller and assertions were traced, so no behavioral evidence gap
follows from that typo.

## Independently executed checks

Ran at the candidate HEAD:

```bash
env -u APPIMAGE -u APPDIR mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts src/lib/ui-library.test.ts -t 'every Metrics read stops|Verify facet answer that settles|TASK-004: Canonical signal interactions'
```

Result: **2 files passed; 3 selected tests passed; 132 unselected tests**.
Duration 1.39 seconds. `git diff --check 5b08e84fa ceb4e81c1` was clean.
Initially, inherited Orca `APPIMAGE`/`APPDIR` variables caused mise to misidentify
its invocation as an AppImage shim. Removing those variables for the process
restored normal mise execution; no repository or user configuration changed.
The domain report records independent exact Rust selections: three passed,
1050 unselected. The full library lane, browser journeys, ui:check, fmt, lints
and docs:check are inspected implementation-record evidence, not claimed as
independently repeated full lanes in this review.

## Reconciled acceptance matrix

Unchanged PASS rows below carry forward r1's source-backed implementation and
execution evidence: this remediation changes no query population, paging,
permission, durable producer or SDK projection. The latest diff was checked
for impact on those dependencies. Only Metrics group-key lifecycle is reopened
because the new cancellation correction retains a range-free identity.

| Requirement / original scenario | Result | Implementation and credible proof |
|---|---|---|
| REQ-001/005/030; S1 Overview | PASS | Carry r1: ten independent reads, percentile/binning/Service-population and local-state behavior; original unit/native/browser/pruning and cancellation evidence is unchanged. |
| REQ-001/032; S2 Traces/Spans | PASS | Carry r1 query/paging/population proof; finding 1 closes via Observe/FacetRail estimate markers, independently passed library assertions and recorded rendered-layout journey assertions. |
| REQ-001/032; S3 Logs | PASS | Carry r1: `wyrd_row_id` paging/detail, shared range/filter population and lazy facets; no affected dependency changed. |
| REQ-001/032; S4 Numeric Metrics | FAIL | Carry native SQL/cadence/precision/paging/pruning proof. Route and metric-change/departure cancellation now have credible composed unit/browser proof, but FIND-CLOSE-002-4 remains open for range-only group-key cancellation/invalidation. |
| REQ-001/032; S5 Histograms | PASS | Carry r1: one active view, SQL-owned calculations/statistics and native/browser proof. Shared group-key lifecycle defect is accounted in S4/S10, without reopening histogram calculation acceptance. |
| REQ-007–011/030; S6 Overview copies/Dashboards | PASS | Carry r1: SQL-owned time and Service scope, sharing/editing/revision/concurrency assertions; no latest-diff producer or consumer changed. |
| REQ-001/033; S7 Verify discovery | PASS | Carry r1 source/paging/Repository/lazy-facet/budget/retry proof; finding 5 closes via controller identity guard and independently passed stale-999 component scenario. |
| REQ-001/034; S8 Exact execution | PASS | Carry r1 shared metadata, paged frozen IDs, inspection/drift/actions and real StatementCapture evidence; unchanged. |
| REQ-001/034; S9 PR inspection | PASS | Carry r1 flat-provider identity, pinned generation, independent requirements, P1–P4 waves and shared SQL-budget proof; unchanged. |
| REQ-001/030/032–034; S10 Connected behavior/proof | FAIL | Carry r1 preload, keyboard, 390px rendering and real read-budget evidence. Verify stale-write issue closes; FIND-CLOSE-002-4 leaves the supported same-metric range transition incorrect. |
| Applicable repository/persistent-data/projection/authority invariants | PASS | Findings 2/3 close. Independent domain/source validation accepts obsolete cross-schema fixture retirement; real current-schema replay remains executed. Recorded full library/ui:check/fmt/lints/docs results are bound to candidate; generated contracts are untouched. |

## Coverage and disposition

The default fresh remediation validator covers all five prior findings, latest
UI changes and unchanged acceptance dependencies. The persistent-data specialist
supplies separate expertise for the material WAL-test deletion. The focused
range reviewer independently validates the validator's newly identified path;
no reviewer validates its own new proposal. No new abstraction, public schema,
SQL/tenancy boundary or deployment topology is introduced by the remediation,
so further repo/maintainer/system/security specialists would duplicate existing
coverage. Prior full-review specialist evidence remains applicable to unchanged
areas. No new requirement or specification clarification is necessary.

**Recommended verdict: FIX_REQUIRED.** Retain only **FIND-CLOSE-002-4**.
Findings 1, 2, 3 and 5 are closed. This is the first remediation round: it fixed
four findings and most of the fifth; the next bounded scope is the remaining
range dimension of one group-key lifecycle, with focused proof. No broad
rediscovery, query redesign, migration support or new framework is required.
Candidate HEAD remained `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c` at final check.
