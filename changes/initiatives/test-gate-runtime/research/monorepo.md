# Monorepo findings and prevention

## What a one-file change costs

I evaluated the current [selector](../../../../.github/scripts/select-ci.py#L362) with each path in the [inventory](inventory.csv) as a single change using the current 71-member locked Cargo metadata graph. This is a simulation of selection. It does not estimate how frequently these paths change or how much a real PR saves.

Of 284 Rust files with tests under a package's `tests/` tree outside `src/`, **142 select both Debian and Rocky packaging**. Of those 142, 53 belong to wyrd-testing and 22 to wyrd-sql. A full PR always retains its image matrix.

| Only file edited | Affected packages | Linux matrix jobs | Both images |
|---|---:|---:|---|
| wyrd-sql/tests/integration/pg_migration.rs | 36 | 7 | yes |
| wyrd-testing/tests/server_transport/pg_openapi_contract.rs | 7 | 6 | yes |
| wyrd-cli/tests/card_lifecycle.rs | 6 | 5 | yes |
| wyrd-sdk-rust/tests/integration/action_timeline.rs | 2 | 4 | no |
| wyrd-server/wyrd-ui/spa/query-lifecycle.test.ts | 0 | 2 | yes |

The [graph traversal](../../../../.github/scripts/select-ci.py#L313) already propagates normal and build dependencies transitively and stops after a dev edge. The expensive step is earlier. The selector treats a change to a package test as a change to the package itself. Affected CLI tests can then force both images even without a shipped server change. SPA test files under `spa/` also match shipped input rules. Some test files really are consumed by the image job. Startup and container identity are examples.

## Routing after the crate split

The [family runner](../../../../scripts/run-family-tests.sh#L14) already discovers crates by workspace directory. The split exposed two different errors in [selection](../../../../.github/scripts/select-ci.py#L361). The general path treats edits under a package as changes to its shipped library. The Bifrost shortcut returns before resolving consumers. Both lose information needed to decide which jobs actually use a change.

The follow-up audit ran `mise run check:ci-selection` successfully (92 selection and 7 aggregation checks). It also simulated one `src/lib.rs` edit per split crate using the worktree selector. All five Bifrost crates and the server's Bifrost and outbox crates selected one Linux verification job. The other 11 of 13 split server crates each selected seven Linux workers and both image families. These are observed plans, not job timings or a limit on necessary work.

| Single change | Observed routing | Required outcome |
|---|---|---|
| `wyrd-testing/tests/server_registry/pg_analytics.rs` | Six Linux workers and both images. CLI is a dev consumer of the harness. | Run owner checks and the real `server_registry` tests. Omit image builds and SDK platform jobs. |
| `wyrd-testing/tests/server_platform/identity_ui_e2e.rs` | The identity UI lane selects the provider board subset. The core board lane is absent. | Keep identity, [core board and provider board](../../../../mise.toml#L1335) and the [container journey](../../../../scripts/server/test-startup-identity.sh#L108). Different suites sharing a test name are distinct proofs. |
| Moved transport and storage tests | Routing already names several new paths. | Retain the Bifrost transport smoke selection, storage emulator matrix for `storage_e2e.rs`, and both images for `startup_image_journey.rs`. Check the target and filter after moves. |
| `wyrd-server-outbox/src/lib.rs` | One Bifrost job, no images. The workspace graph reaches 19 packages including the owner, with the server on a shipped path. | Keep Bifrost verification and include uncovered consumer checks and both images. A focused Bifrost test with no other consumers can still use the shortcut. |

### Selection order

1. Classify inputs in the existing selector before propagating package changes. Keep global and unresolved fallbacks. Combine paths across a change and both sides of a rename. Preserve full selection for mixed Bifrost and other Rust edits.
2. Route a proven test input to its target and every special consumer, including shared fixtures and image scripts. A directory name alone cannot prove independence. For production inputs follow normal and build edges transitively, then include direct dev consumers for testing. Determine Debian and Rocky impact from shipped dependencies and explicit image inputs. Keep architecture-specific image inputs scoped. Release selection stays separate.
3. Compare Bifrost coverage with these obligations before taking the shortcut. Keep the focused checks and add missing consumers without repeating equivalent cases. When coverage cannot be resolved, select the full gate. Preserve the reason for each selection in the existing job summary.
4. Extend the [selector checks](../../../../.github/scripts/tests/test-detect-changes.sh) with the cases above. Compare selected commands with actual test discovery and execution, including suite settings, ignored tests and build features. An unchanged green selector suite missed the board omission. Verify that intentionally unselected jobs may skip while required jobs cannot silently disappear. Update the [CI guide](../../../../TESTING.md#what-ci-selects) with the implemented routes.

## Apply established practices within the existing tooling

1. **Track affected consumers by input.** [Nx affected selection](https://nx.dev/docs/features/ci-features/affected) uses changed files and a project graph. Use the existing Cargo graph and the selection order above. Compare plans side by side on representative PRs before narrowing routes.
2. **Put each failure at the cheapest boundary that can detect it.** [Google's testing guidance](https://testing.googleblog.com/2015/04/just-say-no-to-more-end-to-end-tests.html) and [The Practical Test Pyramid](https://martinfowler.com/articles/practical-test-pyramid.html) explain the cost and diagnostic tradeoffs. For Wyrd, exercise exhaustive value combinations beside the owner. Exercise an actual database constraint in SQL. Keep a real journey for each promised surface and its distinct errors. The fact that Python, TypeScript and Rust all test a story is intentional. Repeating an internal parser's entire input matrix in those journeys needs a surface-specific reason.
3. **Share infrastructure only when state stays local.** [Bazel's test environment guidance](https://bazel.build/reference/test-encyclopedia) emphasizes declared inputs, isolated outputs and cleanup. Keep Compose scoped to compatible commands, unique databases and config homes per independent deployment, and separate processes for global telemetry. Provision external examples at known revisions when required. A checkout found on one developer's machine cannot establish CI coverage.
4. **Balance elapsed work.** [CircleCI's timing-based splitting](https://circleci.com/docs/guides/optimize/parallelism-faster-jobs/) uses historical durations. Use that principle for the existing matrix. Group by environment first, then balance the slowest groups using measured setup, execution and queue costs. [Nextest partitions](https://nexte.st/docs/ci-features/partitioning/) can divide a suite but do not guarantee equal elapsed time. [Test groups](https://nexte.st/docs/configuration/test-groups/) budget resources within one invocation. Two processes do not share a connection budget automatically.
5. **Reuse deterministic build outputs.** [Turborepo's caching requirements](https://turborepo.dev/docs/crafting-your-repository/caching) explain why undeclared inputs break reuse. Keep Cargo and native package caches. Never substitute a cached pass for real required journeys. [Nextest archives](https://nexte.st/docs/ci-features/archiving/) are an option for repeated host binaries only if compilation exceeds compression, transfer, extraction and queue costs. The [existing disk report](../../../active/platform-console/design/rust-build-cycle-evidence.md#L173) records 21.25 GiB across 24 executables. Avoid a workspace-wide artifact on the critical path.

## Keep growth proportional to new behavior

Use the existing change review, selector tests and CI summary. Use the [10–20% reduction target](reduction.md) for this cleanup across the repository. Keep it out of per-package quotas and ongoing merge checks. The review ledger is a one-time audit. Do not turn it into a second test-selection manifest or introduce a new build system.

- For each new expensive test identify a plausible production change that would pass the existing suite and fail the new assertion. If nothing distinguishes it, extend the existing case or decline the addition. A new server needs a specific fresh-state, boundary or isolation reason. Place variants in named rows when they prove the same outcome.
- On a regression fix, reproduce it at the lowest sufficient tier. If a journey caught the original bug, keep the journey's unique boundary proof. Remove repeated permutations only after showing the surviving assertion catches the original defect. For superseded behavior, remove stale expectations in the same approved change.
- In the existing job summary show added and removed IDs, repeated IDs within the same environment, changed server starts, slowest cases and change in lane wall time versus a comparable successful run. Separate startup, test, cleanup, retries and setup failures. Review unexplained growth with the owning change. Do not make a flaky stopwatch a merge gate.
- Keep full runs as the control for the selector. Investigate full-only failures against the paths a scoped PR actually selected. Correct the graph at its owner. A new framework would still require this same ownership information.
