---
id: CLOSE-002-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 7
obligations: [REQ-032]
parent_task: CLOSE-002
remediates: [FIND-CLOSE-002-4]
---

# Keep metric group-key suggestions in the selected range

## Subject and remaining gap

Approved spec: `../../spec.md`, SPEC-wyrd-ui-refresh revision 7. Original task:
`../../tasks/CLOSE-002-observe-verify-reconciliation.md`. Prior remediation:
`../CLOSE-002-r1/CLOSE-002-R1-remediation.md`. Original base:
`40fbc7387d50c9bb1c5e9a9369b3079623f65acc`; prior candidate:
`5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`; reviewed candidate:
`ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`.

`FIND-CLOSE-002-4` remains open only for the range lifecycle of group-key
suggestions. The route's existing `untilDeparted` wiring and the browser's
metric-change/departure cancellation are accepted; do not redo them.
The retained finding is defined in `findings-validation.md`, independently
checked in `range-validation.md`.

The Metrics owner (`design/closeout-001-sql/observe/metrics.md:241–245`)
requires range changes to invalidate affected data, cancel stale loads and
refresh already-open consumers. `groupKeysQuery` samples series within the
selected range. However, Observe's `seriesKey` uses `MetricProps.input`, which
excludes that range. An engineer can open the key picker for one hour, select
another hour while the answer is held, and receive the first hour's keys in
the second hour. The read is not aborted; its answer is accepted and cached,
and reopening the picker does not read the new hour. A settled first-hour
answer is also retained after range-only navigation.

## Correction boundary and preserved behavior

Correct the existing group-key read/cache lifecycle in
`crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte`.
Make the suggestion population account for its actual resolved absolute range
as well as the selected metric/query inputs. Stop an obsolete read, prevent
its late answer from replacing the current suggestions, and make an already
opened consumer obtain suggestions for the new population. Preserve lazy
loading for a picker that has never been opened and keep the existing bounded
request/statement budget. Reuse the existing controller and host state owners;
no new cancellation framework or server contract is needed.

The consumer is the Group-by suggestion datalist. Preserve route cancellation,
metric-change/departure handling, numeric/histogram calculations, cadence
refinement, exact point paging, static fallback keys and the other four closed
findings. No SQL redesign, migration, compatibility work, unrelated lifecycle
refactor, benchmark or full journey suite belongs to this correction.

## Observable closure scenarios

| Scenario | Mapping | Required observation and proof |
|---|---|---|
| Change only range during a held key read | FIND-CLOSE-002-4; REQ-032; Metrics owner :241–245 | Open the metric's key picker in range A, hold its upstream read, then navigate to disjoint range B while keeping metric/filter/grouping unchanged. The A read closes upstream as abandoned; the open consumer obtains B suggestions. A late A answer cannot appear as B suggestions. Use the existing focused Metrics browser journey and supportGate, with distinguishable range-dependent keys. **PASS.** Fix: the group-key read, its cancellation effect and the datalist are keyed by `refineKey` (series input plus resolved `from`/`to`), `observe/+layout.svelte:345,374-392,685`; the existing `offering` controller is reused. Proof: seed `ui.shift` (`ui-pages.integration.test.ts:564-574`, `before` at 02:00 and `after` at 12:00 on 17 Oct, outside the shared range); held steps `:876-894` focus the picker over the whole day, Zoom in to 06:00–18:00 (range only), assert the held read ends `abandoned` (`:887`), refocus reads again, and the offered keys contain `attributes.after` but never `attributes.before` (`:892-893`). Pre-fix RED (layout reverted to `ceb4e81c1`): `:887` failed with `expected 'open' to be 'abandoned'`. Post-fix: C1 passed. |
| Change range after suggestions settled | Same | Settle A suggestions, change only to B, and verify the open/reopened picker uses B suggestions rather than returning the A cache. Cover the state transition at the cheapest existing UI tier that drives the persistent layout across the range change; combine with the focused browser journey when practical. A never-opened picker stays lazy. **PASS.** `:894-902`: with the gate open, settle the whole day's keys (`attributes.before` shown), Zoom in, refocus: the picker offers `attributes.after` and no `attributes.before`, so the settled day cache is not reused. Pre-fix this path returns early on the range-free key and keeps the day's keys (source: old `offered?.for === seriesKey` check); not separately run RED because the held step fails first. Laziness: existing `:707-708` (no `keys` request and no route option before the picker opens) still passes in C1. No `ui-pages.test.ts` case added: the late-answer branch is the same `offered?.for === at` guard the journey exercises. |

Use the existing `src/lib/ui-pages.integration.test.ts` Metrics journey and
its repository Postgres wrapper. Add a focused `ui-pages.test.ts` case only
if it protects a distinct late-result/state branch without duplicating the
journey. Record actual assertion locations, exact selectors and results in
this scenario table. Historical RED is not required; a focused pre-fix
reproduction is useful when practical.

Run the narrow focused journey through:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t 'authenticated metrics investigation'
```

Then run `mise run ui:check` and `git diff --check`.

Affected checks run:

- C1 — the focused journey command above: 1 passed, 52 skipped.
- C2 — `mise run ui:check`: 14 files, 199 tests passed.
- C3 — `git diff --check`: clean. Add only applicable
owning checks for files actually changed. No full Rust lane or broad gate is
required for this host-only lifecycle correction. Leave implementation,
commit/push and review initiation to the caller.
