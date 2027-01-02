# Commands and compilation

Status: finalized

[Stage 3](../../../initiatives/test-gate-runtime/roadmap.md#3-commands-and-compilation) makes the cost of verification follow the impact of the change. A contributor can see why each target was selected, run the same focused checks locally and get a PR result that covers every affected consumer. The maintainer has agreed to affected-only compilation and linting for production and test changes.

## Agreed decisions

1. Cover every existing scoped Rust route. Select the owning Cargo targets for reviewed test edits. For production edits, check all potentially affected targets in the changed packages and their consumers. Keep required SDK, UI, image and capability environments.
2. Provide one local interface to inspect and execute the CI selection for a supplied base and candidate. Identify outstanding hosted checks. Preserve focused standalone commands.
3. Keep Cargo, nextest and mise. Audit every Cargo workspace member and isolate every qualifying crate, starting with wyrd-semver. Preserve beneficial feature reuse. Further splits and cross-worker reuse need measured benefit. Changes to ownership or infrastructure require a separate scope decision.
4. Require green affected paths, live scoped test and production PRs and demonstrably less work. Claim a CI speedup only with an earlier last required finish on comparable runs. Stage 4 owns full-run qualification.

The [delivery rules](../../../spec-driven-development.md#delivery-sequence) still require passing required checks and human approval. The expectation that full CI stabilizes in Stage 4 grants no merge exception. If pre-existing failures block a particular candidate, identify the failed evidence, cause, owner and expiry for a separate maintainer decision. Never suppress a failure or bypass branch protections.

## Current behavior at c6026f905a

- **Registry test.** [pg_analytics.rs](../../../../crates/wyrd/wyrd-testing/tests/server_registry/main.rs#L4) belongs to server_registry. The [selector](../../../../.github/scripts/select-ci.py#L237) names the target but dispatches test:wyrd and wyrd-testing. The [workflow](../../../../.github/workflows/lints-test.yml#L127) passes lanes and packages. The [family runner](../../../../scripts/run-family-tests.sh) selects the package and adds a separate ignored transport case. [check](../../../../mise.toml#L2224) invokes all-workspace Clippy and a separate shipped server check. A case filter comes too late to prevent unrelated links.
- **Production leaf.** The [Rust-only route](../../../../.github/scripts/tests/test-detect-changes.sh#L184) avoids SDK platforms, but [test:wyrd](../../../../mise.toml#L178) starts Postgres, migrates and builds an embedded server before package selection. The [umbrella library](../../../../crates/wyrd/wyrd/Cargo.toml) and its [tests](../../../../crates/wyrd/wyrd/tests/) are the first candidate for proving those prerequisites unnecessary.
- **Shared production code.** [Workspace.closure](../../../../.github/scripts/select-ci.py#L535) already follows normal and build edges transitively and adds direct dev consumers for tests. An [outbox edit](../../../../.github/scripts/tests/test-detect-changes.sh#L197) must retain Bifrost, downstream server and gateway checks, docs and both image families. A dev-only edge alone cannot justify packaging.
- **Shared preparation.** [Identity and board](../../../../mise.toml#L1412) independently install UI dependencies, install different Chromium variants and build the SPA. [impl:warm:server](../../../../mise.toml#L140) repeats the Cargo command of [build:server](../../../../mise.toml#L1454). These are source observations. Their elapsed costs remain unknown.

## Design and order of proof

### 1. Carry one selection to the tools

Keep the verified base-to-merge diff, existing [selector](../../../../.github/scripts/select-ci.py), [CI plan](../../../../.github/scripts/ci_plan.py), mise, Cargo and nextest. [Nx's affected task model](https://nx.dev/docs/features/ci-features/affected) explains the distinction between a task's inputs and consumers of its outputs. Wyrd already has dependency traversal and explicit non-Cargo routes. A second selector would let local checks and CI diverge.

For each job keep package, target kind and name, feature configuration, environment, required setup and test filter associated. The [current lane inspection](../../../../.github/scripts/select-ci.py#L1776) collects separate lists. Combining every listed feature with every target or reconstructing commands from changed paths would lose intent. Validate against locked metadata and known lane owners. Derive dispatch, arguments, reporting and rerun identity from the same selection. Keep the effective plan stable for partial reruns against the same candidate. Reject missing, stale or malformed execution inputs. Never pass an empty focused package set to a runner where empty means all.

Union both sides of renames and all changed inputs. Broader work subsumes narrower work only when it provides the same coverage in the same environment. Keep [existing full fallbacks](../../../../TESTING.md#what-ci-selects) for ambiguous ownership, unresolved deletions, unknown and global inputs, missing metadata and mixed Bifrost and other Rust changes. Explain every fallback. Preserve neutral records, common formatting, governance, Hakari and dependency checks. A planned record-only skip and a required job that collects nothing have different outcomes.

**First usable result.** For the registry edit, lint only the owning test target and use [dev:journey](../../../../mise.toml#L104) with the complete ordinary server_registry target, the real worker, repository Postgres and migrations. Confirm the unembedded server satisfies the whole target. Keep a required embedded prerequisite if any case depends on it. No unrelated harness binary, SDK matrix or image job. Prove the named route on a real scoped product PR after the infrastructure edit has landed. A workflow edit itself selects the full gate.

Change the job plan, invocation, expected evidence and guidance together per route. Never run both old and new paths as required work for the same obligation. Preserve the full command as fallback. If a selected consumer is missed, restore the last complete route and reprove before narrowing again.

### 2. Extend to production and the other reviewed routes

Start with the umbrella crate, then the shared outbox. Include generated contracts, build scripts, platform-specific targets, native bindings and runtime fixtures where consumed. Compile required dependencies even when unchanged. Lint the affected owners and consumers. Keep all-target and all-feature lint coverage within affected production packages where applicable and the [separate shipped server lint](../../../../mise.toml#L57) whenever the shipped server can change. Preserve existing capability-specific checks. Do not enable all features on ordinary test runs merely to match lint flags.

[Cargo unifies dependency features](https://doc.rust-lang.org/cargo/reference/resolver.html#features) across selected packages. Compare resolved features for affected targets with the intended configurations, including defaults, optional support and shipped builds. Prove an unchanged consumer would detect an incompatible owner change. If feature coverage is uncertain, keep broad lint for that route and report it as unresolved. Full and nightly gates retain workspace checks. Narrowing can delay discovery of unrelated warnings until a broad run.

For local use, show the exact comparison and selected jobs before execution. Reuse [existing development commands](../../../../TESTING.md#which-lane-do-i-run) for a single library or journey. A local comparison must identify the actual candidate tree, report unrepresented working changes and avoid claiming hosted equivalence for another revision. Never infer success for unavailable required services or platforms.

### 3. Prepare only what the selected work consumes

Plan compatible prerequisites once per checkout and invocation, including when [ci_report.py](../../../../.github/scripts/ci_report.py) invokes lanes separately. Keep each standalone command self-sufficient. Prefer reuse of [mise prerequisites](https://mise.jdx.dev/tasks/task-configuration.html) and existing setup owners. Do not rely on an old output's existence. A preparation failure stops its consumers and remains visible in the job summary. A retry revalidates inputs. Preserve failure status, cleanup and per-lane case records.

- Separate pure library work from server, database and browser prerequisites. Retain required migrations, first server launch and service isolation. Remove the duplicate warm build after checking callers.
- Reuse ui:build:spa and one compatible browser installation for identity and board. [Playwright distinguishes the headless shell from full Chromium](https://playwright.dev/docs/browsers). Verify both suites separately and together with the installed browser. Retain the core and provider board runs, provider configuration, container journey and distinct databases. Share preparation only.
- Serialize Cargo and incompatible writes in the same checkout or shared target directory. Keep independent hosted jobs parallel. [The server build script](../../../../crates/wyrd/wyrd-server/build.rs#L461) tracks both SPA environment inputs. Verify embedded → unembedded → embedded behavior on reused outputs and a changed SPA input. Never overwrite a binary while a consumer still needs it. Keep locked tool setup once per checkout, one successful cache writer per compatible key and backend, and PR writes within their own scope. Preserve disk cleanup, resource limits and the existing target directory.

### 4. Reduce dependency cost before adding infrastructure

Use [wyrd-semver](../../../../crates/shared/wyrd-semver/Cargo.toml) as the first small library. The [earlier graph inventory](../../../initiatives/test-gate-runtime/compiled-builds.md#one-library-on-a-developers-machine) counted 26 package identities with normal and build edges and 441 including dev edges. That is historical reachability, not a count of actual compilations or a timing result. Recheck current inputs. Extend the existing [Hakari final exclusions](../../../../.config/hakari.toml#L42) alongside vala-verify-eval and vala-verify-history. [Final exclusions](https://docs.rs/cargo-hakari/latest/cargo_hakari/config/index.html#final-excludes) preserve participation in dependency analysis. Keep configuration, member dependency, generated state and any required lock update consistent. Verify the focused test sheds unrelated analytical dependencies without duplicate server library builds or workspace drift.

**Apply the same decision to every member.** At `c6026f905a`, locked Cargo metadata identifies 75 workspace members. Of those, 69 declare workspace-hack. The other six are the generated crate, two existing final exclusions and three excluded bindings. Derive membership again at implementation. Include binary-only and support crates. Record each member’s decision and rationale in the execution evidence, grouping equivalent reasons. These counts describe the inventory, not the savings.

Trace expensive dependencies back to the target that needs them. A crate qualifies for a final exclusion when removing the managed edge eliminates unnecessary focused compilation while retaining required features, case coverage and compatible aggregate reuse. Apply all qualifying exclusions and verify the combined result. Retain unification where the target already needs that graph or isolation creates extra heavy builds. Explain retained heavy dependencies with their actual consumer or reuse evidence. A missing comparison leaves the decision open. Existing binding, SQL and final exclusion policies stay intact. Removing genuine product dependencies and redesigning crates remain separate decisions.

Use existing CI logs and normal build timings to identify the remaining longest wait. Prefer removal of an unnecessary dependency, feature or target before a crate split. Recommend a split only with a coherent ownership boundary, stable public API and evidence that reduced rebuilding outweighs additional links. Keep Cargo and nextest. No new build system or mandatory cache rollout.

| Observed cost after narrowing | Response and adoption test |
|---|---|
| Repeated compatible library compilation across workers | Evaluate [sccache](https://github.com/mozilla/sccache/blob/main/docs/Rust.md) separately from the current [Rust cache](../../../../.github/actions/setup-rust-ci/action.yml). Count restore and upload time, avoid duplicate transfers, preserve local incremental builds and [GitHub cache isolation](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching). A hit must still execute journeys. |
| Repeated final links of the same executable | Compiler caching cannot remove these links. Consider [nextest archives](https://nexte.st/docs/ci-features/archiving/) only for proven compatible consumers. Require the [relocation proof](../../../initiatives/test-gate-runtime/compiled-builds.md#running-from-a-different-checkout), including real worker execution, fixture reads and missing-file failures. Include producer wait, transfer and extraction. |
| Test execution or service startup dominates | Pass the evidence to Stage 4. Avoid introducing a build cache to address execution time. |

## Acceptance evidence

Derive expected consumers independently from manifests, module membership, fixtures and documented lane contracts. Compare the plan with actual Cargo arguments, features, linked targets, setup starts and executed case identities by environment. Use [selection checks](../../../../.github/scripts/tests/test-detect-changes.sh), [case records](../../../../.github/scripts/ci_cases.py) and [workflow reporting](../../../../.github/scripts/ci_report.py). Inspect individual invocations for duplicates because a final case outcome can collapse repeated executions. Case comparison is currently a review aid. A green job name alone cannot establish coverage.

| Input or failure | What would disprove success |
|---|---|
| Same base and candidate locally and in CI | Different selected consumers, omitted local work or a hosted-only check reported as passed locally |
| Registry test alone, then with neutral records | Changed work set, unrelated target built, missing sibling case or duplicate family run |
| Production leaf and shared outbox | Unnecessary server or database for a proven pure target, omitted dependent, wrong features or missing image family |
| Identity UI, storage, startup image and moved transport tests | Missing board mode, container, emulator feature, image family or required transport case |
| Self-contained Scribe test, shared helper, rename and mixed change | Overbroad focused route, lost consumer, duplicated Bifrost work or missing conservative fallback |
| Missing prerequisite, empty filter, killed job, stale plan or partial rerun | A required result passes without completing the intended work on that revision |
| Cold checkout, cache hit, changed asset, failed setup and retry | Stale server, skipped journey, repeated compatible setup, leaked service or overlapping writer |
| Full PR and nightly | Narrowed full coverage, omitted isolated checks or paid verification runner |

Use comparable existing runs where available. Record revision, change class, runner, cache state, queue, setup, build, link, transfer, execution, cleanup, retries, last required finish and runner-minutes. Preserve unknowns where phases are combined. Report observed reductions in targets and starts separately from time savings. No new benchmark or pre-change full timing run. A red or incomplete run diagnoses costs but cannot qualify a speedup for the whole workflow.

## Stage boundaries

[Stage 2](../../../completed/2026/ci-selection.md#deferred-at-completion-maintainer-exception) recorded 15 of 18 product jobs passing on [PR 302](https://github.com/bohmian-ai/wyrd/actions/runs/51945193856). Families, journeys and Bifrost failed. That historical result establishes neither the current failure cause nor a timing baseline.

- **Stage 3 exit.** Show a live scoped test PR and a scoped production PR through detection, actual work and successful `ci complete`. Compare local and CI selections for the same base and candidate. Verify that the local command runs the supported checks and identifies outstanding hosted work. Demonstrate standalone and combined setup, correct positive and negative coverage and the workspace inventory, qualifying changes and combined reuse result. Record remaining bottlenecks. Keep the authorized fork reconciliation proof outstanding if no real fork candidate exists.
- **Stage 4.** Complete live full and partial-rerun reconciliation, recovery case comparison including Oracle and the six outstanding family cases, and any outstanding authorized fork proof. Own test consolidation, fixture sharing, partition balance and full qualification. [Revision 3](../../../initiatives/test-gate-runtime/requirements.md) requires three consecutive successful full workflows under 3,600 seconds from creation through last required finish, reporting full PR and nightly separately, plus three consecutive successful warm local gates under the same limit. Track 90% of ordinary scoped PRs within ten minutes separately.
- **Unchanged.** Standard GitHub-hosted verification, RunsOn reserved for release dist LTO builds, existing push and release obligations, no publication or branch changes. Merge Queue activation belongs to Stage 5.
