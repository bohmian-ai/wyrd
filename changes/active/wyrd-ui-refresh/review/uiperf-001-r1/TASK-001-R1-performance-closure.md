# TASK-001-R1: close focused UI performance remediation

Status: ready within the stated cross-task dependency.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md.
Approved contract in reviewed candidate: SPEC-wyrd-ui-refresh revision 5; original task revision 4, plus the maintainer's 2026-11-26 revision-6 verifier_ref ruling.
Reviewed base: c76e32a839ecbeb143a008643963148abf5ad9a8.
Reviewed candidate: b48a122d230f23859eadd0910eeed46772353b18.
Findings: FIND-TASK-001-18, FIND-TASK-001-19, FIND-TASK-001-20, FIND-TASK-001-21, FIND-TASK-001-22.

## Outcome and correction boundary

An engineer browsing another subject/version page pays only for the requested continuation, and a Prompt comparison chooses its true semantic predecessor even in long prerelease histories. Result labels consume the producer's exact Verifier reference. Preserve the approved initial-load improvements, authorization, exact identity, totals, integrity and independent denied/error states.

The validated diagnosis, source locations and evidence for each finding are in findings-validation.md. This task corrects those findings only; it does not restart the full core-pages implementation.

| Finding | Required correction and existing owner | Observable closure |
|---|---|---|
| FIND-TASK-001-18; UIPERF-001-1/5; hard rule 2 | Normal subject/version links reenter the whole detail loader, repeating unchanged exact/header/evidence reads. Correct continuation at the existing UI page/read boundary, reusing registry listing and bounded telemetry query owners. Keep viewer authorization and selected exact identity. | From a loaded Service with more than one subject page and multiple currencies, advance one page: only necessary bounded detail sources are read; no exact Card/blob, version listing, verification or unrelated logs read repeats. Whole/declared totals and source-local failure states remain intact. From Versions, advance once: exactly one listing read, no exact hydration or unrelated requests. Assert the entire transport set rather than filtering away excess requests. |
| FIND-TASK-001-19; UIPERF-UNOWNED-6 | Truncated Prompt comparison replaces the predecessor with stable-only latest. Reuse/extend the registry's adjacent-version selection boundary to return the exact semantic predecessor, including prereleases, in a bounded read. Preserve explicit comparison override and the one-page history selector. Any wire additions belong to wyrd-spec and its existing projections. | Long history with current 1.1.0, predecessor 1.1.0-rc.1 and older 1.0.0 chooses the rc; prerelease-only predecessors do not produce a false first/only-version state. Registration order differs from semantic order. Fixed request counts and index-backed bounded selection hold without enumerating history. |
| FIND-TASK-001-20; supplied revision-6 ruling | Home/Service/Model batches enrich Bifrost result groups/windows by verifier_card_uid. Remove result-only registry enrichment and consume verifier_ref through existing query/projection/consumer owners. UIPERF-VERIFY owns producer/schema delivery; coordinate that dependency rather than duplicating its production here. Genuine bound Card labels remain distinct and supported. | Result fixtures carrying an exact verifier_ref display the correct name/version and navigate exactly with zero result-only cards.list requests. Bound Verifier Card labels still render correctly. Existing empty/denied/error behavior remains honest. Do not re-prove producer contracts in each UI caller. |
| FIND-TASK-001-21; AGENTS.md Code gate | Document changed build_page and new test helper page in SQL cards/list.rs; add actual panic conditions for build_page/assert_reads. No logic change is required. | Each affected item has intent/invariants and applicable # Panics; fallible items retain # Errors. Content inspection and normal affected format/lint checks pass. |
| FIND-TASK-001-22; required performance evidence | Correct the Home sequential-wave row. At this candidate the actual count is 2+N before and after, where optional names add the third wave. Align final counts after result-enrichment correction and preserve historical measurements honestly. | HTTP/SQL/wave entries match the full dependency chain and revised assertions. Measured SQL medians remain clearly distinguished from unmeasured page/Bifrost latency. No new timing exercise is required solely for this documentation correction. |

## Verification

Use the cheapest tier that protects each caller-visible behavior. Extend existing UI route/interaction tests in src/lib/ui-pages.test.ts and shared Prompt tests in src/lib/ui-library.test.ts rather than adding another generic harness. Inspect complete request arrays for continuation; retain existing live Bifrost exact-total/p95/currency proof. Test adjacent-version semantics and migrated index/bounds once at the registry/SQL owner; the Prompt consumer tests only selection, presentation and counts. Preserve existing SDK journey proof and run focused affected public-surface tests if the shared wire contract changes.

Existing runners are ui:check and the UI package's Vitest runner, SQL/server focused nextest under the repository Postgres wrapper, codegen:check for wire projections, and applicable SDK format/type/journey lanes if their contracts change. Inspect mise.toml first. Record actual exact selectors for added/changed tests and run each named selector with required managed setup; reuse valid unchanged execution evidence. Finish with affected format/lint/type checks and codegen parity. Do not run broad aggregates or repeat unchanged suites merely to increase evidence volume.

Update the original task's closure and before/after tables with complete interaction counts and honest measured scope. No benchmark, synthetic load or mandatory new end-to-end latency measurement is required. Documentation-only findings need no new runtime tests.

## Preserved behavior and exclusions

Keep tenant/RLS and object-visibility filtering, validated page limits, whole-Service/declared-component aggregates, exact percentiles and per-currency totals, source-local refusals, exact Card authorization/integrity and completed-manifest reuse. Keep the accepted conventional indexes and bounded initial load schedule.

No caches, materialized views, new frameworks, generic query machinery or history enumeration. Do not implement UIPERF-VERIFY's result producer/migration or UIPERF-UNOWNED's Repository-policy binding count. No unrelated refactor, retroactive RED requirement or duplicate shared-machinery tests. Return the corrected candidate and focused evidence to the caller; review, implementation scheduling and Git actions remain caller-owned.
