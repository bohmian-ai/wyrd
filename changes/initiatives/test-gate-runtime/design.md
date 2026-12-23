# Wyrd CI delivery architecture

Status: exploring

Start with the [roadmap](roadmap.md) to see which change is active. This design owns shared decisions across changes. [Revision 2](requirements.md) retains the approved runtime and coverage obligations. The [original design and audits](research/notes.md) explain their rationale.

## Outcome

**Priority is restoring fast, reliable CI.** Fix startup, select the right work, reduce compilation and speed up execution, in that order. GitHub Merge Queue is the final integration mechanism. Keep current branch settings during the repairs and skip an interim rollout of strict branch updates.

A contributor should be able to hand a maintainer one small, independently mergeable change with evidence of the behavior, independent local review and a trustworthy CI result for the proposed merge. An agent and a human follow the same path. A maintainer can spend review time on product behavior, ownership and risk. The unit of integration is a reviewed slice. A feature can span several slices.

Keep three measures separate.

| Question | Measure |
|---|---|
| How soon can a contributor act? | The agreed [feedback objective](compiled-builds.md#feedback-and-throughput) is a required result within ten minutes of workflow creation for 90% of ordinary scoped product PR runs, including queues and setup. Report by change class. |
| How soon does work land? | Follow first commit → local PASS → draft PR → ready for review → approval → queue entry → verified merge. Measure queue wait and merge-group verification separately from PR feedback, repairs and human review. Use existing timestamps and leave unobserved intervals unknown. |
| Is the complete suite faster and still credible? | Keep the [approved full-run and coverage requirements](requirements.md#scope-and-elapsed-time) and the 10–20% net test reduction goal. Speed never excuses missing coverage. |

The ten-minute objective guides optimization, consistent with [DORA's guidance on continuous integration](https://dora.dev/capabilities/continuous-integration/). It imposes no timeout. Measure from creation to a conclusive result for the selected product checks, including retries. Infrastructure failures and missing results miss the target. Report superseded runs, record-only changes and full runs separately with counts and runner-minutes. Track first-pass rate, repair rounds, reversions and escaped defects with merge frequency.

## What fails today

- [Historical CI evidence](research/workflow.md#time-evidence) shows older successful full workflows over an hour and a newer run that failed before testing. These are different failures. Neither establishes current scoped latency.
- [The selector experiment](compiled-builds.md#keep-review-evidence-neutral) shows that adding review notes to a Bifrost test expands one Linux job to six plus platform and image jobs. This measures planned work. The reverse error also matters. A shared outbox edit can match the shortcut despite affecting server packages.
- [PR detection](../../../.github/workflows/lints-test.yml#L42) compares the event base and branch tip. The [default checkout](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#how-the-merge-branch-affects-your-workflow) tests their synthetic merge. [Aggregation](../../../.github/scripts/verify-required-jobs.sh) accepts any skipped job. A green result alone cannot tell a maintainer whether the intended jobs ran.
- At the December 23, 2026 inspection, `main` required one approval with stale approvals dismissed, but no required status check or conversation resolution. The [delivery workflow](../../spec-driven-development.md#delivery-sequence) asks contributors to check results before merging. The repository does not yet enforce that handoff.

## Throughput on main

Retain GitHub Actions, `mise`, Cargo and nextest. The existing selector decides what to run. The existing workflows execute it. GitHub holds the PR, checks and approval. Keep task evidence in the packet and execution detail in run summaries and logs. No additional scheduler or status database is needed.

```text
approved slice → focused local checks → independent PASS → draft PR
  → identify merge candidate → select required work → run independent jobs
  → ci complete → human approval → GitHub Merge Queue
  → verify combined candidate → automatic merge → confirm on main
```

### From a contributor to a draft PR

**Proposed handoff.** Have the [planning reader](../../spec-driven-development.md#independent-comprehension-pass) check scope, dependencies and proof against actual owners and tests once per packet. Record `READY` on each passing task before assigning a writer. Return excessive or missing work for correction and recheck only affected tasks. This replaces optional readiness for planned work. Keep the [bounded direct fix](../../implementation-execution.md#change-contract) path for work without a packet. No extra spec or readiness document.

The writer runs [affected checks](../../../TESTING.md#which-lane-do-i-run). Review the assertions supporting the claim, changed assertions and affected regression coverage. A broad required lane may execute unrelated tests. Narrowing the instruction to inspect [every executed assertion](../../../AGENTS.md#testing) would require a standards update. Preserve all required journeys and negative cases.

After independent local PASS the contributor or authorized [delivery coordinator](../../../.agents/skills/wyrd-deliver/SKILL.md) opens one [draft PR](https://docs.github.com/en/pull-requests/reference/pull-requests#draft-pull-requests) to `main`. A short shared PR template describes the behavior, task or bounded fix, proof, independent verdict and remaining risks. Link existing evidence. A human can fill it in without running Wyrd skills. Include the reviewed source revision so a record-only commit can be distinguished from new code.

### One candidate and one plan

1. **Pin the subject.** [Change detection](../../../.github/scripts/detect-changes.sh) verifies the checked-out PR merge commit against its event base and reviewed head parents. Compare base to that commit, retain both sides of renames, and read Cargo metadata and workflow inputs from that checkout. Carry base, head and tested SHA into the job summary. Every consumer tests that candidate. If the merge cannot be identified, stop with a diagnostic. A full run on a different tree cannot establish acceptance.
2. **Resolve consumers.** [The selector](../../../.github/scripts/select-ci.py) retains the complete path list and excludes delivery records from product classification. Preserve positive ownership matches such as `architecture/bifrost-design.md`. Combine the obligations of [actual consumers](research/monorepo.md#routing-after-the-crate-split) across packages, shipped dependents, test targets, fixtures, generated surfaces, platforms and images. Allow an empty product plan only when every input is proven to require no product checks. Keep full selection for global inputs, mixed Bifrost and other Rust, and uncertain impact on a known tree.
3. **Plan once.** Produce Linux jobs and SDK matrices in detection, removing the separate [matrix planning dispatch](../../../.github/workflows/lints-test.yml#L55). Preserve the actual event-specific Python and OS combinations, including Linux coverage supplied by full shards. Include required UI, docs, image and dependent build jobs. Identify each selected job by its logical role and matrix values, including partition where applicable. Emit the plan and reasons through existing outputs and summaries. The runner and final check consume the same plan.
4. **Run only selected work.** Start independent jobs together. Retain actual build dependencies such as the Rocky bundle before its image. Prepare only required tools and services. Cancel superseded runs of the same PR. Different PRs remain independent. Surface the first actionable failure immediately and preserve results from other independent jobs.

For example, a Scribe test with its task and closure records should have the same obligations as the test alone. `verify:bifrost` can stand alone only if it executes those obligations. A shared outbox edit must still reach its server consumers and images. A rename from production into a record directory still selects the old owner. A later push adding only proof to a product PR checks the cumulative change on the new revision.

### What a passing check means

**Proposed implementation boundary.** Keep [`ci complete`](../../../.github/workflows/lints-test.yml#L407) as the single stable required CI result. Run the decision even after a dependency failure. Require successful detection and a valid plan. For each selected non-matrix job, check the [dependency result](https://docs.github.com/en/actions/reference/workflows-and-actions/contexts#needs-context). A [skipped job can appear successful](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-jobs-with-conditions), so an unselected job is the only permitted skip.

A matrix-level status cannot show a missing partition. Compare planned identities with [actual workflow jobs](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run-attempt) using read-only run metadata in the final job. Give only that job `actions: read` for this lookup. Match unique matrix names across all pages. First prove the lookup works for fork PRs, skipped jobs and retries. For a [partial rerun](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs), the newest attempt for each job wins. Retain an untouched success only within the same run, unchanged candidate and plan. Missing, ambiguous, skipped, cancelled or failed required work prevents PASS. Report the missing job or failed lane. An unavailable job listing is an infrastructure failure.

The lane owner must fail on an empty required selection, wrong target, missing fixture or missing environment. Job success cannot prove a selector was complete. Check independent expected coverage against actual commands and executed cases at each routing change and during full qualification. Keep runtime accounting in existing runners and summaries. Avoid a second repository-wide discovery pass on every PR.

### Human review and integration

Keep the PR in draft until local evidence matches the source and all required checks pass for its current candidate. The contributor or authorized coordinator then marks it ready and requests human review. If the head changes while checks are running, discard the stale result. For a later source fix, return the same PR to draft. The original writer repairs it and one independent validator checks closure before the next push. Recheck impacted sibling paths. Preserve the [two-repair limit](../../spec-driven-development.md#record-the-verdict-before-handoff) across CI failures and sessions. A runner outage needs infrastructure recovery. Retrying unchanged work consumes no repair round.

### GitHub Merge Queue

**Agreed target for `main`.** Once CI is reliable and fast, require `ci complete` from GitHub Actions, one human approval and resolved conversations. Retain stale approval dismissal. The maintainer or authorized coordinator queues the approved PR. GitHub owns integration and automatic merge. Contributors remain responsible for local review and evidence. No CI job needs permission to approve, merge, publish or access deployment credentials. Forks awaiting workflow approval remain pending.

1. **Test the combined change.** Add [`merge_group` checks](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue) to every required workflow. The [current workflow](../../../.github/workflows/lints-test.yml#L3) handles only PRs and pushes. Verify the checkout matches the group head and diff the group base against that head. This includes earlier queued changes. Reuse the [same selector and jobs](#one-candidate-and-one-plan) with PR verification requirements. Keep queue runs independent of PR cancellation.
2. **Decide on that revision.** Report `ci complete` against the group head. An earlier PR result cannot prove the combination. For example, if a Bifrost edit and an unrelated Rust change enter one group, their combined diff requires the full gate even if each PR passed scoped checks. If GitHub rebuilds a group, verify the new candidate. A missing, failed or cancelled required result prevents that candidate from landing. Diagnose the failure before retrying. Route code fixes through the existing PR and local review.
3. **Confirm integration.** GitHub merges automatically when the group passes and required approvals and protections hold. Confirm each landed patch and its evidence on `main` before starting dependent slices. Keep independent work moving while the queue runs.

Finish the [integrated change review](../../spec-driven-development.md#final-change-verification) once when authorized. Reuse combined review for an eligible single-slice change. A post-merge defect gets a focused corrective PR from current `main` with its finding history intact.

### After merge

| Event | Responsibility |
|---|---|
| Push to `main` | [Verify the landed diff](../../../.github/workflows/lints-test.yml) from `before` to the pushed SHA. Preserve affected [storage](../../../.github/workflows/storage-integration-cloud.yml) and [KMS](../../../.github/workflows/kms-integration-cloud.yml) checks in their credentialed workflows. Keep any required [local pre-merge proof](../../../TESTING.md#which-lane-do-i-run). |
| Nightly | [Run all gate shards and isolated Postgres checks](../../../.github/workflows/nightly.yml). Reuse the full PR shard assignment. A missed case or failed lane breaks the qualification sequence and goes to its owner. Preserve [scheduled performance qualification](../../../.github/workflows/performance.yml). |
| Distribution | [Release builds](../../../.github/workflows/release.yml) currently build all deliverables on pushes to `main` and can supersede older push builds. Publication remains a separate release event with matching artifact evidence. [Docs deployment](../../../.github/workflows/publish-docs.yml) keeps its own triggers. Preserve [release evidence](../../../architecture/operations/deployment-and-release.md#release-evidence). |

Count post-merge runner demand when diagnosing PR queue time. The affected image selection in PR CI does not narrow the separate all-deliverables release build. Changing that policy would need its own release decision. If a landed check fails, pause affected work and route the failure to its owner. The maintainer decides whether to revert or repair. A later green unrelated run cannot close that failure.

## Compiled workspaces

**Agreed direction.** [Select the consuming target before compilation](compiled-builds.md#carry-one-selection-through-both-tools). Pass the same package, target, features and environment to Clippy and the owning test runner. A test-name filter alone can still build ten executables. A registry test confined to one target should build that target against its real server. A fixture shared with a browser, emulator or container keeps those consumers.

For proven test-only changes, narrow Clippy to the owners and actual consumers. Keep format, dependency and governance checks. Keep workspace Clippy for production, full and uncertain runs. Unrelated lint failures may surface later. Update the [current workspace check rule](../../../TESTING.md#what-ci-selects) alongside the first route. The independent [lightweight library pilot](compiled-builds.md#one-library-on-a-developers-machine) must preserve server feature reuse.

Use [locked setup](../../active/ci-locked-setup/design/notes.md) once per checkout. Serialize Cargo on shared targets and incompatible package writes. Keep embedded and unembedded outputs distinct. Preserve the [cache boundary](../../../.github/actions/setup-rust-ci/action.yml#L22) with one successful writer per compatible key and backend. PRs save in their own scope. A cache miss rebuilds and a hit still runs the required tests.

Measure where the last job spends time before adding shared infrastructure. [Compiler caching and executable archives](compiled-builds.md#when-to-share-outputs-across-workers) address different costs. An archive must [work from another checkout](compiled-builds.md#running-from-a-different-checkout) with matching binaries, a real worker result and an SDK fixture read. Compare each pilot against the current path on equivalent inputs. Require complete coverage and an earlier final result including build, transfer and restore time within the [runner budget](requirements.md#monorepo-and-ci-workflow).

## Test execution and isolation

- Retire a duplicate with the proof that survives it. Consolidate a journey with its labeled triggers, assertions and selectors. Retain disputed cases. The [52 deletion and 990 consolidation candidates](research/reduction-candidates.csv) overlap the journey audit. Avoided starts and repeated executions do not reduce source counts.
- Share a fixture with one real consumer first. Keep installed CLI databases empty at startup for migration and restart. Python and TypeScript retain framework fixtures and named outcomes. Only [eligible Rust SDK journeys](../../../TESTING.md#tenant-isolation-for-rust-sdk-journeys) can share a deployment. Give each attempt its own tenant and Service key. Keep global controls, cold state, concurrency probes and recovery isolated.
- The invocation owner releases processes, listeners, databases and temporary state on success, failure and cancellation. Failed setup fails its selection. Preserve the original error alongside cleanup failures. Revert an unsafe sharing optimization to isolated execution through a reviewed change.
- [Partition Rust families](research/workflow.md#distributing-rust-family-tests) by measured finish times across compatible existing workers. Use the same assignment for full PRs and nightly, restricted to selected packages for scoped runs. Reconcile ordinary and ignored cases, features, boot counts and missing prerequisites. Restore the ordinary Oracle cases before claiming complete coverage.

## Release and verification

Keep the [approved qualification method](requirements.md#scope-and-elapsed-time). Require three consecutive complete warm local gates and, independently, three consecutive complete full CI workflows, each strictly below 3,600 seconds. Include setup, rebuilds and cleanup plus CI queues and reporting. Report full PR and nightly observations separately, cold local results separately and all failed attempts. No pre-change timing run is required.

Compare net declarations including additions against the [10,387-declaration census](research/workflow.md#what-was-scanned). Report any shortfall. Preserve real SDK, HTTP, MCP, CLI and browser journeys, [principal isolation](../../../architecture/wyrd-security-posture.md#principal-and-credential-lifecycle) and the [migration contract](../../../architecture/operations/deployment-and-release.md#migration-contract).

## Rollout

The [roadmap](roadmap.md) assigns the approved requirements to independent outcomes. The ten-minute scoped feedback objective, contributor handoff and merge queue are initiative decisions outside the original full-gate specification. Each selected change carries its own scope and approval.

1. **Reliability.** Restore [locked installation](../../active/ci-locked-setup/design/notes.md) first. Verify both shared and UI setup reach their assigned commands from a clean checkout with checksum verification enabled. Resolve remaining required failures until CI is green.
2. **Selection.** Check the tested merge, actual consumers and required results against [selection tests](../../../.github/scripts/tests/test-detect-changes.sh) and real workflow evidence. Compare plans with and without records. Prove shared inputs retain their consumers and missing required work blocks success. Roll back faulty narrowing to the last complete selection.
3. **Compilation.** Select targets before building. Measure repeat compilation, linking and transfer costs. Adopt only improvements that preserve coverage and shorten the last required job.
4. **Execution.** Remove duplicate work, isolate shared setup and balance existing workers. Demonstrate [scoped feedback](#outcome) and [full-run performance](#release-and-verification) separately. With sparse PR traffic, report representative runs and sample size without claiming a population percentile.
5. **Integration.** Once the preceding work establishes reliable, fast CI, validate [queue verification](#github-merge-queue) with a passing group, a failed combination and a superseded candidate. Enable required checks and the queue together on `main` with maintainer authorization. Keep the check name stable. If verification breaks, pause integration and repair or roll back the workflow without bypassing checks. Existing bypass privileges remain unchanged.
