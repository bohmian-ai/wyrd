# Restore locked CI installation

Status: exploring

## Outcome

A fresh checkout on a supported runner can install the pinned tools with verification enabled and enter its assigned job. The maintainer selected this first because the [recorded CI failure](../../../initiatives/test-gate-runtime/research/workflow.md#time-evidence) stopped the runner before testing. This change covers the fresh-install portion of [REQ-13](../../../initiatives/test-gate-runtime/requirements.md#monorepo-and-ci-workflow) in the [initiative roadmap](../../../initiatives/test-gate-runtime/roadmap.md#1-reliability).

## Failure and ownership

[mise.toml](../../../../mise.toml#L20) pins CMake 3.26.4 and pnpm 11.4.0 and names Linux x64, Linux arm64 and macOS arm64. The current checkout has two gaps.

| Input | What a fresh runner receives | Repair |
|---|---|---|
| [CMake](../../../../mise.lock#L38) | All three platform entries have download URLs without checksums. The recorded failure identifies Linux x64. | Refresh the metadata for the pinned release and verify the checksum for each platform's actual archive. |
| [pnpm](../../../../mise.lock#L72) | The lock records a digest and a path under `.mise/locks/npm-pnpm/11.4.0`. The referenced input is absent from Git and the working tree. | Include the complete generated input at the path emitted by mise, with its matching digest. |

The generated lock and its referenced files must travel together. A lock-only repair can leave CI dependent on local files. A pnpm-only repair can leave the full tool install blocked by CMake. Neither repair requires a change to test selection or scheduling.

## Checkout to first command

Use the existing `mise lock` generator to refresh the affected tools for the configured platforms. Preserve the tool pins, supported architectures and integrity checks. Review the generated file set against a checkout containing only repository files. Avoid hand-edited checksums, new installers, per-job downloads and unrelated tool upgrades.

- The [PR gate](../../../../.github/workflows/lints-test.yml#L107) and [nightly gate](../../../../.github/workflows/nightly.yml#L45) use the [shared setup action](../../../../.github/actions/setup-rust-ci/action.yml#L72). It installs tools before restoring the Rust cache. Both workflows keep `MISE_LOCKED=true`. Check that a fresh install reaches the actual selected lane. Include the existing macOS SDK and [Linux arm64 image](../../../../.github/workflows/lints-test.yml#L314) consumers when checking platform coverage.
- The [PR UI job](../../../../.github/workflows/lints-test.yml#L282) installs only Node and pnpm directly. Verify this separate path reaches `mise run ui:check` without inheriting files from the shared action.

The existing jobs own failure propagation. Missing required input or a digest mismatch must stop the affected setup before its consumer runs. Never fall back to an unlocked install. A cached success cannot establish that a clean checkout is sufficient.

## Evidence and release boundary

For each affected setup path, capture the runner platform, checkout revision, empty tool cache, verification result and first downstream command reached. Check that setup neither repairs the checkout nor borrows an untracked file. In an isolated copy, confirm missing pnpm input and mismatched checksum are rejected. Reuse equivalent job evidence under [verification scope](../../../../TESTING.md#which-lane-do-i-run).

This repair can ship independently once both installation paths work and their integrity checks hold. It establishes no timing result. Browser reuse, server builds, Oracle discovery, test reductions, runner allocation and the full runtime target remain on the [roadmap](../../../initiatives/test-gate-runtime/roadmap.md). No workflow permission, release policy or testing standard needs to change.
