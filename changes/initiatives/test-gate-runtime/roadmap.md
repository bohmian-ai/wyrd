# Wyrd CI delivery roadmap

Status: finalized

**[PR #251](https://github.com/bohmian-ai/wyrd/pull/251) established the delivery baseline.** The [completed workflow change](../../completed/2026/agentic-delivery-workflow.md) records the merged guidance and verification.

**[CI recovery](../../completed/2026/ci-recovery.md) closed on December 25, 2026 under a maintainer waiver.** **[CI selection](../../completed/2026/ci-selection.md) closed on December 26, 2026 under an explicit maintainer deferral for live hosted-runner qualification.** [Stage 3 revision 2](../../active/ci-compilation/spec.md) awaits approval. The [six tasks](../../active/ci-compilation/tasks/README.md) are proposed.

## How to use this roadmap

Start here to select work. The [shared design](design.md) explains the five stages. [SPEC-test-gate-runtime revision 3](requirements.md) remains the single source of approved runtime and coverage requirements. The [original research](research/notes.md) includes the inventory, audits and supporting evidence. The [20 proposed tasks](../../inactive/test-gate-runtime/README.md) are superseded.

Each stage groups outcomes for one change. The rows describe scope and dependencies. Plan the PRs together when the stage’s spec is approved. Record landed evidence here. Finalizing this roadmap grants no implementation authority.

## 1. Recovery

Land each independently verified repair as soon as its outcome is proven. Follow the [temporary CI recovery policy](design.md#temporary-ci-recovery-policy) for pre-existing failures on any PR during this stage. Confirm startup on `main` before relying on downstream results. Collect timings from the first recovered runs and reconcile workflow responsibilities and missing coverage in separate tasks. Group work by owner and behavior, even if several jobs report the same defect.

| Outcome | Work and dependency | Scope |
|---|---|---|
| Locked startup | [Repair the shared lock](design.md#restore-ci-against-the-current-codebase) and catch missing assets in detection. Verify all three install paths with empty caches. Check other consumers without publishing. | REQ-13 |
| Workflows match their source | Reconcile [all eight workflows](design.md#workflow-ownership) on current `main`. Match commands, targets and triggers to the revision each event verifies. Correct release documentation and preserve cloud, distribution and scheduled responsibilities. | REQ-12, REQ-13 and initiative |
| Complete full-run coverage | Restore ordinary [Oracle discovery](research/bifrost.md) in the Vala family. Verify ordinary and ignored executions against independent expectations. Fail on absent required prerequisites. | REQ-03 |
| Visible time and cost | From the first recovered runs, report phase times, retries, skips, last finish and runner-minutes in existing summaries. Fix required failures at their owners. | REQ-03, REQ-15 |
| Nightly operational | After normal PR CI passes, obtain authorization to re-enable nightly and verify the full run and extra checks. Retire temporary diagnosis once the affected builds are proven. | REQ-02, REQ-03 and initiative |

### Landed evidence

The [completion record](../../completed/2026/ci-recovery.md) holds the full record.

- **Repairs.** PRs [#253](https://github.com/bohmian-ai/wyrd/pull/253), [#254](https://github.com/bohmian-ai/wyrd/pull/254), [#255](https://github.com/bohmian-ai/wyrd/pull/255), [#256](https://github.com/bohmian-ai/wyrd/pull/256), [#257](https://github.com/bohmian-ai/wyrd/pull/257), [#258](https://github.com/bohmian-ai/wyrd/pull/258), [#259](https://github.com/bohmian-ai/wyrd/pull/259), [#260](https://github.com/bohmian-ai/wyrd/pull/260) and [#276](https://github.com/bohmian-ai/wyrd/pull/276) are on `main`.
- **Normal PR CI passed.** Full runs [51780746690](https://github.com/bohmian-ai/wyrd/actions/runs/51780746690) (tree of `b78fdb0316`) and [51716181998](https://github.com/bohmian-ai/wyrd/actions/runs/51716181998) (tree of `f671ec7e72`) each passed all 19 required jobs, including SDK platforms and images.
- **Coverage is accounted for.** Of 12,777 baseline cases, 12,731 passed, 45 were renamed, moved or removed in review, and one skips because CI lacks the external example repositories. Another 27 cases passed. All 57 ordinary Oracle cases ran and passed.
- **Nightly is active, with one job waived.** Run [51793275345](https://github.com/bohmian-ai/wyrd/actions/runs/51793275345) on `b78fdb0316` passed 8 of 9 jobs, including the isolated Postgres checks. `gate:rust:families` failed one test on attempt 1 and lost its runner on attempt 2. Attempt 3 was unfinished when recorded. The maintainer accepted the same shard's pass on the identical tree in run 51780746690 instead.
- **Still open: `gate:rust:families` has not passed on `main`.** Push runs [51779539471](https://github.com/bohmian-ai/wyrd/actions/runs/51779539471) and [51793213857](https://github.com/bohmian-ai/wyrd/actions/runs/51793213857) also failed it. Six different tests failed once each across the three runs. Their owners must fix them. [Execution](#4-execution) owns splitting the shard.
- **Cost baseline.** Full PR: 102m03s and 720.9 runner-minutes in one attempt, or 849.7 runner-minutes over two attempts. Nightly: 576.4 runner-minutes before attempt 3, final figure unknown. A documentation-only PR took 0m51s and 0.7 runner-minutes. No scoped product PR has been measured.

The [temporary recovery exception](design.md#temporary-ci-recovery-policy) is closed and cannot excuse a red result in later stages. Keep broad coverage until [selection checks](design.md#what-a-passing-check-means) establish that every required job still runs.

## 2. Selection

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Correct PR input | Compare the verified merge with its base. Keep both sides of renames and distinguish unrelated trunk edits. Preserve push and nightly behavior. | REQ-12 |
| Trustworthy [`ci complete`](design.md#what-a-passing-check-means) | Reconcile planned and executed jobs, including partitions and partial reruns. Reject missing required work before narrowing coverage. | REQ-03, REQ-12, REQ-18 |
| Stable product selection | [Resolve consumers](compiled-builds.md#keep-review-evidence-neutral) before shortcuts. Extend `check:ci-selection` to detect stale packages, targets and lanes. Verify registry, identity UI and outbox routes with and without delivery records. | REQ-12, REQ-16, REQ-17 |
| Less dispatch overhead | Produce SDK matrices during detection and change the consumers together. Preserve all required combinations. | REQ-12 |

### Selection landed evidence

The [completion record](../../completed/2026/ci-selection.md) holds the full record.

- **Landed on `main`.** PRs [#294](https://github.com/bohmian-ai/wyrd/pull/294), [#299](https://github.com/bohmian-ai/wyrd/pull/299) (free `ubuntu-24.04` runners, zero recurring RunsOn spend), [#302](https://github.com/bohmian-ai/wyrd/pull/302), [#303](https://github.com/bohmian-ai/wyrd/pull/303) and [#305](https://github.com/bohmian-ai/wyrd/pull/305) (`d6f42cc0fc`).
- **Code and local contracts verified.** Independent Codex `gpt-6.3-astra` medium review passed every slice and the NUL-path follow-up with zero open code findings; `mise run check:ci-selection` passes in ~40–55s across normal, simulated PR CI, zero-ambient-Git-identity and shallow single-commit checkout environments.
- **Deferred to Stages 3–4.** Live full-green `ci complete` reconciliation, qualifying scoped product PR proof, fork-PR `GITHUB_TOKEN` lookup and recovery `ci_cases.py compare` reconciliation remain deferred under an explicit maintainer exception until Stages 3–4 stabilize hosted `ubuntu-24.04` runners (`families`, `journeys`, `bifrost`).

## 3. Commands and compilation

| Outcome | Work and dependency | Scope |
|---|---|---|
| Focused local commands | Inspect and run the CI selection locally, showing outstanding hosted checks. Document the [existing development commands](design.md#local-commands-and-shared-preparation) and owning lanes by change class. Remove redundant warm-up work after checking callers. Preserve standalone behavior. | REQ-13 and initiative |
| Shared preparation | Resolve compatible prerequisites once per checkout across selected lanes. Start with SPA and Chromium preparation for identity and board. Verify both suites independently and together. | REQ-13, REQ-16 |
| Smaller scoped builds | [Route a registry test to its owner](compiled-builds.md#one-test-file-in-a-pr). Cover every scoped Rust route. Carry affected production and test targets through compilation, Clippy and execution. Include transitive consumers, shared fixtures and required environments. | REQ-12, REQ-16 and initiative |
| Compatible build reuse | Prepare each checkout once. Serialize writes and Cargo on shared targets. Keep embedded and unembedded binaries distinct. Execute required journeys on cache hits. | REQ-13 |
| Smaller library builds | Audit every workspace crate and isolate all qualifying members [starting with semver](compiled-builds.md#one-library-on-a-developers-machine) while preserving server feature reuse and generated workspace consistency. Review remaining dependency, compilation and linking costs using Cargo. | REQ-13 |
| Less repeated work | Evaluate [compiler caching](compiled-builds.md#compiler-cache-across-runs) and [archive reuse](compiled-builds.md#one-linked-binary-in-a-workflow) separately if measurements justify them. Prove relocation before adopting archives. | REQ-13, REQ-14 |

Close Stage 3 with successful scoped test and production PRs, local selection parity and [evidence of reduced work](../../active/ci-compilation/design/notes.md#acceptance-evidence). Stage 4 owns full-run qualification.

## 4. Execution

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Fewer redundant tests | Review [retirements](research/retirements.md) against surviving proof. Consolidate related inputs with distinct triggers and diagnostics. Start setup reuse with one served OpenAPI document for 22 checks. | REQ-04, REQ-05, REQ-06 |
| Rust SDK isolation | Pilot [four client-only cases](research/harness.md#first-rust-group). Preserve fresh tenants, retry isolation, cancellation and cleanup. | REQ-07, REQ-08, REQ-09 |
| Python and TypeScript SDK reuse | Prove one compatible fixture group at a time with framework-owned state and independent outcomes. | REQ-10 |
| Installed CLI journeys | Reuse Postgres across compatible Python invocations, then address TypeScript installation and shared recording windows. Preserve empty databases, migration and restart. | REQ-11 |
| Shorter full runs | Remove repeated SDK and MCP executions. Balance Rust families and split the combined TypeScript/Rust journey job off AWS RunsOn onto standard GitHub-hosted runners after establishing coverage, reserving RunsOn strictly for `--profile dist` LTO builds. | REQ-12, REQ-14, REQ-18 |
| Coverage and cost reporting | Compare changes with recovered coverage and phase times. Report case changes, server starts, peak connections and slow lanes. Review the distinct failure protected by each expensive addition. | REQ-03, REQ-13, REQ-15 |
| Demonstrated results | [Qualify warm local and full CI separately](design.md#release-and-verification) with complete coverage and three consecutive runs each. Report net reductions against the original inventory and any shortfall. | REQ-01, REQ-02, REQ-03, REQ-04 |

## 5. Integration

**Agreed target — [GitHub Merge Queue](design.md#github-merge-queue).** Keep branch settings unchanged while fixing CI. Skip the interim strict-check migration. Assess [90% of ordinary scoped PR runs within ten minutes](design.md#outcome) separately from full-run qualification. Report sample size and representative results when traffic is sparse.

| Outcome | Change and dependency | Status |
|---|---|---|
| Consistent contributor handoff | Reuse existing planning and local review. Request human review after CI passes on the current draft. | [Assertion review scope](../../../AGENTS.md#testing) agreed. Draft handoff depends on trustworthy CI. |
| Verify the queued change | Handle `merge_group` in every required workflow. Test the combined diff with the existing selector and report `ci complete` on the group head. | After CI is fast and reliable |
| Automatic integration | Require the queue, green checks, one human approval and resolved conversations. Confirm the landed change before starting dependent work. | Activate together after queue verification and maintainer authorization |

Measure queue wait and integration runs separately from the ten-minute PR feedback objective.
