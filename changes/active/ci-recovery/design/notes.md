# Recover trustworthy CI on the current codebase

Status: exploring

## Outcome

A contributor can submit a change and see which checks ran on its revision,
what failed and how much time and runner capacity they used. A maintainer
can verify that the full suite covers its intended cases and that nightly
runs the additional checks. This is one [recovery change](../../../initiatives/test-gate-runtime/roadmap.md#1-recovery)
with one spec and multiple independently reviewed PRs.

## From startup to verified coverage

Use the [workflow ownership table](../../../initiatives/test-gate-runtime/design.md#workflow-ownership)
to reconcile all eight workflows with current `main`. Follow each event
through checkout, installation and its actual commands to packages, targets,
features, services and results. Preserve the existing trigger, credential
and publication boundaries. Verify the commands against their owners even
when the latest run stopped before reaching them.

Collect [time and cost evidence](../../../initiatives/test-gate-runtime/design.md#restore-ci-against-the-current-codebase)
from the first working runs. Keep broad verification in place. Compare
collected and executed cases with independent lane and journey expectations
under [revision 2](../../../initiatives/test-gate-runtime/requirements.md#scope-and-elapsed-time).
In particular, restore ordinary Oracle discovery with `test-support` while
retaining the ignored and standalone paths. Missing prerequisites or empty
required selections must fail visibly.

Once normal PR CI passes, obtain maintainer authorization to restore nightly.
Confirm the full shards and isolated Postgres checks on the tested revision.
Record the [recovery exit evidence](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
on the roadmap. Keep the approved runtime qualification and later selection,
compilation, execution and Merge Queue work on the initiative roadmap.

## Locked startup

A clean checkout reaches its assigned command through shared Rust, UI and Rocky
bundle setup with locked installation and checksum verification enabled.
This establishes the fresh install obligation in [REQ-13](../../../initiatives/test-gate-runtime/requirements.md#monorepo-and-ci-workflow).

At `a02f50470`, [CMake](../../../../mise.lock#L38) has download URLs without
checksums for all three supported platforms. The [pnpm entry](../../../../mise.lock#L74)
references `.mise/locks/npm-pnpm/11.4.0`, absent from the commit. Repairing
CMake alone leaves all three paths without pnpm. Repairing pnpm alone leaves
the full and bundle installs without CMake verification.

### Installation flow

1. Keep the [tool versions and platforms](../../../../mise.toml#L19). Use one
   pinned mise release to regenerate the affected lock entries and pnpm
   dependency files. Review and land the generated files together so a fresh
   checkout contains the graph matching the recorded digest.
2. In [PR and push detection](../../../../.github/workflows/lints-test.yml#L20),
   bootstrap only mise and use its [offline lock check](https://mise.jdx.dev/dev-tools/mise-lock.html#checking-the-lockfile)
   before dispatching builds. A missing checksum or missing or altered pnpm
   graph must fail detection with the affected input identified. Keep the
   selector responsible for job selection. Avoid a second lock parser or job.
3. Use the same [mise version input](https://github.com/jdx/mise-action/blob/v5/action.yml)
   for detection and installs. Share only the mise step across callers.
   The full Rust action also manages disk, swap and Rust caches, which the UI
   and Rocky jobs do not need. Preserve each caller’s tool selection, cache
   policy and `MISE_LOCKED=true`. Never repair the lock during CI.

### Startup proof

Use clean checkouts with empty tool data and download caches. Confirm each
install verifies its inputs, leaves the lock and dependency files unchanged
and reaches the existing command.

| Path | Tools | Observable result |
|---|---|---|
| [Shared Rust](../../../../.github/actions/setup-rust-ci/action.yml#L72) | All configured tools | A [selected lane](../../../../.github/workflows/lints-test.yml#L130) starts through mise. |
| [UI](../../../../.github/workflows/lints-test.yml#L292) | Node and pnpm | `mise run ui:check` starts. |
| [Rocky Linux 9](../../../../.github/workflows/lints-test.yml#L339) | Rust, protoc, CMake, Node and pnpm | The existing bundle build starts in the container. |

Check [release](../../../../.github/workflows/release.yml) and
[docs](../../../../.github/workflows/publish-docs.yml#L54) at installation only,
including the protoc-only selection. Reuse equivalent shared setup evidence
across other workflows. No publishing, deployment or live credentials.
Verify detection rejects each missing input before workers start. A passing
static check alone cannot prove a downloaded artifact matches the lock.

The installed mise `2026.9.14` does not list `lock --check`. Choose the exact
pin during implementation by proving both rejection and clean installation
on the supported platforms. Keep the existing verification policy intact.

## Delivery

PR 1 lands these notes with the delivery baseline. After approval of the
recovery spec, plan the recovery tasks together. Start implementation from
the merged baseline. PR 2 restores locked startup. Its lock, generated
dependency files, pinned installer and detection check land together so
detection never rejects every build against an incomplete lock.

Apply the [temporary CI recovery policy](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy).
Run the full selected workflow. Merge once the startup proof above passes,
independent review and repository approvals are complete, and any remaining
red result is accounted for under that policy. Confirm startup on `main`
before relying on downstream verification.

For example, a lane may start and request a retired package. If the base
already selects that package and its workspace lacks it, link both facts
and the failing command in the PR. Route the defect to workflow reconciliation.
An install failure, a tool version mismatch, a required command that never
starts or an unexplained new failure blocks this repair.

Keep the packet open after PR 2. Continue with workflow reconciliation,
coverage and reporting under the same approved spec. Use the merged outputs
for dependent tasks and verify recovery once across the integrated result.
No product rollout or release is needed.
