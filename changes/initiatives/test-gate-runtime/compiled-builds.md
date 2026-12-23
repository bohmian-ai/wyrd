# What should compile for one Wyrd lane?

Choose a Cargo target before asking nextest to select cases. Then distinguish time spent checking source, compiling libraries, linking executables, transferring outputs and running tests. Each has a different remedy.

## What to borrow from large repositories

Google describes [focused presubmits and broader affected testing after submission](https://abseil.io/resources/swe-book/html/ch23.html). Its [build model](https://abseil.io/resources/swe-book/html/ch18.html) also shares reproducible build results. Chromium makes the distinction concrete. It [finds the executable that owns a source file, builds that target, then filters the tests](https://chromium.googlesource.com/chromium/src/+/main/docs/linux/build_instructions.md). A broadly used library can still invalidate many dependents.

Wyrd should adopt target selection and output reuse while retaining its own required PR journeys. A cached binary can save a link. It cannot establish that a required journey ran with this checkout's services and configuration.

## One reviewed slice on main

[Wyrd delivery](../../spec-driven-development.md#delivery-sequence) publishes after local independent review, updates the same PR for repairs and checks that the patch and evidence reached `main` before starting dependent work. The first optimization is to select the right work for the diff the agents actually publish. Adding one large shared build in front of all PRs would lengthen that wait.

### Keep review evidence neutral

The pre-merge experiment at `a66a0d43a` used locked Cargo metadata. The table records the plans it produced. It does not measure elapsed time or establish execution on merged `main`.

| Changed inputs | Linux matrix | Additional selection |
|---|---|---|
| Only `changes/active/example/review.md` | None | None |
| [Scribe write_read.rs](../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs) alone | One job running `verify:bifrost` | None |
| Same file plus a review, task or completion record | Six jobs spanning seven Rust packages | Rust, Python and TypeScript platform jobs and both image families |
| Same file plus a Rust registry test | Full gate | Mixed product change remains conservative |

At `a02f50470` the [Bifrost shortcut](../../../.github/scripts/select-ci.py#L371) still counts every path, including delivery records. The merged [UI route](../../../.github/scripts/select-ci.py#L247) also adds common checks whenever it selects lanes. The earlier branch’s UI-only exemption did not land. Compare obligations against the merged owners before narrowing either route.

**Agreed selection rule.** Retain the full path list in the summary. Classify record-only inputs before deciding whether product inputs are mixed. Compare each product plan with and without its delivery records, including closure deletions and renames. Do not drop real inputs that also match a general documentation rule, such as `architecture/bifrost-design.md`. Resolve actual consumers before accepting the shortcut as [REQ-17](requirements.md#ci-selection-and-scheduling-after-the-crate-split) requires. Identical obligations are the invariant. One Bifrost job is sufficient only if it covers those obligations. A fresh push that adds evidence to an open product PR still checks the cumulative product change on its new revision.

### Select and test the same tree

- **PR.** [Detection](../../../.github/workflows/lints-test.yml#L42) currently passes the event base and branch head to a [two-tree diff](../../../.github/scripts/detect-changes.sh#L27). [GitHub's default PR checkout](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#pull_request) tests the synthetic merge. If another agent lands a Cargo.lock change after the branch forked, comparing the two tips can count that unrelated change against this PR. Compare the event base with the verified checked-out merge commit instead. Check its base and head parents, compute dependencies from the candidate and retain both sides of renames. If impact is uncertain, run full checks on the correct candidate. If the candidate cannot be established, fail selection. Record base, reviewed head and tested SHA in the existing summary.
- **Scheduling.** Keep cancellation scoped to superseded runs of the same PR. Independent PRs can progress together. Produce the SDK matrices in the existing detection job to remove the [separate matrix planning dispatch](../../../.github/workflows/lints-test.yml#L55). Preserve actual platform and Python combinations. Avoid tool installation for lanes that do not consume those tools. Publish failures as they occur so the coordinator can distinguish a failed assertion from an unavailable runner.
- **Decision.** Keep [ci complete](../../../.github/workflows/lints-test.yml#L407) as the stable result. Today [aggregation accepts every skip](../../../.github/scripts/verify-required-jobs.sh#L10). Compare the planned jobs and partitions with actual results. Permit skips only outside the plan. Missing, skipped, cancelled, failed or empty required work blocks success. A record-only PR can have an empty product plan. A local PASS or cached binary never supplies a CI result.
- **Landing.** Reconcile the current head, reviews, checks and proposed merge against current trunk. Apply the existing delta review rule if a source input or assumption changed. Confirm the actual merged patch and evidence before unblocking dependents. Keep push verification from `before` to the landed SHA and preserve nightly coverage. The [initiative integration decision](design.md#github-merge-queue) schedules GitHub Merge Queue after CI is reliable and fast. Preserve the PR and push paths when adding combined candidate verification for `merge_group`.

### Feedback and throughput

[DORA recommends short CI feedback](https://dora.dev/capabilities/continuous-integration/) and [small, frequent merges](https://dora.dev/capabilities/trunk-based-development/). The agreed Wyrd objective is for 90% of ordinary scoped product PR runs to deliver the required result within ten minutes of workflow creation, including queue time. Report by change class so record-only PRs cannot hide slow Rust or SDK work. This is a diagnostic target, separate from the approved full-run limit. Preserve required journeys even when they exceed it.

Use existing timestamps to separate local implementation and review, PR opening to merge, queue and setup, first actionable failure and last required result. Include reruns and superseded runner-minutes when assessing cost. Track first-pass rate, repair rounds, merges, reversions and escaped defects together. A fast green check with a longer wait to land or more regressions does not establish improved delivery. No new gate, baseline run or agent quota.

## One test file in a PR

At `4ea2786ea`, passing just [pg_analytics.rs](../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs) through the worktree [selector](../../../.github/scripts/select-ci.py#L239) selected seven packages, six Linux matrix jobs and both image families. The file belongs to the [server_registry executable](../../../crates/wyrd/wyrd-testing/tests/server_registry/main.rs#L4). The selector treats it like a change to the shared harness. Two separate steps broaden compilation.

- The scoped jobs include [check](../../../mise.toml#L2086), which invokes [workspace Clippy](../../../mise.toml#L57) across all features and targets, followed by the shipped server check. That is workspace checking work, distinct from linking every test.
- [Family selection](../../../scripts/run-family-tests.sh#L26) passes package names to nextest. Selecting `wyrd-testing` this way can include ten default integration targets. Filtering individual test names cannot replace [Cargo target selection](https://nexte.st/docs/running/).

**First useful path.** Prove from module membership, fixtures, build inputs and consumers that the edit is confined to the registry target. Have the existing selector carry that target, feature set and environment to both Clippy and nextest. Use the existing [journey owner](../../../mise.toml#L103) for repository Postgres, migrations and required server preparation. The initial conservative unit is the complete ordinary `server_registry` target. Keep the SDK, image and other Rust test binaries out unless they consume a changed input. Do not infer an exemption from a `tests/` prefix.

Keep format, workspace governance, Hakari and dependency checks. Apply the maintainer's narrower Clippy decision only to proven test-only PRs. Keep existing broader checks for production edits and full or uncertain selections. Combine both sides of renames and all consumers of shared helpers. Explicit image, browser and emulator inputs retain their environments. The [existing routing examples](research/monorepo.md#routing-after-the-crate-split) give the contrasting cases.

### Carry one selection through both tools

1. Resolve changed files against Cargo metadata's target roots and the existing module tree. For the first route, [the manifest](../../../crates/wyrd/wyrd-testing/Cargo.toml#L72) names the target and [its root](../../../crates/wyrd/wyrd-testing/tests/server_registry/main.rs#L4) includes the analytics module. Prove ownership for this module explicitly. Treat shared fixtures, generated inputs, dynamic includes and ambiguous paths conservatively. Do not write a general Rust parser.
2. In [the matrix planner](../../../.github/scripts/select-ci.py#L202) carry package, target kind, target name, features and required environment together. Resolve names against known targets. Pass structured values as arguments to the existing mise owners. Never execute a command assembled from changed filenames. Merge identical selections across paths. A broader required selection subsumes a narrower one only in the same environment.
3. Keep the common checks in [the check task](../../../mise.toml#L2086). Substitute scoped Clippy for the broad lint step only on the agreed route. Pass the same target to the journey task. Avoid a second invocation through the package-wide family runner. An empty plan must not reach `WYRD_TEST_PACKAGES` as an empty string, which means every family member.

For the analytics edit the effective commands should be equivalent to the following. The existing journey task owns the server build, migrations and Postgres lifecycle. These examples illustrate the intended selection and do not replace the common checks.

```sh
mise exec -- cargo clippy --locked -p wyrd-testing --test server_registry -- -D warnings
mise run dev:journey -- server_registry 'all()'
```

This selects the ordinary registry suite, including its sibling modules. A Rust source module inside that executable is not a separate compilation unit. Dependencies still compile when stale. Clippy checks and test code generation have different outputs. Do not promise that a successful lint invocation supplies the linked test executable.

Extend [the existing selection checks](../../../.github/scripts/tests/test-detect-changes.sh) with the analytics edit, a storage emulator input, an image input and a mixed edit. Inspect actual Cargo target arguments, generated executables and executed case IDs against independently expected consumers. A registry-only plan that still builds every harness test binary, misses a required environment or selects zero tests fails. Keep the [server prerequisite](../../../mise.toml#L1357) and the two migration targets where required. Verify a changed shared helper widens coverage. Retain the existing full command as fallback and update [CI guidance](../../../TESTING.md#what-ci-selects) with the implementation.

## One library on a developer's machine

The existing [dev:test](../../../mise.toml#L90) already selects one package and its library. The remaining issue is what that library brings into a test build. The table counts distinct package identities including the root from locked, offline Cargo trees on Linux x64. Compare normal and build edges with the same edges plus dev dependencies, at default features. [Cargo documents this as an approximation](https://doc.rust-lang.org/cargo/commands/cargo-tree.html). These counts do not measure fresh compilations, link time or cache misses.

| Package | Normal and build | Including dev | Additional |
|---|---:|---:|---:|
| wyrd-semver | 26 | 441 | 415 |
| wyrd-spec | 134 | 478 | 344 |
| wyrd-server-otlp-codec | 253 | 499 | 246 |
| bifrost-execution | 609 | 682 | 73 |
| wyrd-testing | 931 | 931 | 0 |

Cargo metadata lists 71 workspace packages. Of those, 65 directly use `workspace-hack` as a dev dependency. For 13 it is the only one. [Semver](../../../crates/shared/wyrd-semver/Cargo.toml#L26) is one such case. The added graph includes Arrow and DataFusion. Conversely, [earlier server build evidence](../../active/platform-console/design/rust-build-cycle-evidence.md#L70) found one library hash per Bifrost crate across the tested targets. Global removal risks losing that reuse.

**First exclusion.** Add only `wyrd-semver` to `[final-excludes].workspace-members` in [Hakari configuration](../../../.config/hakari.toml). [Hakari distinguishes two exclusions](https://docs.rs/cargo-hakari/latest/cargo_hakari/config/index.html). A final exclusion removes the member's dependency on the generated crate while still considering its dependencies during analysis. A traversal exclusion also changes what Hakari traverses. Leave the SDK traversal exclusions and SQL rules alone.

```toml
[final-excludes]
workspace-members = ["wyrd-semver"]
```

During implementation use the pinned generator and dependency manager, review the generated diff and refresh Cargo's lock through Cargo if necessary. Keep the config, member edge, generated output and any necessary lock update together.

```sh
mise exec -- cargo hakari manage-deps -p wyrd-semver
mise exec -- cargo hakari generate
mise run check:workspace-hack
mise run check:deps
mise exec -- cargo tree --locked -p wyrd-semver -e normal,build,dev
mise run dev:test -- wyrd-semver 'all()'
```

Compare the same case IDs and actual compiler outputs for a focused library run, a repeated edit and the compatible family and server builds. Arrow and DataFusion should disappear from the focused semver test graph. Do not use 26 as a fixed target. Check for new duplicate heavy library hashes or feature variants on the full path. If the tradeoff loses, restore the single edge through Hakari. Consider another package only after review. A production change to this shared library still needs downstream testing.

## When to share outputs across workers

The [shared CI action](../../../.github/actions/setup-rust-ci/action.yml#L78) uses Swatinem rust-cache. Its [defaults](https://github.com/Swatinem/rust-cache) exclude workspace crates and disable incremental compilation. Jobs restoring the same cache can still compile the same Wyrd sources independently. GitHub and RunsOn use [different cache backends](../../../TESTING.md#what-ci-selects). The [GitHub default of 10 GB](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching) is configurable. No evidence here establishes actual quota pressure or eviction rates.

| Observed cost in ordinary job reports | Candidate response | Why it might lose |
|---|---|---|
| Compatible Rust libraries rebuilt on separate workers | Try [sccache](https://github.com/mozilla/sccache/blob/main/docs/Rust.md) on a representative CI path. Compare cacheable requests, hit time, upload and restore costs. | Final executable links remain. Overlapping caches can add traffic. Preserve local incremental builds. |
| The same test executable linked by several workers | Try a [nextest archive](https://nexte.st/docs/ci-features/archiving/) for just that compatible group. Include its runtime files and execute distinct partitions with the original services. | A universal builder delays unrelated jobs. Include queue, producer, upload, download and extraction before judging the last finish. |
| Linking dominates after target selection | Compare mold with the actual linker on that runner. Linux x86-64 GNU Rust [defaults to LLD since 1.90](https://blog.rust-lang.org/2025/09/18/Rust-1.90.0/). Wyrd already has an [LLD inspection step](../../../.github/workflows/ci-debug.yml#L53). | Changed flags split caches. The [current profiles](../../../Cargo.toml#L445) already use line tables. A new profile or linker needs a demonstrated benefit. |
| Services, deployments or recording windows determine the finish | Follow the [fixture and journey work](roadmap.md). | Compiler caching cannot remove those waits. |

For reuse, match the toolchain, platform, profile, features, flags, source and generated inputs, including build script outputs and SPA assets. Keep incompatible artifacts separate. A missing cache entry must permit a correct build. Never consume an incompatible artifact or let an untrusted change publish into a trusted shared cache. Keep the existing runner budget. Use actual post-change jobs and the last required completion time. No pre-change full timing run is needed.

### Compiler cache across runs

Start with the hosted Linux x64 family and Bifrost jobs if their logs show repeated Rust library compilation. Keep the local incremental profile, Clippy, native bindings, images and the separate RunsOn backend unchanged. Reuse the [shared setup action](../../../.github/actions/setup-rust-ci/action.yml) from PR and nightly. Install a pinned sccache release, configure its [GitHub Actions backend](https://github.com/mozilla/sccache/blob/main/docs/GHA.md) with the job's short-lived runtime access and set the environment before Cargo or cache-key calculation. Avoid a new cloud account or static secret.

| Pilot setting | Purpose |
|---|---|
| `RUSTC_WRAPPER=sccache` and `CARGO_INCREMENTAL=0` | Wrap the actual CI compilations. The [existing cache action](https://github.com/Swatinem/rust-cache) already disables incremental compilation for its jobs. |
| `SCCACHE_GHA_ENABLED=on` | Use the GitHub cache service. It shares the repository's storage and rate constraints. |
| `SCCACHE_GHA_VERSION` | Use a stable pilot namespace, independent of the commit SHA. Rotate for incompatible cache policy. Let sccache key individual compiler inputs. |
| `SCCACHE_GHA_RW_MODE` | Use `READ_WRITE` only on trusted main builds and `READ_ONLY` on PRs. Preserve [GitHub's branch isolation](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching). |

Keep dependency source downloads cached. In the pilot compare the current action with `cache-targets: false` plus sccache so the same compiled dependency is not transferred twice. One writer for the existing shared directory snapshot is distinct from sccache entries keyed by compilation. A cold pair of simultaneous jobs can both miss. The useful proof is a later compatible worker reading entries populated by a trusted run. A PR-only edit may compile again on another worker.

Capture `sccache --show-stats` on success and failure alongside Cargo fresh and rebuilt units, non-cacheable reasons, cache transfer time, final link time, job finish and runner-minutes. Compare equivalent selections including cold misses. A cache miss must compile normally. A cache hit still runs the tests. Do not mask compilation or verification failures. If transfer costs outweigh saved work, retain the existing cache path. No dedicated warm-up job.

### One linked binary in a workflow

First remove duplicate ownership. Then prefer running compatible selections sequentially in one checkout when that shortens the last finish. Compare actual executable identities before adding an artifact dependency. A shared binary name alone does not establish compatible builds.

The first candidate to inspect is `wyrd-testing --test scribe`. The [family](../../../scripts/run-family-tests.sh#L32) selects ordinary tests and the [Bifrost gate](../../../mise.toml#L582) selects ignored journeys. The Scribe source contains 118 test attributes and 84 ignores. Confirm the actual lists and resolved features on both workers. Conversely, the gateway source has 24 test attributes and 24 ignores. If discovery confirms no ordinary cases, avoid an unused family build of that binary instead of distributing it. Keep future ordinary cases discoverable.

If distinct workers still need the same link, use [nextest archiving](https://nexte.st/docs/ci-features/archiving/) for that target only. An existing worker produces one archive from the selected revision. Transfer it as a same-run [workflow artifact](https://docs.github.com/en/actions/how-tos/writing-workflows/choosing-what-your-workflow-does/storing-and-sharing-data-from-a-workflow). Identify the revision, platform, toolchain, Cargo profile, features, generated inputs and archive digest. Verify these before execution. A missing or mismatched required artifact fails its consumers. Do not place unrelated jobs behind a shared build stage.

GitHub job dependencies wait for the producer to finish, including other work in that job. Count that wait, queueing, archive creation, upload, download, extraction and service setup. If the matrix would impose a broad barrier, the artifact requires extra runner spend, or the last finish gets later, keep the existing layout. No universal archive.

### Running from a different checkout

**Agreed boundary.** Put built executables in the archive. Read tracked fixtures from the receiving checkout at the exact tested commit, including the merge commit when applicable. Services, credentials, databases and mutable test state belong to each job. A worker must be able to run with the producer's filesystem completely absent.

**Server executable.** The [build script](../../../crates/wyrd/wyrd-testing/build.rs) embeds the producer's profile directory. Both the [default verification worker](../../../crates/wyrd/wyrd-testing/src/server.rs#L6323) and [built_wyrd_server_bin](../../../crates/wyrd/wyrd-testing/src/server.rs#L6598) use it. Nextest [looks up binary targets by package](https://github.com/nextest-rs/nextest/blob/60fa45f638ffc3f35e74afa65737f45fcd32db2a/nextest-runner/src/list/test_list.rs#L122-L140). The tests belong to `wyrd-testing` and the executable belongs to `wyrd-server`, so automatic `NEXTEST_BIN_EXE_*` discovery cannot supply it.

1. The producer runs the existing `mise run build:server` once with its SPA and feature inputs. For these archives only, [include the host executable](https://nexte.st/docs/ci-features/archiving/) with the test binary. Fail archive creation if it is missing. Keep the server out of unrelated library archives.
2. Each consumer verifies the artifact and checkout, then gives nextest a fresh absolute extraction directory. The owning task supplies the exact extracted executable path to the test process. Scope this private input to that invocation. Leave Cargo's target directory alone. Remove the extraction directory on success and failure.
3. Use one path resolver in `wyrd-testing` for both callers. Preserve explicit [fault injection](../../../crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs#L4548) first. For archive runs require the supplied executable inside the fresh extraction. A missing, invalid or unusable file fails the run without searching PATH or trying a local build. Preserve the compiled default for ordinary local, Python and Node runs. The in-process test server still starts normally. Only the worker executable moves.

**Fixtures.** [Scribe](../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/write_read.rs#L855) passes a path built with `env!("CARGO_MANIFEST_DIR")` to the SDK at runtime. Resolve `fixtures/cards/scheduled_drift_alerts_operator/daily.yaml` under the [runtime NEXTEST_WORKSPACE_ROOT](https://nexte.st/docs/configuration/env-vars/) supplied by `--workspace-remap`. For direct Cargo tests use the package working directory. Keep the real SDK file operation. A missing file must fail it. Check deferred file reads in each selected target and its helpers before moving it. [Oracle](../../../crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs#L2088) has another such lookup. Leave [data embedded with include_str!](../../../crates/wyrd/wyrd-testing/src/server.rs#L7313) and `include_bytes!` alone.

Illustrative configuration for the current host dev build in [nextest.toml](../../../.config/nextest.toml). The archive profile controls packaging only.

```toml
[profile.server-archive]
archive.include = [
  { path = "debug/wyrd-server", relative-to = "target", on-missing = "error" },
]
```

Illustrative operations inside the owning tasks. Each consumer gets its own empty `extract` directory and checkout root. The proposed private path is derived from [nextest's extracted target layout](https://github.com/nextest-rs/nextest/blob/60fa45f638ffc3f35e74afa65737f45fcd32db2a/nextest-runner/src/reuse_build/mod.rs#L103).

```sh
# Producer after build:server
mise exec -- cargo nextest archive --locked -P server-archive -p wyrd-testing \
  --test scribe --archive-file scribe.tar.zst

# Each consumer, inside its own task after normal service setup
reuse=(--archive-file scribe.tar.zst --workspace-remap "${checkout:?}" \
       --extract-to "${extract:?}" --no-tests=fail)
worker="$extract/target/debug/wyrd-server"

# Family consumer
WYRD_TESTING_SERVER_BIN="$worker" mise exec -- cargo nextest run "${reuse[@]}"

# Bifrost consumer
WYRD_TESTING_SERVER_BIN="$worker" NEXTEST_TEST_THREADS=2 mise exec -- \
  cargo nextest run "${reuse[@]}" -P journey --run-ignored=only \
  -E 'not test(=qualification::scribe_512_mib_physical_object_qualifies)'
```

Keep each lane's nextest groups, qualification exclusion, Postgres setup and teardown. Transfer ownership only when the disjoint union of case IDs and environments matches independent discovery. Do not partition the same cases again by worker count.

**Proof before cutover.** Build under one absolute root and consume under another with no producer tree, prior target or rebuild. Use the existing `scribe_unbound_writer_card_attribution_journey` to exercise the SDK fixture read and registration. Starting Scribe alone does not prove a worker executed. For the relocation check, separately run [sandbox_runs_entrypoints_without_shared_state](../../../crates/wyrd/wyrd-testing/tests/server_transport/sandbox_worker.rs#L113) from a relocated `server_transport` archive and require the computed result. Keep that target out of routine Scribe distribution. Verify that removing the required executable or fixture fails the corresponding check even with a stale local copy elsewhere. Reuse the existing cases for this proof. Keep normal jobs in place until portability, coverage and elapsed time all pass.

## Build system decision

**Recommendation — retain Cargo and nextest.** The existing [change detector](../../../.github/scripts/detect-changes.sh) and [consumer traversal](../../../.github/scripts/select-ci.py#L318) already solve the package-level part of affected selection. [cargo-rail](https://github.com/loadingalias/cargo-rail) would need to replace that responsibility and preserve non-Cargo consumers to earn its cost. Adding another detector in parallel risks conflicting selections. The Rust SDK already groups its integration tests, and the server split lets CI choose a narrower executable. Avoid merging those targets into one always-linked binary.

| Alternative | What Wyrd gains | Cost to establish equivalent behavior |
|---|---|---|
| Bazel | [Action-level reuse](https://bazel.build/remote/caching), [Rust test targets](https://bazelbuild.github.io/rules_rust/rust.html) and [Cargo dependency import](https://bazelbuild.github.io/rules_rust/crate_universe_bzlmod.html) | Model first-party targets, per-platform features, native builds, generated assets, runtime files and test environments. Wrapping a whole mise lane as one action loses the granularity sought. |
| Buck2 | [Native Rust test rules](https://buck2.build/docs/prelude/rules/rust/rust_test/) and [remote execution](https://buck2.build/docs/users/remote_execution/) | Maintain Buck targets and dependency translation. [Reindeer](https://github.com/facebookincubator/reindeer/blob/main/docs/MANUAL.md) documents package-specific build script handling. |
| Pants | Orchestration for a mixed-language repository | The [upstream experimental Rust registration](https://github.com/pantsbuild/pants/blob/main/src/python/pants/backend/experimental/rust/register.py) covers toolchains, target discovery and formatting. It does not supply the Rust compile and test path this decision needs. |

Revisit Bazel first if repeated compilation across compatible workers still determines the finish after narrowing targets and testing Cargo-native reuse. At that point compare one representative real server journey, including [embedded assets](../../../crates/wyrd/wyrd-server/build.rs#L458), with the same Cargo path. Require equivalent case discovery, isolation, failure reporting and clean builds. Compare wall time and runner-minutes with transfer and setup included. The workspace currently has seven first-party custom builds and three native binding library targets. A fast leaf binary alone cannot justify a migration.
