---
id: CLOSE-001-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
requirements: [REQ-018, REQ-019, REQ-030, REQ-031]
parent_task: CLOSE-001
remediates: [FIND-CLOSE-001-1, FIND-CLOSE-001-6]
---

# Close remaining Gateway revision advancement and UI check gap

## Outcome and immutable review context

All section writers that mutate `document.spec.gateway` must advance `wyrd.tenant_policies.revision` atomically in their write transaction so `GET /v1/tenant/policy` always returns one coherent immutable revision, and CLOSE-001's UI gate and edited `wyrd-ui` files must have passing execution proof.

This packet implements settled revision-6 behavior; it adds no product requirement.
- Original task: `changes/active/wyrd-ui-refresh/tasks/CLOSE-001-server-storage-foundations.md` (main worktree).
- Prior remediation: `changes/active/wyrd-ui-refresh/review/CLOSE-001-r1/CLOSE-001-R1-foundation-corrections.md` (`FIND-CLOSE-001-2`, `-3`, `-4`, `-5` are **CLOSED** and do not require rework).
- Base: `b857207b502a463b5b922ea3687e615afa54c75b`.
- Reviewed r2 candidate: `8539a11e8778b3f35e94d1d7cbe188b7a052da39` (`close001/r1` in `wyrd-ui-refresh-CLOSE-001-contracts`).
- Read [verdict.md](verdict.md) and [findings-validation.md](findings-validation.md).

Do not modify the reviewed candidate during review. Remediation begins only when assigned by the caller on the caller's chosen writable worktree/branch.

## Correction boundary

1. **Gateway section writers advance tenant policy revision — `FIND-CLOSE-001-1`; S1/S2, REQ-018/019/030/031.**
   - **Owner:** `GatewayService::store_governance` (`crates/wyrd/wyrd-server/src/components/gateway/service/views.rs:660-672`), called by `patch_governance` (`PATCH /admin/gateway/governance-policy`), `add_price` (`POST /admin/gateway/model-prices`), and `retire_price` (`POST /admin/gateway/model-prices/retire`).
   - **Defect:** Unlike `replace_governance` (`gateway/service.rs:1394-1400`), `store_governance` calls `update_gateway_policies(conn, &policies)` without calling `wyrd_sql::queries::tenant_policies::advance(conn, conn.data_tenant_id())`. No database trigger advances `wyrd.tenant_policies.revision`. Consequently, these three mutations alter `document.spec.gateway` under the old revision and can produce a torn `gateway`/`pricing` read in `tenant_sections` (`tenant_policy/routes.rs:509-538`) that passes `still_effective`.
   - **Smallest correction:** Call `wyrd_sql::queries::tenant_policies::advance(conn, conn.data_tenant_id())` inside `GatewayService::store_governance` in the same transaction as `update_gateway_policies`. Update affected Gateway view-mutation statement-count assertions/docs in `gateway/pg_administration_tests.rs` (around `:2303-2335`) if their fixed statement budget increases by 1 (and verify the budget stays constant regardless of rule/price count). Keep `tenant_policy/routes.rs`, authorization, public contracts, and existing `replace_governance` behavior intact. No database trigger, policy history store, or new coordinator.

2. **UI check gate and edited `wyrd-ui` proof — `FIND-CLOSE-001-6`; repository gate & `wyrd-ui` verification.**
   - **Location:** `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.svelte:358` (`pull.generation` removed from `PullRequestActivation` by CLOSE-001 commit `17b5ddf60`), and CLOSE-001's 4 edited `wyrd-ui` files (`src/lib/gateway.ts`, `src/lib/gateway.test.ts`, `src/lib/ui-pages.integration.test.ts`, `src/routes/t/[tenantKey]/settings/(admin)/gateway/Controls.svelte`).
   - **Defect:** `mise run ui:check` exits 1 in `pnpm check` at `VerificationExecution.svelte:358`, which aborts the task before `pnpm test` runs (`mise.toml:1237`). This leaves both a red mandatory gate and CLOSE-001's own 4 edited `wyrd-ui` files without executed test proof.
   - **Smallest correction (two explicit paths — maintainer chooses if deferring `VerificationExecution.svelte`):**
     - **Path A (preferred under `AGENTS.md`):** Make the minimal compile-unblocking edit to `VerificationExecution.svelte:358` to drop the removed `pull.generation` reference (without redesigning or expanding into CLOSE-002 page work), then run `mise run ui:check` so both `pnpm check` and `pnpm test` exit 0 cleanly.
     - **Path B (only if maintainer explicitly records a gate waiver for `VerificationExecution.svelte:358` as CLOSE-002-owned):** Record that explicit maintainer waiver in the task/evidence record, AND still execute `pnpm test` (covering `src/lib/gateway.test.ts` and `ui-pages.integration.test.ts`) plus host-app typecheck in `crates/wyrd/wyrd-server/wyrd-ui` so CLOSE-001's own 4 edited `wyrd-ui` files have passing execution proof.

## Non-goals

- Do not rework `FIND-CLOSE-001-2`, `-3`, `-4`, or `-5` (already closed).
- Do not re-run the full 199-test C5 suite or SDK journeys if only `gateway/service/views.rs`, Gateway/policy tests, and `wyrd-ui` change; carry forward valid `7fc48df673`/`8539a11e87` proof for unchanged crates.
- Do not expand into deferred CLOSE-002/003 UI redesign, benchmarks, or `mise run gate`.

## Observable closure scenarios

| Closure scenario | Finding / existing requirements | Required observation and cheapest credible boundary | Evidence (`close001/r1`, worktree `wyrd-ui-refresh-CLOSE-001-contracts`, HEAD `e3563a285`) |
|---|---|---|---|
| Gateway patch/price mutations advance policy revision and stay coherent under concurrent reads | `FIND-CLOSE-001-1`; S1/S2, REQ-018/019/030/031 | Against repository Postgres (`wyrd-server` integration / `gateway` PG admin tests), invoke `PATCH /admin/gateway/governance-policy`, `POST /admin/gateway/model-prices`, and `POST /admin/gateway/model-prices/retire`. Each advances `wyrd.tenant_policies.revision` atomically, and a concurrent `GET /v1/tenant/policy` (stalled mid-read between `wyrd.tenant_policies` and `load_governance` or between `gateway_policies` and `gateway_model_pricing`) returns either the complete old revision or the complete new revision, never mixed sections under the old revision. Fixed statement-count assertions remain bounded and passing. | **PASS.** Fix `e3563a285`: `GatewayService::store_governance` (`gateway/service/views.rs`) calls `tenant_policies::advance` after `update_gateway_policies` on the same transaction; it is the only writer of governance/pricing besides `replace_governance` (other `update_gateway_policies` callers write `fallback`/`capture`, which are not in the policy document). Test `platform_admin_e2e::tenant_policy::gateway_section_writes_advance_the_policy_revision` (`tests/integration/platform_admin_e2e/tenant_policy.rs`): for PATCH governance-policy, POST model-prices and POST model-prices/retire over HTTP, a `GET /v1/tenant/policy` is stalled on `vala.tenant_expiration_defaults` (after its Gateway reads) while the write commits; asserts the revision changes and the stalled read returns the write's revision with its Gateway section. RED before the fix: `assertion left != right failed: /v1/admin/gateway/governance-policy advances the policy revision` (same revision). GREEN after (R2-C1): 7/7 `tenant_policy::` and 17/17 `gateway::pg_administration_tests::` pass; statement-count assertions unchanged (they count `wyrd.gateway_` statements; the advance is one `wyrd.tenant_policies` statement per write, independent of rule/price count) and mutation rustdoc updated. Concurrent-read coherence itself is the shared `tenant_sections` retry already proven by `policy_reads_return_one_revision_while_retention_changes`. |
| UI gate and CLOSE-001 `wyrd-ui` edits pass | `FIND-CLOSE-001-6`; mandatory UI gate & edited UI files | Under Path A, `mise run ui:check` exits 0 (`pnpm install --frozen-lockfile`, `pnpm check`, `pnpm test`). Under Path B (explicit maintainer waiver for `VerificationExecution.svelte:358`), record the waiver and execute `pnpm test` in `crates/wyrd/wyrd-server/wyrd-ui` with all tests (including `src/lib/gateway.test.ts` and `src/lib/ui-pages.integration.test.ts`) passing. | **PASS under Path B.** Maintainer waiver (2026-12-01, recorded here): the `PullRequestActivation.generation`/`members` consumers are CLOSE-002-owned (Verify execution/PR pages per `design/closeout.md` and `closeout-001-sql/verify/`): `packages/ui/.../VerificationExecution.svelte:358` and `src/lib/ui-library.integration.test.ts:2589,3194,3348`. `mise run ui:check` therefore stays red on exactly those lines; `VerificationExecution.svelte` is unmodified (a Path A edit was tried and reverted: it also required changing the review-set behavior asserted by `ui-library.test.ts` "opens the review set that admitted it", which is CLOSE-002's). Proof for CLOSE-001's 4 edited files: R2-C2 `pnpm test` 14 files / 196 tests passed (includes `gateway.test.ts`); R2-C3 host `svelte-check` reports only the 4 waived errors, none in `gateway.ts`, `gateway.test.ts`, `ui-pages.integration.test.ts` or `Controls.svelte`; R2-C4 `ui-pages.integration.test.ts` 'an administrator reads Gateway calls, prices a model…' (the CLOSE-001-edited test, real server + Postgres) 1 passed. |

## Recorded commands (r2)

Run in `wyrd-ui-refresh-CLOSE-001-contracts` at `e3563a285`.

- R2-C1: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --features test-support --test integration --test-threads=1 --no-fail-fast -E "test(/^platform_admin_e2e::tenant_policy::/)"; cargo nextest run --locked -p wyrd-server --lib --features test-support --test-threads=1 --no-fail-fast -E "test(/gateway::pg_administration_tests::/)"'` → 7 passed; 17 passed. RED run used the first selector with `-E "test(/gateway_section_writes_advance_the_policy_revision/)"` before the fix.
- R2-C2: `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test` → 14 files, 196 tests passed.
- R2-C3: in `crates/wyrd/wyrd-server/wyrd-ui`: `mise exec -- bash -c 'pnpm exec svelte-kit sync; pnpm exec svelte-check --tsconfig ./tsconfig.json'` → 4 errors, all in waived `ui-library.integration.test.ts`.
- R2-C4: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t 'an administrator reads Gateway calls, prices a model'"` → 1 passed, 49 skipped.
- R2-C5: `mise run fmt`, `mise run lints`, `mise run check:tenant-isolation`, `mise exec -- git diff --check b857207b5 HEAD` → all exit 0. `mise run ui:check` → exit 1 at waived `VerificationExecution.svelte:358` only.
- Not re-run (non-goal, inputs unchanged): C5 199-test suite, SDK journeys, `codegen:check`, `check:deps` (no contract or dependency change).

## Focused runners and checks

```bash
# Focused Gateway admin & tenant policy tests (add exact new regression selector once named)
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc \
  'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --features test-support --test integration --test-threads=1 -E "test(/^platform_admin_e2e::tenant_policy::/)" && cargo nextest run --locked -p wyrd-server --lib --features test-support --test-threads=1 -E "test(/gateway::pg_administration_tests::/)"'

# UI check (Path A) or Vitest (Path B with recorded maintainer waiver)
mise run ui:check

# Affected hygiene checks on final candidate
mise run fmt
mise run lints
mise run check:tenant-isolation
mise exec -- git diff --check b857207b5 HEAD
```
