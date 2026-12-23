# Wyrd UI refresh closeout, second pass

Status: exploring

## Problem

Opening a page can run packed SQL, reinterpret tagged rows and still omit the mock's meaning. Overview attributes roots through child Services; Data walks every reader page; Verify inspects members individually. Verified on change/wyrd-ui-refresh at bce7e1c5a: packages/ui/src/lib/observe.ts:1247, src/lib/subject-host.ts:37, packages/ui/src/lib/execution.ts:234. UI-relative paths in this packet start at crates/wyrd/wyrd-server/wyrd-ui; other paths are repository-relative.

## Desired outcome

A viewer sees the mock's population, follows exact evidence and continues a collection without replaying earlier pages. Each panel has readable SQL and a fixed budget independent of rows. The three tasks below replace the old delivery sequence. Authority: design/closeout.md, Desired outcome and the maintainer's second-pass rulings.

## Constraints and non-goals

Work sequentially in this core checkout. Keep old branches frozen; write selected behavior fresh, never merge or transplant files. No worktree cleanup is a delivery dependency. Today only this directory is written; no production changes, builds, tests, browser sign-off or Git mutations are performed. The supplied change-review skill describes the later maintainer-initiated review; this is design, with no review verdict or completion handoff.

Keep the settled root-span population, component rows, drift sources, viewer authorization, outbound-only Card reads, HTTP/UI scope for performance reads, PR table, Oracle fixes and post-commit handoff acknowledgment. Standards changes already approved in design/closeout.md remain approved. Do not treat the first draft's extra machinery or task count as authority.

## Proposed implementation

### Next steps and owners

1. Maintainer: dispose of the ten recommendations below, especially the failed-requirement column.
2. Maintainer: finalize this design and request the corresponding specification revision; approve changed behavior and contracts before implementation.
3. Maintainer: release the storage/server task in the core checkout. Implementer applies the settled standards wording first and completes its bounded server work and narrow proof.
4. Maintainer: initiate its task review; after a pass, release Observe/verification, then Cards/settings. Implementer returns each candidate and evidence without launching review.
5. Implementer: in the final task, run format, lints, UI checking, generated-contract checking, one integrated gate and the mock walkthrough. Record actual results and remaining limitations.
6. Maintainer: initiate wyrd-change-review with explicit base/target commits, approved packet, task verdicts and integrated evidence. No old-branch evidence substitutes for this candidate.

The order is storage/server, Observe/verification, Cards/settings and closeout. The first task establishes frozen PR records and retained verification reads; the second consumes them and fixes shared observe.ts/rendering; the third consumes the same verification reads in Home/drift and owns registry/admin SQL. This preserves logical ownership while avoiding simultaneous edits to shared loaders. Authority: STATE.md, Open tasks; this request, Working model.

## Evidence and rationale

The audit's drift-data absence claim is wrong: execution_outputs.output retains feature detail. Custom metrics is in the mock. Core inventory continuation already reads one cursor. Branch-only PR packing, predecessor scans, replay loops and grants envelopes are not core defects. Verified: architecture/bifrost-design.md:461; design/mock/src/pages/ServiceCharts.svelte:269; packages/ui/src/lib/cards.ts:124. findings.md contains all 28 dispositions, seven mock gaps and additional core observations; delete-list.md separates core deletions from behavior salvage.

Oracle uses DataFusion revision 1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a with default functions. Histogram percentiles are plain SQL: UNNEST explicit_bounds and bucket_counts from bifrost.metrics.points, then approx_percentile_cont_with_weight(bound,count,p), grouped by date_bin and displayed dimensions after time/stamped filters. Drop the unbounded overflow bucket and label the percentile as an approximation over finite bucket upper bounds. Two UNNEST expressions in one SELECT zip by position, padding the shorter bounds list with NULL; WHERE bound IS NOT NULL removes overflow. Verified: crates/vala/vala-bifrost-redux/src/tables/metrics/points.rs:126; pinned dependency datafusion/functions-aggregate/src/approx_percentile_cont_with_weight.rs:90; datafusion/physical-plan/src/unnest.rs:1253,1299. Dependency paths mean ~/.cargo/git/checkouts/datafusion-44e2ebb5250b7f6f/1a0f1af/, not latest upstream documentation. Delta counter increments are sum(value); cumulative increments are max(value)-min(value) per series_id per bucket, then summed in SQL. Counter resets are an accepted limitation.

## Decisions and alternatives

### Card version lists and predecessor

Users need ordered versions and a predecessor for comparison, including prereleases. Use the existing registry columns: ORDER BY version_major DESC, version_minor DESC, version_patch DESC, version_is_prerelease, version DESC, card_uid DESC, with a plain keyset cursor on those columns. Known ceiling: prerelease identifiers compare as text (rc.10 sorts before rc.2). Verified: crates/wyrd/wyrd-sql/migrations/20260601000006_cards.sql:23; packages/ui/src/lib/cards.ts:75,430. No new column, function, migration or index. Alternative: registration order plus manual comparison changes the predecessor journey. Family-restricted indexed access plus an intentional family sort is accepted.

### Verify execution rows

Users must see queued, direct and completed executions without orphan results becoming outcomes. The core already joins inputs, lifecycle events, checkpoints and results; InputResolver already reads retained state. Verified: packages/ui/src/lib/schemas.ts:268; crates/wyrd/wyrd-server/src/verification/inputs.rs:277,295; crates/vala/vala-bifrost-redux/src/tables/verification/results.rs:15. Standard practice is reuse of the authoritative reader. Recommend extend InputResolver only for the existing bounded member/inspection reads; keep the Verify list as separate bounded input/status/checkpoint/result reads on the existing viewer query transport, merged by execution_id for rendering. No new execution-row API, relation, durable table or generic projection layer. Alternative: a new server list endpoint adds a contract without a demonstrated need.

### Verify Failed requirement and Repository facets

Users must filter before paging and get the same counts/charts. Repository comes from trusted pull_request subjects and the frozen generation table, without decoding candidates. Failed IDs are inside a Variant requirement list; the pinned Variant package exposes path/text/JSON functions, not a list-expansion function. Verified: verification-workflow-ui/design/mock/src/Verify.svelte:30; crates/vala/vala-bifrost-redux/src/tables/verification/execution_outputs.rs:18; pinned dependency datafusion/functions-variant/src/lib.rs:34. Recommend approve one typed failed_requirement_ids list beside output, derived once by ResultPayloadBuilder from failed requirements, under the same elevated output permission. This is a new stored field requiring explicit approval: it enables ordinary list membership/UNNEST SQL and avoids the first draft's 100,001-candidate decoder. Alternative: prove existing Variant-to-list SQL support and use it; that single fact is currently missing. The need for a new column is therefore an inference from inspected functions, not a runtime proof that every cast route fails. Never present post-page filtering or a capped candidate scan as complete facets. Existing retained rows need an explicit policy: recommend fresh unshipped fixtures, following the approved verifier_ref precedent, with no false empty-list backfill.

### Home action detail

Users need the failed requirement and recorded drift score, rather than a generic failed count. Verified: design/mock/src/pages/Home.svelte:24; src/routes/t/[tenantKey]/+page.svelte:114. Standard practice is bounded examples beside an independent total. Recommend read selected result outputs through the existing verification owner, decode typed requirements once, and show the stored detail; denial stays distinct from zero. Alternative: approve a counts-only mock deviation.

### Latest drift checks and history

Busy checks must not displace quiet checks. Sources and the no-component behavior are settled, not reopened. Verified: src/lib/overview.ts:437,464; src/lib/subject-host.ts:37; design/mock/src/pages/Data.svelte:61. Standard practice is an explicit reader/check page and latest-per-check selection, followed by selected history. Recommend one 50-reader page, latest selected report per exact Verifier/binding/subject, and 30 reports for a selected requirement. This explicitly replaces the older global-newest-30 ruling in implementation-plan.md, Card inbound references. Alternative: label a recent-events feed and revise the mock's latest-check promise.

### Metric meanings under the plain-SQL ruling

Histogram percentiles use the weighted aggregate and zipped bucket expansion above; retain derived histogram views and expose their producing SQL. Counter increments use sum(value) for delta temporality and per-series bucket max(value)-min(value), then sum, for cumulative temporality. Divide increments by actual bucket seconds for rates. Counter resets remain an accepted, documented limitation. CLOSE-2 defines the statements once; Service Charts reuses them. No numeric-sample source, server function or new storage is required.

### Service Charts completeness

Users should see drift, Custom metrics and declared/saved charts. Verified: design/mock/src/pages/ServiceCharts.svelte:169,269; src/lib/service-charts.ts:54,95,118. Recommend restore recorded drift, page metric identities and authored panels 12 at a time, with one query per visible panel. Type/unit/temporality distinguish incompatible metrics; retain the approved workload-or-declared-subject population. SQL returns exact currency totals separately; the browser only formats. Standard practice is visible continuation and separate currencies. Alternative: one selected metric at a time changes the mock interaction. This recommendation also replaces the earlier permission to sum fetched money buckets in JavaScript.

### PRINCIPALS half merge and bounded settings

Users need correct Role holder counts and bounded issuer/Operator directories; resolving a stopped worktree does not deliver them. Verified: STATE.md, UIPERF-PRINCIPALS; that worktree's nine unresolved index paths; core crates/wyrd/wyrd-sql/src/queries/auth/roles.rs:58. Recommend freeze it, rewrite the committed summary/redacted-directory behavior in core, and count distinct direct/inherited eligible holders in one grouped read for the displayed Role IDs. Approve only the necessary HTTP/UI continuation fields. Alternative: separately authorized archival cleanup later; never finish or abort the merge as part of these tasks.

### Usage delivery identity

Users must not be billed twice for a replay recorded after receipt cleanup. The table explicitly tells readers to count delivery identity once; this is different from forbidden span dedup. Verified: crates/vala/vala-bifrost-redux/src/tables/audit/usage_hourly.rs:29; crates/wyrd/wyrd-server/src/components/usage/service.rs:244; implementation-plan.md, proportionality ruling. Recommend keep DISTINCT and existing retained-storage accounting; run viewer-triggered report queries as the viewer. Alternative: revise accounting/storage guarantees first, outside closeout.

### Performance qualifiers and identity-only investigations

Operators need traces that touch the selected subsystem even when the HTTP root belongs elsewhere; investigators need the full trace even without trusted lifetime bounds. Verified: src/lib/performance.ts:175; crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:590; packages/ui/src/lib/observe.ts:1860. Recommend keep the registered subsystem qualifier and approve bounded identity-only retained-evidence reads when no trusted timestamps exist; show identity/file pruning, SQL ceiling+1, and byte/deadline limits. Never fabricate clock slack or derive time from IDs. Standard practice preserves complete evidence. Alternative: require timestamp-bearing links and refuse identity-only investigation. Memory stays unfiltered and Performance Overview has no trace panel.

## Standards conflicts

The first task applies the already approved plain-panel rule, budget ceilings, storage-specific EXPLAIN, no UI storage repair, mock-first review and stop-after-two-review-rounds wording. It marks historical read designs superseded rather than rewriting evidence. The Overview requirement uses roots and stamped selections exactly as settled. External preference propagation remains maintainer-owned; it is not claimed complete. Authority: design/closeout.md, Decisions and alternatives.

The failed-ID field and any HTTP continuation change need explicit approval. Paged drift behavior, SQL money totals and identity-only pruning exception need explicit specification dispositions. PostgreSQL family ordering may intentionally sort after indexed identity restriction; the old blanket no-sort wording cannot force a new schema.

## Open questions

Ten recommendations above need maintainer dispositions; none implies approval by silence. For failed-ID SQL without a column the missing fact remains supported Variant list expansion. Histogram and counter SQL follow the binding maintainer ruling above. Defaults are stated above, not delegated to an implementer. This packet is decision-complete for review, but is not implementation-ready until those choices are approved.

## Handoff

Exactly three proposed tasks: CLOSE-1-storage-server, CLOSE-2-observe-verification, CLOSE-3-cards-settings-closeout. Their dependencies are sequential. Final task includes mise run fmt, mise run lints, mise run ui:check, mise run codegen:check, mise run gate once, all spec-required integrated journeys, and a browser comparison against every mock. The maintainer then initiates change review; no review is initiated by this design pass.
