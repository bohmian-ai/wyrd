# Platform Console — Current State Handoff

**Updated:** 2026-12-20  
**Branch:** `spike/platform-console`  
**Last Passed Task Verdict Commit:** `09a64a5f77cd9191beb2f6313806d9a808439afd` (`TASK-003` formal `PASS`)

---

## 1. Completed & Passed Tasks

All three tasks in the initial `001–003` batch have passed independent formal `$wyrd-task-review` (Codex `gpt-6.3-astra`, medium reasoning effort):

| Task | Scope | Tested Candidate | Evidence / Verdict Commit | Verdict | Verdict Record |
|---|---|---|---|---|---|
| **TASK-001** | Transport & Host | `556ba5b37` | `556ba5b37` | **PASS** | `changes/active/platform-console/review/task-001-03/verdict.md` |
| **TASK-002** | Identity & Authorization | `5b9add3f9` | `843fad254` | **PASS** | `changes/active/platform-console/review/task-002-04/verdict.md` |
| **TASK-003** | SPA Shell & Account | `f9458faf2` | `5dfcc5133` / `09a64a5f7` | **PASS (21/21 closed)** | `changes/active/platform-console/review/task-003-05/verdict.md` |

### Ready / Planned Artifacts Already Committed on This Branch
- **Spec rev 5 & `TASK-003B` (`READY`):**
  - `changes/active/platform-console/tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md` (`4a6f58f2b`)
  - Readiness verdict: `changes/active/platform-console/review/task-003B-readiness-02/verdict.md` (`e9d2c7654`)
- **Rust Build & Cycle-Time Optimization Plan:**
  - `changes/active/platform-console/design/rust-build-cycle-plan.md`
- **Repository Governance & Falsifiable Journey Proof Rules:**
  - Committed at `8204af4eb` across `AGENTS.md` and `.agents/skills/{wyrd-plan,wyrd-implement,wyrd-task-review}/SKILL.md`.

---

## 2. Remaining Packet Inventory & Settled Execution Order

Execute the remaining work in this exact order:

| Order | Work Item | Status | Owning Document | Notes |
|---:|---|---|---|---|
| **1** | **Sync `origin/wyrd-vortex` into `spike/platform-console` + Build Optimization Phase 0 & Phase 1** | **NEXT** | `changes/active/platform-console/design/rust-build-cycle-plan.md` | Pull upstream Bifrost crate splits and build optimizations; apply Phase 0 (Cargo/debuginfo/incremental quick wins) and Phase 1 (split monolithic `wyrd-server` integration test binary). **Do NOT move `wyrd-server` source paths yet** so `TASK-003B` paths match 1:1. |
| **2** | **`TASK-003B` — Single-Owner Contracts & SPA Cutover** | **READY** (unblocked by TASK-003 PASS) | `changes/active/platform-console/tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md` | Delete React Router, runtime SSR, Node BFF, bundled NGINX, `wyrd-ai-ui`, and interactive MCP App together; consolidate single-owner generated `wyrd-spec` → TypeScript contracts and shared fetch/query helpers; keep embedded Rust SPA passing all active browser journeys. Requires independent `PASS` before `TASK-004`. |
| **3** | **Build Optimization Phase 2 — `wyrd-server` Crate Split** | **PLANNED (after 003B)** | `changes/active/platform-console/design/rust-build-cycle-plan.md` | Split `wyrd-server` into smaller crates to cut debug/test relink time before implementing the remaining 8 tasks. |
| **4** | **`TASK-004` — Investigation (`Verify`, `Observe`, `Home`)** | **PROPOSED** | `changes/active/platform-console/tasks/TASK-004-investigation.md` | Run readiness review, implement, pass. Resolves the remaining deferred baseline `Verify` board tests. |
| **5** | **`TASK-005` through `TASK-011`** | **PROPOSED** | `changes/active/platform-console/tasks/TASK-005..011-*.md` | Declaration cutover → Registry/Experiments → Verification workflows → Administration/Gateway → Usage/Capacity → Hosted lifecycle → Onboarding/Release, followed by `$wyrd-change-review`. |

---

## 3. Known Limitations Carried Forward from `TASK-003`

1. **Default `mise run test:board:ui` aggregate exit:**
   - The default launcher now automatically provisions Postgres, Mailpit, Keycloak, and Dex and runs **both** complete suites with full teardown before propagating failures.
   - `account.integration.test.ts`: **10/10 PASS**.
   - `board.integration.test.ts`: **30/32 PASS**. The **2** failing tests are inherited forward-looking baseline TDD tests introduced in `8b9714377` before `TASK-001` (documented in `changes/active/platform-console/acceptance.md:65, 182`):
     - `board.integration.test.ts:3453` (`Rust deep link boots an interactive sign-in page without the Node host`) — interactive Rust login completes in `TASK-003B`; populated Verify lands in `TASK-004`.
     - `board.integration.test.ts:3470` (`Verify loads the seeded first page through three tenant searches`) — typed Verify search endpoints land in `TASK-004`.
   - Keep both tests active and unmodified until their owning tasks resolve them.
2. **Visual verification notes (`task-003-05/verdict.md`):**
   - Narrow `390px` captures keep the empty API keys panel below the fold (verified via rendered DOM assertions).
   - Direct CSS class toggling during light desktop capture leaves the React-owned footer label showing `dark` (real theme toggle is exercised separately).
   - `trackErrors` excludes designated failed-resource messages.

---

## 4. Workflow & Delegation Rules (From `TASK-003` 5-Why Root Cause Analysis)

To prevent multi-round remediation churn on `TASK-003B` and `TASK-004+`:

- **Model assignment:**
  - **Codex `gpt-6.3-astra` (medium)** owns high-risk mechanics: authentication/identity transitions, QueryClient replacement/cancellation/late-response isolation, browser lifecycle/history/BFCache, SQL accounting/tracing, mixed-host cutover/deletion (`TASK-003B`), and pre-submission audits.
  - **Fast/smaller workers** only take mechanically bounded work (static components from references, repetitive fixtures following exact existing patterns, styling/a11y/layout, straightforward deterministic assertions) — and **never without a source-grounded execution brief** derived by Astra/orchestrator first.
- **Required execution brief before delegating:**
  1. Assigned scenario, requirement IDs, production owner, actual consumer, existing fixture, exact write set.
  2. **Explicit deletion targets** (duplicate helpers, dead branches, legacy wrappers, stale logic that must be deleted rather than left in parallel).
  3. Exact starting state, trigger, held/refused requests, and causal ordering.
  4. Exact positive + prohibited assertions, terminal event, independent expected value, preserved prior assertions, and the exact plausible broken implementation that must fail the new assertion.
  5. Exact focused command, supported launcher, expected selected tests, and escalation rule (stop on source disagreement rather than guessing).
- **Mandatory 5-question integration-owner checkpoint before formal `$wyrd-task-review`:**
  1. What exact production behavior is being proved?
  2. Which real input and trigger cause that behavior?
  3. Which plausible broken implementation could still pass?
  4. Which executed assertion excludes that implementation?
  5. Which supported caller, launcher, or previous assertion could this change accidentally break?
- **Formal review:** Always run independent `$wyrd-task-review` on Codex `gpt-6.3-astra` medium (`--sandbox read-only`) against an immutable tested SHA and matching tree hashes. More than 3 remediation rounds triggers a full Astra review + 5-Why RCA.

---

## 5. New Computer Setup Checklist

1. **Pull `wyrd`:**
   ```bash
   git fetch origin
   git checkout spike/platform-console
   git pull origin spike/platform-console
   ```
   Confirm HEAD includes `09a64a5f77` and this handoff commit.
2. **Pull & install `wyrd-factory` hooks (already pushed to `wyrd-factory` `origin/main` at `571c054`):**
   - Pull latest `main` in the sibling `wyrd-factory` repo and run its hook installer (`install-hooks.ts`) to enable the fast deterministic journey check (`src/server/journey-check.ts`), commit parser (`src/server/commit-command.ts`), and `SubagentStop` / Antigravity hooks.
   - Note: `PreToolUse` inspects staged files cleanly when `git add` and `git commit` are run as separate commands (or `git add -A && git commit`).
   - If `memory/factory.sqlite` is not synced across machines, re-add repository preference `#39` (reject proxy tests, silent prerequisite returns, or unproved journeys).
3. **Optional local dotfile guardrails (outside this git repo):**
   - Add a `## Verification & Journey Integrity` section to `~/.gemini/GEMINI.md` requiring falsifiable assertion inspection, real triggers/boundaries, fail-closed prerequisites, and sensitive probes.
   - Copy `~/.gemini/config/skills/wyrd-swarm/SKILL.md` from the previous machine if using `/wyrd-swarm` so the model-assignment split, mandatory execution brief, and 5-question integration checkpoint apply automatically.
4. **Operational reminders:**
   - Always run `mise run ui:build:spa` after editing anything under `crates/wyrd/wyrd-server/wyrd-ui/{spa,app/lib}` before running Cargo tests (`build.rs` enforces SPA freshness).
   - Always pass `PAGER=cat` for `cargo nextest`, `CI=true` for `mise run ui:check`, and `bash -c` under `scripts/postgres/with-test-postgres.sh`.
   - Never run two Cargo commands concurrently against `target/`.
