# Wyrd CI delivery roadmap

Status: finalized

**PR 1 establishes the delivery baseline.** Land the carried-over Wyrd skills, including `wyrd-deliver`, repository instructions, contributor and testing guidance, development workflow, initiative records, retired plan and CI recovery design together. Review them as one coherent process against [merged main](design.md#recovery-baseline). No CI implementation belongs in this PR. The [one-time recovery exception](design.md#temporary-ci-recovery-policy) allows demonstrated pre-existing CI failures after independent review. It does not extend to later skills or process changes.

**[CI recovery](../../active/ci-recovery/design/notes.md) is the next change.** Its design is exploring. PR 2 restores [locked startup](../../active/ci-recovery/design/notes.md#locked-startup) from the merged baseline. Subsequent recovery PRs use the same packet until normal PR and nightly verification are trustworthy.

## How to use this roadmap

Start here to select work. The [shared design](design.md) explains the five stages. [SPEC-test-gate-runtime revision 2](requirements.md) remains the single source of approved runtime and coverage requirements. The [original research](research/notes.md) includes the inventory, audits and supporting evidence. The [20 proposed tasks](../../inactive/test-gate-runtime/README.md) are superseded.

Each stage groups outcomes for one change. The rows describe scope and dependencies. Plan the PRs together when the stage’s spec is approved. Record landed evidence here. Finalizing this roadmap grants no implementation authority.

## 1. Recovery

Land each independently verified repair as soon as its outcome is proven. Follow the [temporary CI recovery policy](design.md#temporary-ci-recovery-policy) for downstream failures. Confirm startup on `main` before relying on downstream results. Collect timings from the first recovered runs and reconcile workflow responsibilities and missing coverage in separate tasks. Group work by owner and behavior, even if several jobs report the same defect.

| Outcome | Work and dependency | Scope |
|---|---|---|
| Locked startup | [Repair the shared lock](design.md#restore-ci-against-the-current-codebase) and catch missing assets in detection. Verify all three install paths with empty caches. Check other consumers without publishing. | REQ-13 |
| Workflows match their source | Reconcile [all eight workflows](design.md#workflow-ownership) on current `main`. Match commands, targets and triggers to the revision each event verifies. Correct release documentation and preserve cloud, distribution and scheduled responsibilities. | REQ-12, REQ-13 and initiative |
| Complete full-run coverage | Restore ordinary [Oracle discovery](research/bifrost.md) in the Vala family. Verify ordinary and ignored executions against independent expectations. Fail on absent required prerequisites. | REQ-03 |
| Visible time and cost | From the first recovered runs, report phase times, retries, skips, last finish and runner-minutes in existing summaries. Fix required failures at their owners. | REQ-03, REQ-15 |
| Nightly operational | After normal PR CI passes, obtain authorization to re-enable nightly and verify the full run and extra checks. Retire temporary diagnosis once the affected builds are proven. | REQ-02, REQ-03 and initiative |

Close recovery with links to green normal PR and complete nightly runs showing restored coverage. The temporary exception expires here. Keep broad coverage until [selection checks](design.md#what-a-passing-check-means) establish that every required job still runs.

## 2. Selection

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Correct PR input | Compare the verified merge with its base. Keep both sides of renames and distinguish unrelated trunk edits. Preserve push and nightly behavior. | REQ-12 |
| Trustworthy [`ci complete`](design.md#what-a-passing-check-means) | Reconcile planned and executed jobs, including partitions and partial reruns. Reject missing required work before narrowing coverage. | REQ-03, REQ-12, REQ-18 |
| Stable product selection | [Resolve consumers](compiled-builds.md#keep-review-evidence-neutral) before shortcuts. Extend `check:ci-selection` to detect stale packages, targets and lanes. Verify registry, identity UI and outbox routes with and without delivery records. | REQ-12, REQ-16, REQ-17 |
| Less dispatch overhead | Produce SDK matrices during detection and change the consumers together. Preserve all required combinations. | REQ-12 |

## 3. Commands and compilation

| Outcome | Work and dependency | Scope |
|---|---|---|
| Focused local commands | Document the [existing development commands](design.md#local-commands-and-shared-preparation) and owning lanes by change class. Remove redundant warm-up work after checking callers. Preserve standalone behavior. | REQ-13 and initiative |
| Shared preparation | Resolve compatible prerequisites once per checkout across selected lanes. Start with SPA and Chromium preparation for identity and board. Verify both suites independently and together. | REQ-13, REQ-16 |
| Smaller scoped builds | [Route a registry test to its owner](compiled-builds.md#one-test-file-in-a-pr). Carry the same selection through Clippy and execution. Keep shared fixture and environment consumers. | REQ-16 |
| Compatible build reuse | Prepare each checkout once. Serialize writes and Cargo on shared targets. Keep embedded and unembedded binaries distinct. Execute required journeys on cache hits. | REQ-13 |
| Smaller library builds | [Isolate one semver target](compiled-builds.md#one-library-on-a-developers-machine) while preserving server feature reuse and generated workspace consistency. | REQ-13 |
| Less repeated work | Evaluate [compiler caching](compiled-builds.md#compiler-cache-across-runs) and [archive reuse](compiled-builds.md#one-linked-binary-in-a-workflow) separately if measurements justify them. Prove relocation before adopting archives. | REQ-13, REQ-14 |

## 4. Execution

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Fewer redundant tests | Review [retirements](research/retirements.md) against surviving proof. Consolidate related inputs with distinct triggers and diagnostics. Start setup reuse with one served OpenAPI document for 22 checks. | REQ-04, REQ-05, REQ-06 |
| Rust SDK isolation | Pilot [four client-only cases](research/harness.md#first-rust-group). Preserve fresh tenants, retry isolation, cancellation and cleanup. | REQ-07, REQ-08, REQ-09 |
| Python and TypeScript SDK reuse | Prove one compatible fixture group at a time with framework-owned state and independent outcomes. | REQ-10 |
| Installed CLI journeys | Reuse Postgres across compatible Python invocations, then address TypeScript installation and shared recording windows. Preserve empty databases, migration and restart. | REQ-11 |
| Shorter full runs | Remove repeated SDK and MCP executions. Balance Rust families across compatible workers after establishing coverage. Preserve the runner budget and conditional CLI exception. | REQ-12, REQ-14, REQ-18 |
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
