---
id: TASK-001
kind: implementation
status: review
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

## Execution record

Tested the working tree on `b31ba8827`, whose crates, SDKs, docs and scripts
match base `2ac4f085e`. The pins are mise `2026.12.15` and
`jdx/mise-action@v5.6.2`, both only in
[`setup-mise`](../../../../.github/actions/setup-mise/action.yml).
Local runs used the published binary, checked against the release
`SHASUMS256.txt`, in a clean checkout under `/tmp` with an empty home and empty
data, cache, state, cargo and rustup directories. Installs set `MISE_LOCKED=true`.

### 1. Reject incomplete inputs: verified locally

- Before the fix, `mise lock --check` exited 1 and named the missing pnpm graph
  and the three CMake checksums. These are the inputs that stopped the
  [failed push](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497).
- `mise lock` added only the three CMake checksums and
  `.mise/locks/npm-pnpm/11.4.0`. The graph matches the digest already in the
  lock. A second run from the committed lock gave identical files.
- The `changes` job commands, `mise lock --check` then `detect-changes.sh`, ran
  without network access (`unshare -rn`). No case installed a tool or changed
  an input.

| Input | Exit | Result |
|---|---|---|
| Valid | 0 | Selection reached |
| CMake `linux-arm64` checksum removed | 1 | Names CMake, platform and URL |
| `.mise/locks` removed | 1 | Names `npm:pnpm@11.4.0` and the missing path |
| Integrity hash edited in `aube-lock.yaml` | 1 | Names `npm:pnpm@11.4.0`, digest mismatch |

The digest covers `aube-lock.yaml`. An edited version in the adjacent
`package.json` passes the check, and a locked install still installs pnpm
11.4.0 from the graph. A missing `package.json` fails the check.

### 2. Prove real installs: local part verified, runners pending

- **Checksums.** All 18 locked URLs (six tools on three platforms) were
  downloaded and match `mise.lock`. Rust, the two cargo tools and pnpm have no
  URL in the lock. pnpm is pinned by its graph.
- **Linux x64, shared Rust.** `mise install` installed all nine tools.
  `mise run check:ci-selection` and `mise run fmt:check` passed.
- **Selected lane.** For this candidate's files, `detect-changes.sh` selects the
  full gate, which dispatches `gate:checks`. After a second clean nine-tool
  install,
  `WYRD_CHANGE_BASE=2ac4f085e099f3456d08d1164362aa9f3c0034ae mise run gate:checks`
  started and ran for 361 seconds, then exited 101. As in CI, the base SHA came
  from the environment and `ripgrep` from outside mise.
  - `check` started. `fmt:check`, `lint:workspace:governance` and
    `check:workspace-hack` passed. `lints` started and failed.
  - Clippy reported two errors in
    `crates/wyrd/wyrd-testing/tests/server_verification/pg_verify_search.rs`, at
    lines 820 (`if` used as a boolean-to-integer conversion) and 1963 (very
    complex type). `cargo clippy --locked --workspace --all-features
    --all-targets -- -D warnings` fails with the same two errors on a checkout
    of `2ac4f085e`, so the defect is on the base and outside this repair.
  - `check:deps` and the shard's later tasks did not start.
  - A first attempt without `WYRD_CHANGE_BASE` failed governance because the
    local clone's `origin/main` was stale. CI sets that variable.
- **Linux arm64.** The arm64 binary installed all nine tools in an emulated
  Rocky 9 container, and node, pnpm, CMake and rustc ran. A first attempt failed
  because the bare image lacks `libatomic`, which the Rocky jobs install.
- **macOS arm64.** With `MISE_OS=macos MISE_ARCH=arm64` on Linux, mise
  installed CMake, protoc, cargo-binstall and uv. Node passed its checksum and
  stopped at `node -v`, which cannot run here. pnpm, Rust and the cargo tools
  are unverified on macOS.
- **UI.** `mise install node npm:pnpm` passed. `mise run ui:check` started,
  passed the frozen install and typecheck, then failed one of 43 tests:
  `tests/boundaries.test.ts:441` rejects the `CodeReviewReport` cast in
  `ExecutionPage.tsx`. Both files are unchanged from the base.
- **Rocky 9.** The five-tool install passed in `rockylinux:9`.
  `scripts/build.sh bundle` built the SPA and began fetching Cargo dependencies
  before a 75-second limit stopped it. The full bundle is unverified.
- `mise.lock` and both graph files kept their SHA-256 after each install.

### 3. Check other callers: local part verified, run link pending

- All eight workflows set `MISE_LOCKED` and reach mise only through `setup-mise`,
  directly or through `setup-rust-ci`. Each caller keeps its tool subset and
  cache setting. Detection alone sets `install: false` and `cache: false`.
- Release `protoc` alone installed and reported 33.2. The release bundle uses
  the Rocky subset. Docs and crate packaging use the full install. Nothing was
  published or deployed.
- `mise run check:ci-selection` passed (92 and 7 checks). It needed no change:
  selection behavior is the same, and the runs in section 1 cover the lock check.
- `mise exec -- git diff --check` passed. `actionlint` reports nothing on
  `lints-test.yml` and `publish-docs.yml`, and only the two `matrix.container`
  findings already on the base for `release.yml`.

### Pending GitHub Actions evidence

- PR #253 initial run [`51507344942`](https://github.com/bohmian-ai/wyrd/actions/runs/51507344942)
  on `aad240b93` confirmed `detect changes` (`mise lock --check`), `matrix plan`,
  `ci (gate:rust:gateway)`, `rust client (macos-15)`, `typescript (macos-15)`,
  and `python (ubuntu-24.04 / py3.14)` all passed, and all other runners
  (including `ubuntu-24.04-arm` and `python (macos-15 / py3.13)`) passed
  `setup-rust-ci` and started their assigned commands. `ui` and `ci (gate:checks)`
  reproduced the base `boundaries.test.ts` and `pg_verify_search.rs` failures.
- Job [`159180378161`](https://github.com/bohmian-ai/wyrd/actions/runs/51507344942/job/159180378161)
  (`rocky bundle (amd64)`) installed all five mise tools cleanly in `rockylinux:9`
  and then failed before `scripts/build.sh bundle` started (`exec: "sh": executable
  file not found in $PATH`) because `rockylinux:9` declares no `PATH` in
  `Config.Env`. Both `lints-test.yml` and `release.yml` now seed the standard
  system `PATH` into `$GITHUB_PATH` at the end of `Install Rocky build packages`
  before `setup-mise`.
- Pending on the updated PR #253 run: complete run results including
  `rocky bundle (amd64)` starting `scripts/build.sh bundle`, plus the full run
  link, tested SHA, job attempts, cache results, and logs for TASK-002.
- Release and docs paths run only after merge to `main`.
