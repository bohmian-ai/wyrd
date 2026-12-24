---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-001, REQ-004]
depends_on: []
---

# Restore locked startup from a clean checkout

Start from current `main`. The [failed push](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497)
reached selection but stopped during installation. Include the approved
packet with this first recovery slice.
[Detection and installation](../design/notes.md#locked-startup) must agree
on the installer, lock and referenced files in every checkout. Land them
together so a valid revision never depends on a prior runner's cache.
Estimate 150–350 handwritten lines plus generated lock data.

All tasks follow the [between-merge rules](../spec.md#between-merges-and-scope-limits).
Run selected CI and confirm each merged result on `main` before relying
on it. Only proved downstream defects outside the repair can remain red.

## Acceptance

1. **Reject incomplete inputs (REQ-001).** With the pinned mise release,
   regenerate the [CMake entries](../../../../mise.lock#L38) and
   [pnpm graph](../../../../mise.lock#L74). Exercise PR and push
   [detection](../../../../.github/workflows/lints-test.yml#L20) with valid
   inputs, then a missing checksum, missing graph and changed graph. The
   offline check needs no project tools. Each defect names the bad input
   and prevents build dispatch. Valid inputs reach normal selection.
2. **Prove real installs (REQ-001).** With empty data and download caches,
   verify locked downloads on Linux x64, Linux arm64 and macOS arm64.
   [Shared Rust](../../../../.github/actions/setup-rust-ci/action.yml#L72)
   starts a selected lane, the Node/pnpm UI job starts `mise run ui:check`,
   and the Rocky 9 container starts its bundle build with Rust, protoc,
   CMake, Node and pnpm. Preserve configured versions, caller caches and
   tool subsets. Share only mise setup. No lock input may change.
3. **Check other callers (REQ-001, REQ-004).** Trace release and docs
   through installation, including protoc alone. Reuse equivalent setup
   proof without publishing. Run `mise run check:ci-selection` for the
   detection change. Give TASK-002 the first recovered run link, tested
   SHA, job attempts, cache results and available logs, including failures.
   A later base defect cannot excuse a missing command start.
