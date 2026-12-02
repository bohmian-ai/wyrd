# CLOSE-002 r1 review subject and navigation map

## Immutable subject

- **Repository root:** `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh`
- **Branch:** `change/wyrd-ui-refresh`
- **Base commit:** `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`
- **Candidate commit:** `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691` (48 commits in `40fbc7387..5b08e84fa`: 47 CLOSE-002 commits + `abad7e138` keeping `review/diag-review-sets/proposal.md`)
- **Diff command:** `git diff 40fbc7387d50c9bb1c5e9a9369b3079623f65acc...5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691` (71 files changed, +6617 / -2835)
- **Working tree note at review start:** `changes/active/wyrd-ui-refresh/design/notes.md` modified and `changes/active/wyrd-ui-refresh/design/closeout-003/` untracked (closeout-003 design drafts, outside committed CLOSE-002 source; candidate HEAD is `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`).
- **Approved spec:** `changes/active/wyrd-ui-refresh/spec.md` (`SPEC-wyrd-ui-refresh`, revision 7, `status: approved`)
- **Assigned obligations:** `REQ-001, REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030, REQ-032, REQ-033, REQ-034`
- **Original task & evidence:** `changes/active/wyrd-ui-refresh/tasks/CLOSE-002-observe-verify-reconciliation.md`
- **Review round:** First review (`CLOSE-002-r1`)

## Governing authority

- Root & nested rules: `AGENTS.md`, `sdks/wyrd-sdk-python/AGENTS.md`, `sdks/wyrd-sdk-ts/AGENTS.md`
- Process & style: `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`, `agent_docs/rust.md`, `agent_docs/errors.md`, `TESTING.md`
- Architecture: `architecture/wyrd-design.md`, `architecture/bifrost-design.md`, `architecture/wyrd-security-posture.md`
- UI conventions: `.agents/skills/wyrd-ui/SKILL.md`, `crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md`
- Task-linked finalized design & page SQL owners:
  - `changes/active/wyrd-ui-refresh/design/closeout-002/README.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/overview.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/traces.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/logs.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/metrics.md` (and linked `sql/metrics/*.sql`)
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/observe/dashboards.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/verify/README.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/verify/overview.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/verify/execution.md`
  - `changes/active/wyrd-ui-refresh/design/closeout-001-sql/verify/pr.md`
  - `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md`

## Compact navigation map (owners, changed files, consumers, tests)

1. **Persistent-data row identity (`wyrd_row_id`), Bifrost/Oracle SQL-owned time, and server contracts**
   - `crates/wyrd-spec/src/vala/{managed_columns.rs,api.rs,mod.rs}`, `crates/wyrd-spec/src/analytics.rs` (removed `ExecutedQuery.range`)
   - `crates/vala/vala-bifrost-redux/Cargo.toml`, `src/tables/{managed_columns.rs,gateway/calls.rs}`, `src/scribe/{preprocess.rs,execution_lanes.rs,tests/scribe_persistence_path.rs}`, `src/gate/mod.rs`, `src/oracle/{mod.rs,exec.rs}`
   - `crates/wyrd/wyrd-server/src/components/analytics/service.rs`, `src/query/{service.rs,collect.rs}`
   - `architecture/{bifrost-design.md,wyrd-design.md}`
   - Consumers / projections: `sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi`, `sdks/wyrd-sdk-python/tests/integration/bifrost/test_register_a_table_from_a_model.py`, `sdks/wyrd-sdk-rust/tests/integration/sdk_client_instantiation.rs`, `sdks/wyrd-sdk-ts/wyrd/src/card-types.ts`, `sdks/wyrd-sdk-ts/tests/integration/bifrost/register-a-table-from-a-model.test.ts`, `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/discovery.rs`
   - Server/Bifrost tests: `crates/wyrd/wyrd-server/tests/integration/pg_analytics.rs`, `crates/wyrd/wyrd-testing/tests/bifrost/server/{query.rs,verification_runtime.rs}`

2. **Shared UI library & query/schema/renderer owners (`crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/`)**
   - `observe.ts` (Overview, Traces/Spans, Logs, Metrics/Histograms, `loadReviewSets`, `wyrd_row_id` paging/detail)
   - `execution.ts` (shared execution source, session member summaries, drift context/history)
   - `schemas.ts` (`EXECUTIONS`, PR flat review schema, metric/log schemas), `catalog.json`, `brand/components.json`
   - `plot.ts` (SQL-produced series grouping/formatting, removed client summing/ranking/other-fold)
   - `repositories.ts`
   - Components: `RecordTable.svelte`, `RepositorySheet.svelte`, `ReviewSets.svelte`, `VerificationExecution.svelte`

3. **SvelteKit host loaders, abortable routes, and pages (`crates/wyrd/wyrd-server/wyrd-ui/src/`)**
   - Host/server helpers: `lib/{observe-host.ts,verify-host.ts,repositories-host.ts,server/support.ts}`
   - Observe routes: `routes/t/[tenantKey]/observe/{+layout.server.ts,+layout.svelte,metrics/+server.ts,overview/+page.server.ts,overview/+page@[tenantKey].svelte,overview/support/+server.ts}`
   - Verify routes: `routes/t/[tenantKey]/verify/{+page.server.ts,+page.svelte,support/+server.ts,executions/[executionId]/+page.svelte}`
   - Repository/PR routes: `routes/t/[tenantKey]/repositories/[name]/{+page.svelte,pulls/[number]/+layout.server.ts,pulls/[number]/+page.server.ts,pulls/[number]/+page.svelte}`
   - Generic UI load & gallery: `routes/t/[tenantKey]/ui/load/+server.ts`, `routes/_gallery/+page.svelte`
   - UI tests & fixtures: `lib/{ui-fixtures.ts,ui-library.test.ts,ui-pages.test.ts,ui-library.integration.test.ts,ui-pages.integration.test.ts}`

## Reviewer assignments

- `behavior-rev` (Primary): Full acceptance audit across REQ-001/005/007–011/030/032–034 and S1–S10, design-owner SQL fidelity, scenario coverage, assertion strength, execution evidence, and repository/maintainer rules → `task-review-behavior.md`
- `domain-rev` (Specialist — Persistent data, Bifrost/Oracle, tenancy & cross-tier contracts): `wyrd_row_id` universal managed column & Scribe preprocessing/backwards-compat, Oracle SQL-owned-time removal of display-range injection & Service population scoping, `ExecutedQuery.range` removal & SDK/MCP/codegen parity, architecture authority updates, Rust/SQL/error/rustdoc rules → `task-review-domain.md`
- `invariant-rev` (Specialist — UI/Host state, abort/cancellation lifecycle, paging & read budgets): Overview 10-section abortable route & `Streamed` lifecycle, Traces/Spans/Logs/Metrics/Verify/PR cursor paging (`wyrd_row_id` tie-breaking, URL state, filter reset), `plot.ts` SQL-owned ranking/stats invariant, statement/wave/HTTP/pruning budgets, hover preload, responsive/keyboard regions → `task-review-invariant.md`
- `ponytail-rev` (Independent validator): Validates all proposed findings from the three discovery reviewers, checks requirement coverage, proof strength, and specialist completeness → `findings-validation.md`
