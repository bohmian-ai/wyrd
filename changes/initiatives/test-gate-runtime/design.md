# Wyrd CI delivery architecture

Status: finalized

Start with the [roadmap](roadmap.md) for the current design scope and priorities. This design owns shared decisions across changes. [Revision 3](requirements.md) retains the approved runtime and coverage obligations. The [original design and audits](research/notes.md) explain their rationale.

## Outcome

**Restore trustworthy CI against the code being shipped.** Recover the workflows and their coverage first. Then correct selection, simplify `mise` and compilation, and reduce test execution time. GitHub Merge Queue is the final integration mechanism. Keep current branch settings during the repairs and skip an interim rollout of strict branch updates.

A contributor should be able to hand a maintainer one small, independently mergeable slice with evidence of the behavior, independent local review and a trustworthy CI result for the proposed merge. An agent and a human follow the same path. A maintainer can spend review time on product behavior, ownership and risk. The unit of integration is a reviewed slice. One change can span multiple slice PRs under the same approved spec.

Keep three measures separate.

| Question | Measure |
|---|---|
| How soon can a contributor act? | The agreed [feedback objective](compiled-builds.md#feedback-and-throughput) is a required result within ten minutes of workflow creation for 90% of ordinary scoped product PR runs, including queues and setup. Report by change class. |
| How soon does work land? | Follow first commit → local PASS → draft PR → ready for review → approval → queue entry → verified merge. Measure queue wait and merge-group verification separately from PR feedback, repairs and human review. Use existing timestamps and leave unobserved intervals unknown. |
| Is the complete suite faster and still credible? | Keep the [approved full-run and coverage requirements](requirements.md#scope-and-elapsed-time) and the 10–20% net test reduction goal. Speed never excuses missing coverage. |

The ten-minute objective guides optimization, consistent with [DORA's guidance on continuous integration](https://dora.dev/capabilities/continuous-integration/). It imposes no timeout. Measure from creation to a conclusive result for the selected product checks, including retries. Infrastructure failures and missing results miss the target. Report superseded runs, record-only changes and full runs separately with counts and runner-minutes. Track first-pass rate, reversions and escaped defects with merge frequency.

## Recovery baseline

[PR #250](https://github.com/bohmian-ai/wyrd/pull/250) merged at `a02f50470`. This is the common baseline for all eight workflows, the selector and `mise`. Earlier branch comparisons and run timings are historical evidence. Verify each repair against the actual candidate from current `main`.

- All eight workflows set `MISE_LOCKED=true`. The [lock](../../../mise.lock#L38) has CMake URLs without checksums and references a pnpm asset directory absent from the commit, `.mise/locks/npm-pnpm/11.4.0`. The [shared action](../../../.github/actions/setup-rust-ci/action.yml#L72), [UI](../../../.github/workflows/lints-test.yml#L292) and [Rocky bundle](../../../.github/workflows/lints-test.yml#L353) install different tool sets.
- In an earlier run, [fifteen jobs failed during setup](https://github.com/bohmian-ai/wyrd/actions/runs/51386595974). The [shared action](https://github.com/bohmian-ai/wyrd/actions/runs/51386595974/job/158770264090) and [Rocky bundle](https://github.com/bohmian-ai/wyrd/actions/runs/51386595974/job/158770263982) encountered missing CMake checksums and pnpm lock data. The [UI job](https://github.com/bohmian-ai/wyrd/actions/runs/51386595974/job/158770263995) also lacked the pnpm data. [Older full runs](research/workflow.md#time-evidence) exceeded an hour. Current scoped latency is unknown.
- [Nightly was manually disabled](../../inactive/ci-memory-diagnosis/plan.md#L661) according to the earlier inspection. Confirm its state before recommissioning. The [Oracle feature audit](research/bifrost.md) found 57 ordinary declarations outside both full-gate selections. That is a source count. Collection and execution still need verification.
- [A pre-merge selector experiment](compiled-builds.md#keep-review-evidence-neutral) showed that adding review notes to a Bifrost test expanded one Linux job to six plus platform and image jobs. This measures planned work. The reverse error also matters. A shared outbox edit can match the shortcut despite affecting server packages.
- [PR detection](../../../.github/workflows/lints-test.yml#L42) compares the event base and branch tip. The [default checkout](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#how-the-merge-branch-affects-your-workflow) tests their synthetic merge. [Aggregation](../../../.github/scripts/verify-required-jobs.sh) accepts any skipped job. A green result alone cannot tell a maintainer whether the intended jobs ran.
- At the December 23, 2026 inspection, `main` required one approval with stale approvals dismissed, but no required status check or conversation resolution. The [delivery workflow](../../spec-driven-development.md#delivery-sequence) asks contributors to check results before merging. Recheck repository settings at rollout.

## Restore CI against the current codebase

**Restore locked startup.** Regenerate the [CMake checksums](../../../mise.lock#L38) and referenced [pnpm assets](../../../mise.lock#L74) together with a compatible pinned `mise` version. Check for missing assets in [detection](../../../.github/workflows/lints-test.yml#L20) before allocating build workers. Prove that shared, UI and Rocky installs from clean checkouts with empty caches and verification enabled reach their assigned commands. Check other consumers at their install boundary without publishing or deploying.

[Workflow edits and unclassified lock inputs](../../../.github/scripts/select-ci.py#L365) select the full gate. Run it as selected. Judge the startup repair at the install and command boundary under the [temporary recovery policy](#temporary-ci-recovery-policy).

**Reconcile each workflow with its owners.** For each [event](#workflow-ownership), trace the selected commands through `mise` to packages, features, test targets, tools and services on the tested SHA. Record the SHA, event, result and remaining failures in existing summaries. Distinguish an unobserved or disabled workflow from a passing one.

**Recover missing proof before reducing work.** Compare expected coverage from [lane ownership](../../../TESTING.md) and existing case identities with what a full run actually collects and executes. The [Oracle integration target](../../../crates/vala/bifrost-oracle/Cargo.toml#L17) requires `test-support`. Enable it when the [Vala family](../../../scripts/run-family-tests.sh) selects Oracle. Keep ignored cases separate and standalone Bifrost verification intact. Require each intended case once per required environment. Fail explicitly on empty required selections and missing required services, database connections or fixtures. Resolve failures at their owners. Once normal PR CI passes, restore nightly with maintainer authorization and verify a full run including its extra checks before relying on it for broader coverage.

**Measure from the first recovered runs.** Use job timestamps and existing summaries to separate queue time, tool and service setup, cache hits and misses, compilation and linking, tests, teardown and reporting. Include retries, skips, failures, the last required finish and total runner-minutes. Compare equivalent changes and environments. Prioritize the work delaying the result and report any increase in runner cost. No separate baseline campaign is required.

## Temporary CI recovery policy

**Closed on December 25, 2026.** The [recovery evidence](roadmap.md#landed-evidence) records the runs and the maintainer waiver for one nightly job. The [green CI merge rule](../../spec-driven-development.md#delivery-sequence) now applies without this exception. The rules below are kept as the record of what applied.

During Stage 1, any PR, including workflow and completion PRs, may proceed to review and merge with red CI only when the change meets its acceptance criteria and every remaining failure is demonstrably present on the base and outside the change’s scope. This temporary exception to the [green CI merge rule](../../spec-driven-development.md#delivery-sequence) needs no per-PR waiver.

For [CI recovery tasks](../../completed/2026/ci-recovery.md), cite this policy in the recovery spec and identify each task’s required proof before implementation. A failure the task is meant to fix always blocks that task. For example, locked installation failures can be unrelated to a completion PR but block the startup repair.

- **Before publishing**, run affected checks and obtain independent local PASS. Run all selected CI work on the PR. Preserve failure reporting, repository approvals and branch protection. Never skip work, turn a failure green or bypass a required GitHub check.
- **Before merging**, verify the final candidate. In the existing PR or task evidence, link the base and candidate revisions, passing proof and remaining failures. Group failures by cause and name the affected owner and remaining recovery outcome. Show the same cause on the base through a matching failure or direct evidence from its source or configuration. A newly reached failure alone proves nothing about its cause.
- **Block** on a regression, unexplained failure, missing proof of the change or lost coverage. Account for jobs prevented from running by a failed prerequisite and leave their results unverified. Recheck the comparison when the candidate or relevant base changes. The maintainer reviews this evidence as part of normal PR approval.
- **After merge**, confirm the reviewed change and its evidence on `main` before dependent work. Keep outstanding failures visible with their owners. A red run never counts toward [qualification](requirements.md#scope-and-elapsed-time).

The exception ends when normal PR verification and a complete recommissioned nightly pass with restored coverage, and cannot carry into Selection. Record those runs in the [roadmap](roadmap.md#1-recovery). The later timing targets do not extend the exception.

## Throughput on main

The [selector](../../../.github/scripts/select-ci.py) owns **what** the change requires. [`mise`](../../../mise.toml) owns **how** to prepare and run it locally and in CI. GitHub Actions owns **when and where** it runs, including event, runner, permissions and credentials. Keep task evidence in the packet and execution detail in run summaries and logs. Reuse Cargo and nextest. No additional scheduler or status database is needed.

```text
planned slice → focused local checks → independent PASS → draft PR
  → identify merge candidate → select required work → run independent jobs
  → ci complete → human approval → GitHub Merge Queue
  → verify combined candidate → automatic merge → confirm on main
```

### From a contributor to a draft PR

Use the existing [planning comprehension pass](../../spec-driven-development.md#independent-comprehension-pass) to catch oversized slices, duplicate proof and missing dependencies. Keep [readiness review](../../spec-driven-development.md#review-and-remediation) optional and preserve the [bounded direct fix](../../implementation-execution.md#change-contract) path. Requiring a separate `READY` verdict on every task would duplicate the scope review.

The writer runs [affected checks](../../../TESTING.md#which-lane-do-i-run) and applies the [assertion review rule](../../../AGENTS.md#testing). A full gate can run thousands of unrelated tests without expanding manual review. Required journeys, negative cases and failure investigation remain in scope.

After independent local PASS the contributor or authorized [delivery coordinator](../../spec-driven-development.md#delivery-sequence) opens one [draft PR](https://docs.github.com/en/pull-requests/reference/pull-requests#draft-pull-requests) to `main`. A short shared PR template can summarize the behavior, task or bounded fix, proof, independent verdict and remaining risks. Link existing evidence. Include the reviewed source revision so a record-only commit can be distinguished from new code.

### One candidate and one plan

1. **Pin the subject.** [Change detection](../../../.github/scripts/detect-changes.sh) verifies the checked-out PR merge commit against its event base and reviewed head parents. Compare base to that commit, retain both sides of renames, and read Cargo metadata and workflow inputs from that checkout. Carry base, head and tested SHA into the job summary. Every consumer tests that candidate. If the merge cannot be identified, stop with a diagnostic. A full run on a different tree cannot establish acceptance.
2. **Resolve consumers.** [The selector](../../../.github/scripts/select-ci.py) retains the complete path list and excludes delivery records from product classification. Preserve positive ownership matches such as `architecture/bifrost-design.md`. Combine the obligations of [actual consumers](research/monorepo.md#routing-after-the-crate-split) across packages, shipped dependents, test targets, fixtures, generated surfaces, platforms and images. Allow an empty product plan only when every input is proven to require no product checks. Keep full selection for global inputs, mixed Bifrost and other Rust, and uncertain impact on a known tree.
3. **Plan once.** Have the selector return the required lanes and environment combinations in detection. Actions maps these to runners and matrices, removing the separate [matrix planning dispatch](../../../.github/workflows/lints-test.yml#L55). Preserve the event-specific Python and OS combinations, including Linux coverage supplied by full shards. Include required UI, docs, image and dependent build jobs. Identify each selected job by its logical role and matrix values, including partition where applicable. Emit the plan and reasons through existing outputs and summaries. The runner and final check consume the same plan.
4. **Run only selected work.** Start independent jobs together. Retain actual build dependencies such as the Rocky bundle before its image. Prepare only required tools and services. Cancel superseded runs of the same PR. Different PRs remain independent. Surface the first actionable failure immediately and preserve results from other independent jobs.

For example, a Scribe test with its task and closure records should have the same obligations as the test alone. `verify:bifrost` can stand alone only if it executes those obligations. A shared outbox edit must still reach its server consumers and images. A rename from production into a record directory still selects the old owner. A later push adding only proof to a product PR checks the cumulative change on the new revision.

Extend [`mise run check:ci-selection`](../../../mise.toml#L1562) to detect references to retired packages such as [`wyrd-auth-check`](../../../.github/scripts/select-ci.py#L130), missing targets and unresolved lanes against the checked-out workspace. Exercise the [registry, identity UI and outbox routes](research/monorepo.md#routing-after-the-crate-split) against independent expectations. Keep full coverage until the narrower route demonstrates the same required proof.

### What a passing check means

Keep [`ci complete`](../../../.github/workflows/lints-test.yml#L407) as the single stable required CI result. Run the decision even after a dependency failure. Require successful detection and a valid plan. For each selected non-matrix job, check the [dependency result](https://docs.github.com/en/actions/reference/workflows-and-actions/contexts#needs-context). A [skipped job can appear successful](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-jobs-with-conditions), so an unselected job is the only permitted skip.

A matrix-level status cannot show a missing partition. Compare planned identities with [actual workflow jobs](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run-attempt) using read-only run metadata in the final job. Give only that job `actions: read` for this lookup. Match unique matrix names across all pages. First prove the lookup works for fork PRs, skipped jobs and retries. For a [partial rerun](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs), the newest attempt for each job wins. Retain an untouched success only within the same run, unchanged candidate and plan. Missing, ambiguous, skipped, cancelled or failed required work prevents PASS. Report the missing job or failed lane. An unavailable job listing is an infrastructure failure.

The lane owner must fail on an empty required selection, wrong target, missing fixture or missing environment. Job success cannot prove a selector was complete. Check independent expected coverage against actual commands and executed cases at each routing change and during full qualification. Keep runtime accounting in existing runners and summaries. Avoid a second repository-wide discovery pass on every PR.

### Human review and integration

Outside the [temporary recovery policy](#temporary-ci-recovery-policy), keep the PR in draft until local evidence matches the source and all required checks pass for its current candidate. The contributor or authorized coordinator then marks it ready and requests human review. If the head changes while checks are running, discard the stale result. For a later source fix, return the same PR to draft. Follow the [review and remediation guidance](../../spec-driven-development.md#review-and-remediation) before updating the PR.

### GitHub Merge Queue

**Agreed target for `main`.** Once CI is reliable and fast, require `ci complete` from GitHub Actions, one human approval and resolved conversations. Retain stale approval dismissal. The maintainer or authorized coordinator queues the approved PR. GitHub owns integration and automatic merge. Contributors remain responsible for local review and evidence. No CI job needs permission to approve, merge, publish or access deployment credentials. Forks awaiting workflow approval remain pending.

1. **Test the combined change.** Add [`merge_group` checks](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue) to every required workflow. The [current workflow](../../../.github/workflows/lints-test.yml#L3) handles only PRs and pushes. Verify the checkout matches the group head and diff the group base against that head. This includes earlier queued changes. Reuse the [same selector and jobs](#one-candidate-and-one-plan) with PR verification requirements. Keep queue runs independent of PR cancellation.
2. **Decide on that revision.** Report `ci complete` against the group head. An earlier PR result cannot prove the combination. For example, if a Bifrost edit and an unrelated Rust change enter one group, their combined diff requires the full gate even if each PR passed scoped checks. If GitHub rebuilds a group, verify the new candidate. A missing, failed or cancelled required result prevents that candidate from landing. Diagnose the failure before retrying. Route code fixes through the existing PR and local review.
3. **Confirm integration.** GitHub merges automatically when the group passes and required approvals and protections hold. Confirm each landed patch and its evidence on `main` before starting dependent slices. Keep independent work moving while the queue runs.

After all slices land, [verify the integrated change](../../spec-driven-development.md#final-change-verification) on `main` using the existing review evidence.

### Workflow ownership

| Event | Responsibility |
|---|---|
| PR and push to `main` | [Lint and test](../../../.github/workflows/lints-test.yml) verifies the proposed merge on a PR and the landed diff from `before` to the pushed SHA on `main`. Add combined candidates only during queue rollout. |
| Every push to `main` | [Storage](../../../.github/workflows/storage-integration-cloud.yml) and [KMS](../../../.github/workflows/kms-integration-cloud.yml) run with live credentials in their own environments. Keep credentials out of PRs and preserve [local pre-merge proof](../../../TESTING.md#which-lane-do-i-run). |
| Nightly and manual dispatch | [Nightly](../../../.github/workflows/nightly.yml) runs all gate shards and isolated Postgres checks. Reuse the full PR shard assignment. Missing cases and failed lanes break the qualification sequence. |
| Weekly and manual dispatch | [Performance qualification](../../../.github/workflows/performance.yml) retains its separate schedule and scope. Report failures independently of ordinary PR latency. |
| Push to `main` and published release | [Release](../../../.github/workflows/release.yml) builds all deliverables on push and can supersede older push builds. Publish only on the release event with matching [artifact evidence](../../../architecture/operations/deployment-and-release.md#release-evidence). Correct the conflicting [affected-only description](../../../TESTING.md#L216) during recovery. |
| Matching pushes to `main` and manual dispatch | [Docs deployment](../../../.github/workflows/publish-docs.yml) retains its path filters and publication permissions. Check the inputs against the selector's docs ownership. |
| Temporary diagnosis | Retired. [PR #276](https://github.com/bohmian-ai/wyrd/pull/276) removed `ci-debug.yml`, `ci:diagnose-build` and the recorder after normal CI verified the same builds. Seven workflows remain. |

Count post-merge runner demand when diagnosing PR queue time. The affected image selection in PR CI does not narrow the separate all-deliverables release build. Changing that policy would need its own release decision. If a landed check fails, pause work that depends on the failed behavior and route the failure to its owner. A documented downstream failure during recovery leaves independently verified repairs usable. The maintainer decides whether to revert or repair. A later green unrelated run cannot close that failure.

## Local commands and shared preparation

At `a02f50470`, [`mise.toml`](../../../mise.toml) declares 286 tasks, 152 hidden. The [full gate](../../../mise.toml#L2313) groups eight shards into seven CI jobs. Measure actual starts, builds and elapsed time before claiming savings.

- **Give contributors one local interface to inspect and run the CI selection.** Reuse the same base, candidate and selector, and identify checks that still need hosted runners. Keep focused commands for individual edits. Use [`dev:check`, `dev:lint` and `dev:test`](../../../mise.toml#L85) for a single Rust library, `dev:journey` for a specific real server target and filter, and the owning SDK, UI or `verify:<scope>` lane for broader behavior. Keep [`TESTING.md`](../../../TESTING.md#which-lane-do-i-run) authoritative for required checks. Preserve standalone commands and reserve `gate` for broad verification.
- **Prepare compatible inputs once per checkout.** The [CI lane loop](../../../.github/workflows/lints-test.yml#L130) can invoke separate task graphs. Resolve common prerequisites before their consumers and retain setup for standalone calls. Reuse [`ui:build:spa`](../../../mise.toml#L1818) and prepare Chromium once for compatible [identity and board journeys](../../../mise.toml#L1325). Keep core and provider cases and their distinct environments. A successful build never substitutes for a journey.
- **Keep one owner per build.** [`impl:warm:server`](../../../mise.toml#L118) repeats the Cargo build already owned by [`build:server`](../../../mise.toml#L1357). Reuse that owner, including its first launch. Check callers, flags, features, environments and working directories before retiring redundant internal wrappers. Keep distinct installations where lockfiles or outputs differ. Set no command-count quota.
- **Share services only where isolation permits.** Measure Postgres starts and peak connections. Reuse the service lifecycle for compatible invocations within the [approved isolation rules](requirements.md#server-and-setup-reuse). Preserve fresh databases, migrations, restarts and cleanup wherever required.

## Compiled workspaces

**Agreed direction.** [Select the consuming target before compilation](compiled-builds.md#carry-one-selection-through-both-tools). Pass the same package, target, features and environment to Clippy and the owning test runner. A test-name filter alone can still build ten executables. A registry test confined to one target should build that target against its real server. A fixture shared with a browser, emulator or container keeps those consumers.

For scoped production and test changes, compile and lint the affected targets and their transitive consumers. Build their prerequisites and preserve required feature combinations and environments. Keep format, dependency and governance checks. Keep workspace Clippy for full runs and whenever ownership or feature coverage is uncertain. Unrelated lint failures may surface later. Update the [current workspace check rule](../../../TESTING.md#what-ci-selects) alongside the first route. Review every workspace member [starting with semver](compiled-builds.md#one-library-on-a-developers-machine). Isolate all qualifying crates while preserving compatible family and server feature reuse.

Use locked tool installation once per checkout. Serialize Cargo on shared targets and incompatible package writes. Keep embedded and unembedded outputs distinct. Preserve the [cache boundary](../../../.github/actions/setup-rust-ci/action.yml#L22) with one successful writer per compatible key and backend. PRs save in their own scope. A cache miss rebuilds and a hit still runs the required tests.

Measure where the last job spends time before adding shared infrastructure. [Compiler caching and executable archives](compiled-builds.md#when-to-share-outputs-across-workers) address different costs. An archive must [work from another checkout](compiled-builds.md#running-from-a-different-checkout) with matching binaries, a real worker result and an SDK fixture read. Compare each pilot against the current path on equivalent inputs. Require complete coverage and an earlier final result including build, transfer and restore time within the [runner budget](requirements.md#monorepo-and-ci-workflow).

## Test execution and isolation

- Retire a duplicate with the proof that survives it. Consolidate a journey with its labeled triggers, assertions and selectors. Retain disputed cases. The [52 deletion and 990 consolidation candidates](research/reduction-candidates.csv) overlap the journey audit. Avoided starts and repeated executions do not reduce source counts.
- Share a fixture with one real consumer first. Keep installed CLI databases empty at startup for migration and restart. Python and TypeScript retain framework fixtures and named outcomes. Only [eligible Rust SDK journeys](../../../TESTING.md#tenant-isolation-for-rust-sdk-journeys) can share a deployment. Give each attempt its own tenant and Service key. Keep global controls, cold state, concurrency probes and recovery isolated.
- The invocation owner releases processes, listeners, databases and temporary state on success, failure and cancellation. Failed setup fails its selection. Preserve the original error alongside cleanup failures. Revert an unsafe sharing optimization to isolated execution through a reviewed change.
- [Partition Rust families](research/workflow.md#distributing-rust-family-tests) by measured finish times across compatible standard GitHub-hosted workers, and split the combined TypeScript and Rust journey job off AWS RunsOn onto standard GitHub-hosted `ubuntu-24.04` runners so normal PR, push, and nightly CI incur zero RunsOn spend. Reserve AWS RunsOn strictly for `--profile dist` LTO builds where standard hosted runners time out. Use the same assignment for full PRs and nightly, restricted to selected packages for scoped runs. Compare ordinary and ignored cases, features and boot counts with the recovered coverage within the [runner budget](requirements.md#monorepo-and-ci-workflow).

## Release and verification

Keep the [approved qualification method](requirements.md#scope-and-elapsed-time). Require three consecutive complete warm local gates and, independently, three consecutive complete full CI workflows, each strictly below 3,600 seconds. Include setup, rebuilds and cleanup plus CI queues and reporting. Report full PR and nightly observations separately, cold local results separately and all failed attempts. No pre-change timing run is required.

Compare net declarations including additions against the [10,387-declaration census](research/workflow.md#what-was-scanned). Report any shortfall. Preserve real SDK, HTTP, MCP, CLI and browser journeys, [principal isolation](../../../architecture/wyrd-security-posture.md#principal-and-credential-lifecycle) and the [migration contract](../../../architecture/operations/deployment-and-release.md#migration-contract).

## Rollout

The [roadmap](roadmap.md) groups the approved requirements by stage. Each change has one spec and one plan across its task PRs. The ten-minute scoped feedback objective, contributor handoff and merge queue are initiative decisions outside the original full-gate specification.

1. **Recovery.** [Restore startup and coverage](#restore-ci-against-the-current-codebase). Confirm normal PR and full nightly results on identified revisions. Track independent release, cloud, docs and performance failures at their owners. Keep broader checks in place until their replacements are verified.
2. **Selection.** Check the tested merge, actual consumers and required results against [selection tests](../../../.github/scripts/tests/test-detect-changes.sh) and real workflow evidence. Compare plans with and without records. Prove shared inputs retain their consumers and missing required work blocks success. Roll back faulty narrowing to the last complete selection.
3. **Commands and compilation.** Apply the [Stage 3 decisions](../../active/ci-compilation/design/notes.md#agreed-decisions) to every scoped Rust route. Verify [focused and aggregate commands](#local-commands-and-shared-preparation) reach their intended targets. Compare setup counts, compilation, linking and transfer costs. Adopt performance changes that preserve coverage and shorten the last required job.
4. **Execution.** Remove duplicate work, isolate shared setup and balance existing workers. Demonstrate [scoped feedback](#outcome) and [full-run performance](#release-and-verification) separately. With sparse PR traffic, report representative runs and sample size without claiming a population percentile.
5. **Integration.** Use complete recovery evidence, the two full-run qualification sequences and the scoped feedback report for the maintainer’s rollout decision. The ten-minute objective remains diagnostic. Validate [queue verification](#github-merge-queue) with a passing group, a failed combination and a superseded candidate. Enable required checks and the queue together on `main` with maintainer authorization. Keep the check name stable. If verification breaks, pause integration and repair or roll back the workflow without bypassing checks. Existing bypass privileges remain unchanged.
