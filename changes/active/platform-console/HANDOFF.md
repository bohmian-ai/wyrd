# Platform Console — Current State Handoff

**Updated:** 2026-12-20  
**Branch:** `spike/platform-console`  
**Last Passed Task Verdict Commit:** `09a64a5f77cd9191beb2f6313806d9a808439afd` (`TASK-003` formal `PASS`)

---

## Bridge to TASK-004

**Implementation assignment.** On `spike/platform-console`, integrate the pinned
Vortex history, shorten the Rust edit/test loop and deliver the Rust-hosted SPA
with its shared helpers ready for TASK-004. Start at step 1. Use the existing
[build plan](design/rust-build-cycle-plan.md) for procedures and
[console revision 5](spec.md) for product behavior. Work in this packet.
No new spec, build task file or planning pass is needed.

| Order | Action | Advance when |
|---|---|---|
| 1 | **Capture A and merge Vortex.** Follow [S00](design/rust-build-cycle-plan.md#s00--establish-comparable-measurements-across-the-merge) on `f9eac4dfec`, then [§2.4](design/rust-build-cycle-plan.md#24-merge-strategy) for exactly `4eb345e781d51cf0c6b5f3f1aa1940d62846309e`. | The six forks resolve at their pinned local Git revisions, snapshot publication passes fresh-install and upgrade checks, both branches’ journeys are accounted for and integrated baseline B is recorded. |
| 2 | **Finish Phase 0 (S01–S06).** Reuse the integrated build lanes. Keep the 003B fixture paths, server sources and test selectors in place. | Cargo evidence shows one ordinary server variant and no duplicate host or Python-flag builds. Verify the [reviewed 003B assumptions](review/task-003B-readiness-02/verdict.md) against this tree. |
| 3 | **Complete [TASK-003B](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md).** Apply its owner map, generated browser contracts, shared request/session/query helpers, embedded SPA cutover and deletions together. | The active browser suites pass through Rust, the [transfer ledger](acceptance.md#browser-assertion-transfer) accounts for displaced assertions, and independent 003B review records PASS on the tested revision. |
| 4 | **Finish the build plan (S07–S26).** Isolate fixtures and tests, extract server owners in order, reduce contract invalidation inside `wyrd-spec`, then address measured compiler costs. | [S26](design/rust-build-cycle-plan.md#14-final-acceptance--s26) passes on the final tree C. Every moved case still runs. Record final paths and selectors in the active acceptance map and proposed 004–011 tasks. |
| 5 | **Hand off [TASK-004](tasks/TASK-004-investigation.md) for readiness review.** Trace password login and direct execution through 002 grants, the 003B helpers, existing Bifrost seeds and the 001 Oracle probe. | Return the tested revision, A/B/C results, 003B verdict, current selectors and open browser ledger rows. Stop before implementing 004. Only its independent readiness review can mark it READY. |

**Cleared to proceed.** Capture A, then merge `4eb345e78` using the six
[pinned local forks](design/rust-build-cycle-plan.md#24-merge-strategy).
No publication or repinning is required. On 2026-12-20 the maintainer
[approved the unchanged snapshot migration and both SQL functions](design/rust-build-cycle-plan.md#25-snapshot-publication).
Record that scoped approval in the incoming Bifrost OC-3 section during the
merge. Keep automatic bulk orphan cleanup disabled. Run the fresh-install,
upgrade and publication checks before recording B.

Preserve local work. Commit, push and initiate
independent reviews only on maintainer instruction. At a review boundary,
hand over the tested tree and resume from the recorded verdict.

S08 moves the client startup journey and S09 removes the server integration
target used by 003B. Keep both moves after 003B PASS. No parallel console
tasks or intermediate release. The two historical Board failures below may
persist only until cutover, with the same causes and visible aggregate exit.

---

## 1. Completed & Passed Tasks

All three tasks in the initial `001–003` batch have passed independent formal `$wyrd-task-review` (Codex `gpt-6.3-astra`, medium reasoning effort):

| Task | Scope | Tested Candidate | Evidence / Verdict Commit | Verdict | Verdict Record |
|---|---|---|---|---|---|
| **TASK-001** | Transport & Host | `556ba5b37` | `7f8030472` | **PASS** | `changes/active/platform-console/review/task-001-03/verdict.md` |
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

## 2. Known Limitations Carried Forward from `TASK-003`

1. **Default `mise run test:board:ui` aggregate exit:**
   - The default launcher now automatically provisions Postgres, Mailpit, Keycloak, and Dex and runs **both** complete suites with full teardown before propagating failures.
   - `account.integration.test.ts`: **10/10 PASS**.
   - `board.integration.test.ts`: **30/32 PASS**. The **2** failing tests are inherited forward-looking baseline TDD tests introduced in `8b9714377` before `TASK-001` (documented in `changes/active/platform-console/acceptance.md:65, 182`):
     - `board.integration.test.ts:3453` (`Rust deep link boots an interactive sign-in page without the Node host`) — interactive Rust login completes in `TASK-003B`; populated Verify lands in `TASK-004`.
     - `board.integration.test.ts:3470` (`Verify loads the seeded first page through three tenant searches`) — typed Verify search endpoints land in `TASK-004`.
   - Before 003B keep both cases active and report the nonzero aggregate. At cutover follow the [assertion transfer ledger](acceptance.md#browser-assertion-transfer). Prove the real Rust deep link reaches interactive sign-in in 003B. Carry the populated Verify result and exact three tenant searches to 004 with the original expected values. Retire only checks specific to removed hosts. A server-only assertion cannot close a browser row.
2. **Visual verification notes (`task-003-05/verdict.md`):**
   - Narrow `390px` captures keep the empty API keys panel below the fold (verified via rendered DOM assertions).
   - Direct CSS class toggling during light desktop capture leaves the React-owned footer label showing `dark` (real theme toggle is exercised separately).
   - `trackErrors` excludes designated failed-resource messages.

---

## 3. Workflow & Delegation Rules (From `TASK-003` 5-Why Root Cause Analysis)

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

## 4. New Computer Setup Checklist

1. **Pull `wyrd`:**
   ```bash
   mise exec -- git fetch origin
   mise exec -- git checkout spike/platform-console
   mise exec -- git pull --ff-only origin spike/platform-console
   ```
   Confirm HEAD includes `f9eac4dfec` and this handoff. Verify the full Vortex object in §2.4 of the build plan is available before integration. A remote branch tip is insufficient.
2. **Pull & install `wyrd-factory` hooks (already pushed to `wyrd-factory` `origin/main` at `571c054`):**
   - Pull latest `main` in the sibling `wyrd-factory` repo and run its hook installer (`install-hooks.ts`) to enable the fast deterministic journey check (`src/server/journey-check.ts`), commit parser (`src/server/commit-command.ts`), and `SubagentStop` / Antigravity hooks.
   - Note: `PreToolUse` inspects staged files cleanly when `git add` and `git commit` are run as separate commands (or `git add -A && git commit`).
   - If `memory/factory.sqlite` is not synced across machines, re-add repository preference `#39` (reject proxy tests, silent prerequisite returns, or unproved journeys).
3. **Optional local dotfile guardrails (outside this git repo):**
   - Add a `## Verification & Journey Integrity` section to `~/.gemini/GEMINI.md` requiring falsifiable assertion inspection, real triggers/boundaries, fail-closed prerequisites, and sensitive probes.
   - Copy `~/.gemini/config/skills/wyrd-swarm/SKILL.md` from the previous machine if using `/wyrd-swarm` so the model-assignment split, mandatory execution brief, and 5-question integration checkpoint apply automatically.
4. **Operational reminders:**
   - Run `mise run ui:build:spa` after edits to current SPA inputs (including `app/lib` until 003B removes it) before running Cargo tests (`build.rs` enforces SPA freshness).
   - Always pass `PAGER=cat` for `cargo nextest`, `CI=true` for `mise run ui:check`, and `bash -c` under `scripts/postgres/with-test-postgres.sh`.
   - Never run two Cargo commands concurrently against `target/`.
