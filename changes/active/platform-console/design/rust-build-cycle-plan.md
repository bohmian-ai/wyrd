# Wyrd Rust build architecture and cycle-time plan

Follow the [implementation assignment](../HANDOFF.md#bridge-to-task-004)
in order. This plan supplies the procedures and acceptance checks for that
assignment. [Console revision 5](../spec.md) governs the product and
[TASK-003B](../tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md)
owns the cutover between S06 and S07. Keep all evidence in platform-console.

**Progress before TASK-003B.** The [Vortex merge](../review/vortex-merge-05/verdict.md)
passed and landed in `41608b63e`. [S01–S06](../review/phase0-04/verdict.md)
passed and landed in `2c090fced`, the base for TASK-003B. Phase 0 moved some
shared fixtures. S07 covers the remaining test dependencies.

After independent 003B PASS, resume at [S07](#s07--move-standalone-fixtures-below-wyrd-testing).
Use the [owner map](#53-target-crate-dag) for S10–S21 and the
[build checks](#10-build-isolation) for acceptance. S22–S25 preserve the
public contracts and remove demonstrated duplication. S26 closes the build
work before TASK-004 readiness review.

The investigation found three distinct problems.

1. Cargo is compiling equivalent dependency graphs with different flags, features, and target directories.
2. `wyrd-server` combines 200,747 lines of Rust into one library, with another 105,818 lines in one integration-test target.
3. The testing infrastructure makes small changes pay for server, benchmark, analytical engine, and SDK capabilities they do not exercise.

The remaining work targets the edit loop. Changing a private handler should
leave unrelated packages fresh. Splitting a crate can also increase link work
or put more dependencies on the build's critical path. The checks below
establish what Cargo actually builds. They do not establish a speedup ratio.

---

# 1. Executive summary and build requirements

## 1.1 Current baseline

The following inventory is historical, from `556ba5b37` after TASK-001-R2. All pre-merge file counts, graphs and fixture locations below are discovery aids.

### Verified local disk consumption

| Artifact | Current size |
|---|---:|
| `target/debug` | **72 GiB** |
| `target/debug/deps` | 35 GiB |
| `target/debug/incremental` | 31 GiB |
| `target/debug/build` | 1.9 GiB |
| Rust libraries within `deps` | 20.51 GiB |
| Rust metadata within `deps` | 5.85 GiB |
| Loose `.rcgu.o` files within `deps` | 1.20 GiB |
| Largest integration executable | 1.3 GiB |
| Largest server executable | 1.3 GiB |
| Python extension | 1.2 GiB |
| Individual server `.rlib` | 625 MiB |
| Individual `wyrd-spec` `.rlib` | 185–200 MiB |

The reported 80–90 GiB high-water mark is credible. The current checkout no longer has a separate `target/aarch64-apple-darwin` directory, so its historical contribution cannot be measured directly.

**The biggest disk problem is incremental compiler state and duplicated libraries.** Removing loose object files would recover relatively little.

### Verified duplicate builds

Two existing fingerprints provide particularly strong evidence.

```text
target/debug/.fingerprint/
  wyrd-server-ef8223e1feac7eb0/lib-wyrd_server.json
  wyrd-server-d202ed3eb655fe0f/lib-wyrd_server.json
```

Both have the same Cargo profile and server features.

```text
profile = 15754601356016074624
features = ["bench", "test-support"]
```

Their flags differ.

```text
[]
```

```text
["-C", "link-arg=-undefined",
 "-C", "link-arg=dynamic_lookup"]
```

Both produced approximately 625 MiB server libraries.

The artifact inventory also contains:

- Seven server library fingerprints.
- Six large `wyrd-spec` libraries.
- Two approximately 295 MiB Bifrost libraries.
- 1,348 library fingerprints carrying `dynamic_lookup`.
- 3,652 library fingerprints without that flag.

One server fingerprint has a 288.4-second interval between its invocation marker and completed metadata. This corroborates the reported delay, although fingerprint timestamps cannot establish the exact Cargo wall time or prove its cause.

### Workspace compilation boundaries

Physical Rust source lines, including comments and inline tests:

| Package or target | Lines | Primary problem |
|---|---:|---|
| `wyrd-server` library | **200,747** | Monolithic runtime and HTTP compilation |
| Server integration target | **105,818** | One giant test compilation unit |
| `wyrd-spec` | **81,703** | Workspace-wide invalidation |
| `wyrd-capacity` | 49,783 | Benchmark machinery enters ordinary harnesses |
| `wyrd-client` | 48,723 | Broad client and heavy dev dependencies |
| `wyrd-sql` | 35,988 | Shared durable dependency |
| `wyrd-testing` | 24,975 | Server and benchmark graph amplification |
| `wyrd-auth` | 24,240 | Shared authentication dependency |

Static analysis of 54 workspace manifests found 37 direct and 40 transitive reverse consumers of `wyrd-spec` through normal dependency declarations, including optional edges.

Changing that package potentially invalidates most of the workspace.

## 1.2 Acceptance targets

For S07 onward, use observable build boundaries as the acceptance criteria.

| Workflow | Required result |
|---|---|
| Pure client, storage or domain library test | Only the selected owner and its required dependencies. No server root or full testing harness. |
| Focused server journey | One selected journey target and its real prerequisites. The worker uses the same feature family as the journey. |
| Ordinary server and SDK testing | One test-support server variant, no benchmark features, duplicate host targets or global Python flags. |
| Public SDK build | No server package. |
| Incremental server build | A private domain edit leaves unrelated owners fresh under the checks in §10. |
| Disk | Retain the Phase 0 limits of 35 GiB for development, 50 GiB including release-fast and 60 GiB peak. Reuse the disk report from normal builds. |

The original latency, cold-build and 5× goals remain historical aspirations.
S07–S26 require no historical timing reconstruction, timing thresholds, new
measurement harness or dedicated reference hosts. Keep functional coverage
on macOS arm64, Linux x86_64 and Linux arm64. Report measured times only
when available and identify the actual command and build configuration.

---

# 2. The pinned `wyrd-vortex` integration

## 2.1 Exact upstream history

These six historical extraction commits explain the architecture. Their step IDs belong to Bifrost. The integration includes all subsequent work through the §2.4 pin.

| Commit | Step | Change | Files |
|---|---|---|---:|
| `9ab7f06a86` | S00 | Reconcile build authority, prerequisite failures, incremental release triage | 49 |
| `e5bed5ebf4` | S01 | Extract `bifrost-storage`, close 15 reverse dependencies | 377 |
| `21e2753e70` | S03 | Extract `bifrost-forge`, move maintenance contracts | 48 |
| `fa9ee5a952` | S02 | Extract `bifrost-ingest`, share scan sizing and profiles | 62 |
| `bef591bacf` | S04 | Extract `bifrost-execution`, invert attempt bindings | 277 |
| `f16593b904` | S05 | Retire `vala-bifrost-redux`, complete `bifrost-oracle` cutover | 298 |

The actual commit order places S03 before S02.

The resulting dependency structure is:

```text
bifrost-oracle
├── bifrost-execution ───┐
├── bifrost-ingest ──────┤
├── bifrost-forge ───────┤
└── bifrost-storage ◄────┘
```

The important decisions are architectural.

- Storage owns the shared lower-level capabilities.
- Execution receives attempt-specific bindings.
- Oracle owns orchestration.
- Attempt state stays outside cached execution plans.
- Consumers migrate in the extraction commit.
- The old package disappears at final cutover.
- No transitional compatibility crate remains.

`bifrost-execution/src/attempt.rs::ExecutionAttempt` is the most relevant precedent for server decomposition. It solves an ownership dependency by supplying concrete capabilities at the appropriate lifetime.

Apply that discipline to `AppState`.

## 2.2 What upstream actually measured

The primary records are under:

```text
changes/active/bifrost-vortex-nextgen-olap/
  results/build-timings/
    baseline-unsplit-noinc-diagnostic/
    post-5crate/
      BUILD_DECISION.md
      summary.md
      summary.json
    post-5crate-oracle/
```

The recorded host was a Linux Ryzen 9950X with 32 logical CPUs and approximately 92 GiB RAM.

| Edit class | Unsplit median | Five-crate median | Improvement |
|---|---:|---:|---:|
| Engine | 20.17 s | 6.80 s | 3.0× |
| Scan | 20.55 s | 13.20 s | 1.6× |
| Fused execution | 20.04 s | 14.17 s | 1.4× |
| Scribe | 20.19 s | 5.82 s | 3.5× |
| Forge | 20.02 s | 6.07 s | 3.3× |
| Oracle test | 19.62 s | 8.39 s | 2.3× |
| Server-only edit | 15.15 s | 18.66 s | Regression |
| Warm test compilation | 22.93 s | 23.64 s | Regression |
| No-op check | 0.28 s | 0.31 s | Approximately unchanged |

The corrected Oracle measurement matters. Its initial measurement edited a file that had moved into execution. The upstream team detected the invalid measurement and reran it against the actual Oracle owner.

Release-triage rebuilds improved from approximately 331 seconds to 20.14–24.47 seconds, or 13.5–16.4×.

Those release numbers combine profile changes and decomposition. They should not be attributed exclusively to crate splitting.

## 2.3 Build conventions to import

Preserve these conventions already in the pinned history.

| Upstream commit | Convention |
|---|---|
| `09184f568` | Direct host Cargo build for the TS testing addon, grouped nextest journeys, database template reuse |
| `34ba4f71c` | Refresh generated Hakari feature unification |
| `e6b6ba93e` | Remove self-development dependency and align required test features |

Leave `scripts/measure-bifrost-build.py` and its Bifrost-specific invocation
intact. Workspace extraction uses the existing build and test lanes in §10.

## 2.4 Merge strategy

Use the full local Git object `4eb345e781d51cf0c6b5f3f1aa1940d62846309e`.
Do not pull a moving branch, wait for publication, include dirty worktree files
or replay individual extraction commits. Verify the object with
`mise exec -- git rev-parse --verify '4eb345e78^{commit}'`. If absent, obtain
that exact object from the Vortex repository before proceeding.

At console `f9eac4dfec` a trial merge reports 71 conflicted paths. The incoming
lock contains 98 local Git package sources. Use those sources on this machine for now.
Take the full revisions and Git URLs from the pinned root manifest.

| Fork | Approved integration revision |
|---|---|
| arrow-rs | `f45d930c50c2513d5a2245cea46b826230536240` (amended 2026-12-20 from incoming `9924758fdc4d94e7bf12d4de99f01d623a28fcba` to retain console A's `ConversionOptions` / `cast_with_conversion_options` safe-cast contract in `crates/shared/wyrd-client/src/experiments/table.rs`) |
| datafusion | `95ef4d64504438dd8544b81df2b266b5d9ed9825` |
| datafusion-distributed | `7f0aa22cb7904c08c263ec1e7a146f112609db73` |
| iceberg-rust | `9850dfd7161fb7f654ad6ef02625142775ad5189` |
| iceberg-compaction | `be6db90f44f0f9488c7f987815cf40ee560a4686` |
| vortex | `1f7280e2c1b0e5fd02dfb0f78c94720917d66bfa` |

**Maintainer amendment recorded 2026-12-20 (`FIND-VMERGE-01`).** Keep all six
local `file:///home/thorrester/Documents/GitHub/<fork>` Git repositories with
`arrow-rs` pinned to `f45d930c50c2513d5a2245cea46b826230536240` (direct child of
`9924758fdc4d94e7bf12d4de99f01d623a28fcba`, required by console A's unchanged
`wyrd-client` experiment safe-cast policy) and the other five forks pinned to
their exact incoming revisions above.

1. Keep all six `file:///home/thorrester/Documents/GitHub/<fork>` Git sources
   and revisions, including iceberg-compaction’s nested iceberg-rust dependency.
   Verify each object with `mise exec -- git -C <fork-directory> cat-file -e <full-sha>^{commit}`.
   Cargo must read committed objects, never uncommitted checkout contents.
   Do not publish the forks, switch to a branch head, use path dependencies
   or rewrite nested manifests. Remote availability is deferred. A different
   host needs the same repositories at those paths or a later portable source
   update before running the unchanged matrix. Report missing host evidence.
2. Merge the pinned history into the console branch after capture A. Retain the
   five engine owners and port console deltas into them. Resolve contracts
   against their architecture owners. Check ingress budgets, tenant usage,
   auth, transport, gRPC, WAL recovery, Oracle and outbox behavior even in
   files Git merged cleanly. Scan live sources, manifests, tasks and CI for
   retired paths and imports. Do not restore the removed crate.
3. Preserve the pinned snapshot publication migration and all console
   migrations. Apply the approval in §2.5 and verify the database behavior.
4. Resolve the lock with Cargo, preserving unrelated pins. Regenerate Hakari
   and run `mise run check:workspace-hack`, `mise run check:deps`,
   `mise run check:tenant-isolation` and `mise run codegen:check`. In an isolated
   checkout on this machine with a fresh target and access to the six local
   repositories, run `mise exec -- cargo fetch --locked`
   and the isolated production build `mise exec -- cargo build --locked -p wyrd-server --bin wyrd-server`. Match each resolved Git URL and
   full revision in Cargo metadata and the lock to the incoming pins. Verify both input commits are ancestors of the integrated revision.
5. Keep the lanes introduced by `5f68b283c`. Exercise `mise run verify:bifrost:rust`
   and `mise run verify:bifrost:cost-contracts:fast`, preserving their selected
   cases and the full acceptance lanes. Reuse `test:bifrost:kernel`,
   `test:bifrost:rust` and scoped Bifrost linting. Run the regression checks in §11 before capture B.

## 2.5 Snapshot publication

**Maintainer approval recorded 2026-12-20.** Import the following migration
unchanged from `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` as part of this merge.

- File — `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql`
- Git blob — `5a45bcca620575043a02c4ddbce99be3f69b94a3`
- Functions — `vala.bifrost_lock_table_snapshot_publication` and
  `vala.bifrost_publish_table_snapshot`

The owning specification arrives with the pinned history. During integration,
record the date, source revision, file and both functions above as an approved
publication-only decision in OC-3 of
`changes/active/bifrost-vortex-nextgen-olap/specs/phase1-2-bulk-orphan-cleanup.md`.
Cite that section in the merge evidence. This records the approval already
given. Leave the broader cleanup proposal in draft and automatic bulk orphan
cleanup disabled. Preserve applied migrations. No other SQL changes are approved.

A bulk upload writes data files before the catalog makes them visible.
If publication waits behind maintenance, the upload can expire during that
wait. The first function locks the affected rows. The second checks the
deadline and table version after the wait, then updates the metadata pointer
only if it still matches. Neither function deletes files.

Compare the incoming file byte-for-byte with the pin. Run the repository
migrator against both an empty database and one migrated at A, which already
has later migration numbers. Exercise
`crates/vala/vala-sql/src/queries/olap_catalog.rs::publish_snapshot` through
the real catalog writer on repository PostgreSQL. Lock maintenance authority
before the table in one transaction. The second statement must evaluate
PostgreSQL time after the wait. Check the persisted pointer before and after
each case. A valid publish advances it once, a stale version or pointer
returns conflict, and a deadline crossed under a held lock returns expired.
Neither rejection may advance the pointer. A second tenant with the same
logical table name must retain its own pointer throughout.

---

# 3. Phase 0 — Immediate build-graph and profile repairs

## S00 — Establish comparable measurements across the merge

The [merge review scope](../review/vortex-merge-01/verdict.md) removed the
repeated compilation measurements and S00/B/C timing harness. The
[final merge verdict](../review/vortex-merge-05/verdict.md) closed all
18 findings. Do not reconstruct historical timings or reopen Phase 0.

A identifies the console parent `f9eac4dfec`, B the integrated merge
`41608b63e` and C the final S26 tree. Report the parent revision, merge verdict and final
functional and graph evidence in the handoff. Mark unavailable historical
timings as unmeasured. They do not block the remaining work.

---

## S01 — Eliminate Python global compiler-flag contamination

**Priority: highest.**

### Current problem

`py:setup` runs dependency synchronization and `maturin develop --features testing`.

The Python testing extension reaches `wyrd-testing`, which reaches the entire server graph. The existing fingerprints demonstrate that macOS extension linker arguments have reached ordinary dependency compilation.

Cargo documents how host builds propagate Rust flags and how explicit targets create separate artifact directories in its [build-cache reference](https://doc.rust-lang.org/cargo/reference/build-cache.html).

### Decision

Use direct host Cargo builds for editable development extensions. Keep maturin for wheel production, packaging and publication verification.

Modify:

```text
Cargo.toml
sdks/wyrd-sdk-python/Cargo.toml
sdks/wyrd-sdk-python/build.rs
sdks/wyrd-sdk-python/pyproject.toml
mise.toml
```

Add `pyo3-build-config` at the workspace's existing PyO3 0.29 version. Make it an SDK-local build dependency.

The new build script uses:

```rust
fn main() {
    pyo3_build_config::add_extension_module_link_args();
}
```

Apply the extension-module configuration only to extension builds. Follow the resolved PyO3 version's supported configuration and preserve the current ABI selection.

Cargo supports [cdylib-specific linker arguments](https://doc.rust-lang.org/cargo/reference/build-scripts.html#rustc-link-arg-cdylib). PyO3 documents the [extension linking mechanism](https://pyo3.rs/main/building-and-distribution#macos).

### New task responsibilities

| Task | Responsibility |
|---|---|
| `py:env` | Synchronize dependencies without rebuilding the local package |
| `py:build` | Build the ordinary native extension |
| `py:build:testing` | Build the extension with testing capabilities |
| `py:setup` | Compose environment setup and the testing extension |
| `py:test:unit` | Run the established unit suite against a current development extension |
| `py:wheel` | Use maturin's packaging workflow |

Development builds use the existing module name `wyrd._wyrd`, with the SDK's current Python, extension-module and ABI feature selection.

Use the interpreter's extension suffix and copy the resulting `_wyrd` cdylib atomically into the editable Python package. Preserve package metadata, entry points, authored stubs and pytest discovery.

Do not import the source checkout's extension when testing a published wheel.

### Acceptance

- Rust → Python → Rust leaves every unaffected server dependency fresh.
- No Python-specific `dynamic_lookup` arguments appear in server, Bifrost, SQL, DataFusion, or `wyrd-spec` fingerprints.
- Python unit, testing, and integration imports work.
- `check:py-wheel-no-testing` passes.
- Only `wyrd-sdk-python` enables owner crates' `python` features.

---

## S02 — Remove duplicate TypeScript host target trees

### Current problem

Before integration both TS native builds entered the NAPI CLI. The installed CLI adds an explicit `--target` even when building for the current host.

That creates:

```text

target/debug/
target/aarch64-apple-darwin/debug/
```

Those are distinct Cargo artifact graphs.

### Decision

Keep the integrated `09184f568` testing-addon build and verify it uses the host graph.

```bash
mise exec -- cargo build --locked -p wyrd-sdk-ts-testing
```

Install the host output using `${CARGO_TARGET_DIR:-target}`.

| Host | Source library | Installed addon |
|---|---|---|
| macOS arm64 | `libwyrd_sdk_ts_testing.dylib` | `wyrd_testing.darwin-arm64.node` |
| Linux x86_64 | `libwyrd_sdk_ts_testing.so` | `wyrd_testing.linux-x64-gnu.node` |
| Linux arm64 | `libwyrd_sdk_ts_testing.so` | `wyrd_testing.linux-arm64-gnu.node` |

Destination:

```text
sdks/wyrd-sdk-ts/testing/
```

Keep both existing `napi_build::setup()` build scripts.

Extend the same mechanism to the public addon's fast development build.

```bash
mise exec -- cargo build --locked -p wyrd-sdk-ts
```

Install `libwyrd_sdk_ts` into `sdks/wyrd-sdk-ts/wyrd/` using the existing `wyrd.<platform>.node` names.

### Separate development from generation

| Task | Behavior |
|---|---|
| `ts:build:dev` | Direct host Cargo build and TypeScript compilation |
| `ts:build:testing` | Direct host Cargo build of private addon |
| `ts:build` | Existing authoritative NAPI generation and public build |
| `ts:napi:check` | Regenerate and compare committed declarations |
| `ts:pack:check` | Verify an installed package in a clean consumer |
| `ts:typecheck` | Existing complete type-checking lane |

Keep NAPI generation available whenever exported native signatures change. Isolate its explicit-target artifacts from ordinary development and remove the temporary generation target after the authoritative check.

Preserve the existing loaders, generated declarations, private testing package and distribution targets.

**Exit:** Ordinary TS development creates no host-triple target directory and does not rebuild an unchanged server.

---

## S03 — Remove benchmark features from the ordinary testing graph

This requires more than deleting one feature.

### Current graph

```text
wyrd-sdk-python/testing ─┐
wyrd-sdk-ts-testing ─────┤
Rust journey tests ──────┤
                         ▼
                    wyrd-testing
                    ├── wyrd-server
                    │   ├── bench
                    │   └── test-support
                    ├── wyrd-benchmark/bench
                    ├── wyrd-capacity
                    │   └── wyrd-benchmark/bench
                    └── bifrost-oracle
                        ├── bench-support
                        └── test-support
```

`wyrd-testing/src/gateway_capture.rs` also uses `wyrd_capacity::gateway_upstream`. Removing `wyrd-capacity` without relocating that fixture breaks ordinary gateway tests.

### Target graph

```text
Ordinary integration and SDK testing
  wyrd-testing
  ├── wyrd-server/test-support
  ├── bifrost-oracle/test-support
  ├── wyrd-dev-fixtures
  └── workspace-hack

Benchmark-specific journeys
  wyrd-testing/bench
  ├── wyrd-server/bench
  ├── wyrd-benchmark/bench
  ├── wyrd-capacity
  └── bifrost-oracle/bench-support
```

### Exact changes

1. Move the server-free gateway response builders, pacing and fixture types from `wyrd-capacity/src/gateway_upstream.rs` into `wyrd-dev-fixtures`.
2. Keep benchmark observations available through the existing benchmark instrumentation abstraction. Ordinary fixtures use its uninstrumented behavior.
3. Migrate capacity and testing consumers directly.
4. Change `wyrd-testing`'s normal server dependency to `test-support` exclusively.
5. Remove `bench-support` from its normal Bifrost dependency.
6. Make `wyrd-capacity` optional.
7. Introduce one explicit `wyrd-testing/bench` capability that enables the benchmark graph.
8. Move benchmark-only reexports and test imports behind that capability.
9. Split benchmark-dependent journey modules into explicitly selected benchmark targets with `required-features`.
10. Preserve their existing test coverage and scheduled CI execution.

The affected tests include:

- Scribe benchmark-control stage and publication.
- Gateway resilience benchmark snapshots and population measurements.
- `platform_admin_e2e`'s benchmark-control availability checks.

The latter must run against both benchmark-enabled and ordinary servers. These journeys use in-process servers, so supplying a separate executable alone cannot achieve the required separation.

### Exit

- Ordinary testing and SDK testing resolve no server `bench`, Bifrost `bench-support`, or capacity driver.
- Benchmark journeys exercise the real instrumented in-process graph.
- The ordinary deployment cannot expose benchmark-control routes.
- Existing release and production dependency exclusions remain enforced.

---

## S04 — Stabilize Cargo profiles and linker selection

The current repository already has good profile decisions. Preserve them.

### Root `Cargo.toml`

Reuse the integrated `release-fast` profile unchanged. Apply development settings without changing shipping profiles.

```toml
[profile.dev]
debug = "line-tables-only"
incremental = true
opt-level = 0

[profile.dev.build-override]
debug = "line-tables-only"

[profile.test]
inherits = "dev"

[profile.release]
codegen-units = 4

[profile.release-fast]
inherits = "release"
incremental = true
codegen-units = 64
lto = "off"

[profile.dist]
inherits = "release"
lto = "thin"
codegen-units = 1
strip = true
debug = false
```

If the repository's pinned Cargo rejects an explicit inheritance declaration on the built-in `test` profile, omit that declaration. Cargo already inherits `dev` for `test`.

### Decisions

- Keep normal dev and test compiler settings identical.
- Keep the existing build-script/procedural-macro debug override.
- Use Cargo's default incremental development CGU count initially.
- Keep `opt-level = 0` for the ordinary developer loop.
- Do not optimize all third-party dependencies.
- Do not introduce `[profile.dev.package.*]`.
- Do not introduce individual dependency overrides.
- Keep overflow checks and debug assertions enabled.
- Preserve the existing published distribution profile.

`release-fast` gives release-oriented development its own stable cache. It should never accidentally replace production release evidence.

This follows the same distinction between development and shipping profiles visible in [DataFusion](https://github.com/apache/datafusion/blob/main/Cargo.toml), [reth](https://github.com/paradigmxyz/reth/blob/main/Cargo.toml), and [rust-analyzer](https://github.com/rust-lang/rust/blob/master/Cargo.toml), adapted to Wyrd's prohibition on per-package profiles.

### Debug information

| Platform | Decision |
|---|---|
| macOS arm64 | Retain Cargo's unpacked split-debug default |
| Linux x86_64 | Retain line tables and default Linux debug placement |
| Linux arm64 | Same as Linux x86_64 |

Do not force `packed` macOS debug information. Avoid adding a debug-symbol packaging step to every edit.

Cargo's [profile documentation](https://doc.rust-lang.org/cargo/reference/profiles.html) describes the platform-specific defaults.

### Linkers

| Platform | Default |
|---|---|
| macOS arm64 | Current Apple system linker |
| Linux x86_64 | Rust toolchain LLD where already supplied |
| Linux arm64 | Existing supported toolchain linker, with LLD provisioned and verified in CI |

Apple made its newer linker the default in [Xcode 15](https://developer.apple.com/documentation/xcode-release-notes/xcode-15-release-notes#Linking). Rust made LLD the default for its x86_64 GNU Linux target in [Rust 1.90](https://blog.rust-lang.org/2025/09/18/Rust-1.90.0/).

Do not force `ld_prime`, `mold`, or `wild` workspace-wide.

Run controlled Linux linker comparisons during S04. Adopt `mold` only if it produces a repeatable improvement of at least 20% in complete focused-test latency on both supported Linux architectures, passes functional checks and is available through the managed toolchain.

Keep `wild` outside the required path.

### `.cargo/config.toml`

The current checkout has no repository `.cargo` directory.

**Leave it absent by default.** There is no justified cross-platform compiler override yet.

Specifically prohibit these workspace-wide settings:

```toml
[build]
target = "aarch64-apple-darwin"
rustflags = ["..."]
```

Any later linker selection belongs under an exact target-specific configuration and must be provisioned consistently. Do not change profile or compiler flags dynamically between ordinary tasks.

---

## S05 — Make Cargo feature resolution predictable

The repository already uses Cargo resolver 2 and Hakari. Preserve them.

### Existing configuration

```text
.config/hakari.toml
```

Current configuration includes:

- Resolver 2.
- Dependency format 4.
- SDK traversal exclusions.
- Development dependencies on `workspace-hack`.
- A normal `workspace-hack` dependency in `wyrd-testing`.

Retain the three excluded binding packages.

Hakari unifies selected dependency features. It cannot solve target differences, profile differences or changing compiler flags. Its [documented behavior](https://docs.rs/cargo-hakari/latest/cargo_hakari/about/index.html) also explains why its dependencies must stay outside production graphs.

### Define five intentional build families

| Family | Features |
|---|---|
| Production | Default production features |
| Ordinary integration | `test-support`, necessary test utilities |
| Benchmark | Explicit `bench` and applicable benchmark support |
| Python binding | Python owner features, optionally testing |
| Distribution | Published platform and packaging features |

Clippy is a separate compilation mode. Its metadata/check artifacts cannot universally replace code-generated libraries.

The goal is to eliminate accidental differences within each family.

### Changes to `mise.toml`

Replace:

```bash
cargo build --workspace --all-features --all-targets
```

as the implementation warm-up.

It currently warms cloud, storage emulator, benchmark, binding and test combinations that most implementation tasks never need.

Replace it with task-specific warm-up lanes.

```text
impl:warm                  ordinary Rust development
impl:warm:server           ordinary server journeys
impl:warm:python           Python testing extension
impl:warm:typescript       public and testing addons
impl:warm:bench            benchmark graph
```

Keep `build:server`'s existing deliberate selection of server, testing and workspace-hack for ordinary journey builds. After S03 this must resolve the normal test-support server without benchmark features.

Retain the Monty worker's `--version` warm-up.

Add focused linting:

```bash
mise exec -- cargo clippy --locked -p <owner> --lib -- -D warnings
```

Keep the current complete workspace all-feature lint lane for integration and CI.

After every new crate or feature change:

```bash
mise exec -- cargo hakari generate
mise run check:workspace-hack
mise run check:deps
```

Never manually edit generated Hakari dependency contents.

### Exit

A package-level fingerprint report must identify every remaining duplicate heavyweight compilation by its intentional feature, target, profile or compilation-mode difference.

---

## S06 — Repair test orchestration and disk control

### Test execution

Extend the integrated grouped invocation pattern.

The current `mise.toml` contains many individually provisioned Rust, Python, TS and journey lanes. Preserve the public task names and coverage while sharing expensive prerequisites.

Use one ordered preparation sequence:

```text
Build required Rust artifacts
    ↓
Build only required native SDK surfaces
    ↓
Start repository PostgreSQL lifecycle
    ↓
Migrate template once
    ↓
Provision isolated test databases
    ↓
Run grouped nextest selection
    ↓
Run required SDK journeys
```

Reuse the repository's existing PostgreSQL lifecycle and fixture capabilities. Keep the integrated template approach with the same tenant and test isolation.

Retain `.config/nextest.toml` resource groups:

- PostgreSQL fixtures.
- Server concurrency.
- Embedded PostgreSQL.
- Release-server ports.
- Peer clusters.
- Saturation-sensitive tests.

Do not increase concurrency blindly. Linker memory pressure and test-server memory pressure must be measured separately.

### Disk management

Introduce:

```text
mise run inspect:rust:disk
mise run clean:rust:stale
mise run clean:rust:fast
```

The inspection task reports profile directories, duplicate library hashes, incremental state, executable sizes and obsolete triples.

The cleanup tasks are explicit maintenance operations. They never run before an ordinary test or while Cargo is active.

Policy:

- One ordinary host target directory per checkout.
- One release-fast cache where needed.
- Packaging targets separate from ordinary development.
- No automatic per-task `cargo clean`.
- No indiscriminate deletion of `.rcgu.o` files.
- No default incremental disabling.
- No default `sccache` for local incremental development.

After S01–S05, perform a one-time controlled reconstruction of the development target for the disk acceptance measurement. Keep the original baseline report.

**Phase 0 exit.** Inspect actual Cargo commands and fingerprints across
Rust → Python → TypeScript → Rust. Require one ordinary test-support server,
no benchmark machinery in ordinary SDK tests, no server compilation for
public SDKs, no duplicate host tree and no Python-only global flags on
ordinary dependencies. Keep explicit benchmark features and shipping lanes.
Recheck 003B owners and selectors against the integrated tree, then execute
003B before S07. All active cases must pass at cutover. Prove interactive
sign-in against Rust. Transfer the populated Verify result and three tenant
search assertions to 004 using the [ledger](../acceptance.md#browser-assertion-transfer).
Keep their expected values and required browser boundary.

---

# 4. Phase 1 — Remove test-harness amplification

The architecture must allow a developer to test an ordinary Rust function without compiling the entire production server.

**Entry condition.** TASK-003B has an independent PASS on the Phase 0 workspace. Preserve its assertion ledger and run the embedded SPA through its actual Rust host.

Capture the current test selections and feature flags from the reviewed
tree before moving them. Use the same selections for the cutover checks.
The Phase 0 verdict remains closed.

## S07 — Move standalone fixtures below `wyrd-testing`

Reuse `wyrd-dev-fixtures::gateway_upstream` and `wyrd-dev-fixtures::metrics`
from Phase 0. Check the remaining `wyrd-server/src` imports of
`wyrd_testing` for standalone capabilities such as

- `StatementCapture`.
- KMS transit fixtures.
- Peer certificate authorities.
- GitHub test keys.
- Log capture.
- Bifrost object-read observation.

These are causing a dependency cycle at the test-graph level.

```text
wyrd-server --dev--> wyrd-testing --> wyrd-server
```

### Decision

Extend the existing:

```text
crates/shared/wyrd-dev-fixtures/
```

with server-independent fixtures.

Move:

```text
statement capture primitives
peer certificate generation
GitHub test credentials
log capture
server-independent KMS fixtures
allocation-count support
```

Keep server-specific fixture conversions in `wyrd-testing`.

For example, the peer CA currently reaches `TestBifrostPeerTls`. Split certificate generation from the conversion into server configuration.

Maintain the existing all-features prohibition against `wyrd-dev-fixtures` depending on `wyrd-server`.

Place server-tier-only fixtures that genuinely need server owners in the appropriate owner's test module.

### Storage and other test-only dependencies

`wyrd-storage/tests/integration/handle_crud.rs::configured_handle` reaches
`wyrd-testing → wyrd-server → wyrd-storage` solely for tracing. The harness
also gates `capacity::install_tracing` behind `bench`. Reuse server-free
tracing setup that honors `WYRD_LOG` and `RUST_LOG` and tolerates an existing
subscriber. Remove the storage manifest's `wyrd-testing` dev-dependency.
Keep the emulator target independently runnable with its existing features.

For each lower-tier harness consumer, trace normal, build and dev edges for
the selected target. Record which cases require a live server. Move standalone
fixtures here and leave the S08 and S09 journeys to their steps. Remove each
unused manifest edge in the same change as its last caller.

**Exit.** No server unit test uses the harness for a standalone fixture.
Capture actual `wyrd-storage --lib` and isolated
`wyrd-storage --features emulator --test integration` compilations. Both must
exclude `wyrd-testing`, `wyrd-capacity`, `wyrd-server` and its extracted
packages, including fresh artifacts. Run `mise run test:storage:handle:emulators`
with its configured services and confirm the local and cloud emulator cases ran.

---

## S08 — Remove the heavy client unit-test graph

The current client tests include:

```text
crates/shared/wyrd-client/src/observe/tests.rs
crates/shared/wyrd-client/src/transport/http.rs
```

They use Bifrost domain-table types and the testing harness's peer CA.

The client also has real server journeys under `tests/integration`.

### Decision

Keep the production `wyrd-client` crate intact.

- Move `pg_bifrost_e2e` and its children into the existing Bifrost
  `server` target in `wyrd-testing`. Use its `observe_ingest` coverage to
  verify client startup against the actual engine's fixed-table schema.
  Keep private startup, mismatch, retry and shutdown tests in the client.
  Build their mock descriptions from the client projection, retaining
  independent reordered, extra, retyped and nullability mutations. A real
  engine mismatch must still fail the cross-crate test.
- Establish the S09 `server_transport` target here for
  `pg_auth_e2e_against_fixture`, `startup_image_journey` and the loopback
  gRPC cases that instantiate a tonic server. Use the S07 certificate
  fixture. Keep client-only transport, Cards and storage dispatch assertions
  in the client target.
- Update the production startup and Kind scripts, fixture-relative paths,
  acceptance map and CI selectors in the move. Run the write/restart/read
  and Kind seed/append/join flows with the original triggers. Verify case
  parity including explicitly selected ignored phases.
- Drop the client’s `wyrd-testing`, `bifrost-oracle` and server-side tonic
  dev edges. Preserve the production tonic client and its feature set.

Cargo compiles declared dev dependencies for test targets even when a test-name filter excludes the test that originally required them. Moving the test body alone is insufficient.

**Exit:** `wyrd-client --lib` compiles without `wyrd-server`, the Bifrost engine or the complete testing harness.

---

## S09 — Move server journeys out of the server package

The current structure deliberately links all 105,818 lines of integration tests into one executable.

```text
crates/wyrd/wyrd-server/tests/integration/main.rs
```

This avoids many giant links, but every change to the integration test source recompiles an enormous target, and the server manifest carries integration-only dependencies into library tests.

### Decision

Move the integration suite into explicit targets owned by `wyrd-testing`, which already has `autotests = false` and capability-oriented test binaries.

Extend S08’s `server_transport` and add the other three explicit targets
under `wyrd-testing/tests/`. Each has a `main.rs` and ordinary child modules.
Keep the existing Bifrost `server` target separate.

| Target | Modules from the server integration target |
|---|---|
| `server_transport` | `pg_router_smoke`, `pg_openapi_contract`, `pg_merge_http_protected`, `pg_grpc_smoke`, `pg_grpc_ingest_smoke`, `pg_bifrost_bulk_load_journeys`, `sandbox_worker` |
| `server_platform` | `identity_e2e`, `identity_ui_e2e`, `pg_experiment_ui_e2e`, `pg_browser_sessions`, `platform_admin_e2e`, `pg_principal_roles`, `pg_operator_connection_routes` |
| `server_verification` | `pg_approvals`, `pg_citation_index`, `pg_deferred_evidence`, `pg_durable_verifier_work`, `pg_hosted_artifacts`, `pg_hosted_compaction`, `pg_hosted_files`, `pg_operator_delivery`, `pg_verification_groups`, `pg_verification_routes`, `pg_verification_runtime` |
| `server_registry` | `pg_card_declaration_route`, `pg_code_review_cache`, `pg_experiment_tracking`, `pg_analytics`, `pg_github_connection`, `pg_github_delivery`, `pg_github_pull_request_extraction`, `pg_github_pull_requests`, `pg_rum_admission`, `storage_e2e` |

Keep qualified test names stable. The harness already enables server
`test-support`. Compile its corresponding modules in the ordinary harness
without adding a second switch. Keep emulator cases opt-in by forwarding
`storage-emulator` to the existing server feature only for that family.
Retain both ordinary and bench-enabled control-route assertions for
`platform_admin_e2e`. Run benchmark-only cases solely in their existing
explicit feature family. Reconcile any new modules by the behavior they
exercise before removing the old target.

Update in the same commit:

- `mise.toml` selectors.
- `.config/nextest.toml` filters.
- CI references.
- Test family scripts.
- `TESTING.md`.
- TASK-001 ingress and TASK-003B browser selectors, including the active acceptance command map.
- Any dependency or tenant-isolation checks containing the old paths.

Remove the original integration target and integration-only server dev dependencies.

Keep the two UI fixtures together in `server_platform` so both call the single
003B launcher. Move the experiment UI fixture with identity even though the
remaining experiment cases belong to registry. Resolve SPA assets from the
actual UI owner after the manifest changes. For cases using Cargo's
`CARGO_BIN_EXE_wyrd-server`, supply the matching server from the repository
build lane and fail if missing. Reconcile test-support and storage-emulator
selection explicitly. Compare discovered cases before and after by feature
family, then execute the moved suites. Empty or reduced selections fail.

### Exit

Use `pg_openapi_contract::the_served_document_describes_the_composed_surface`
as the fixed transport journey. Before relocation run it from
`wyrd-server --test integration`. After relocation run it from
`wyrd-testing --test server_transport` using the same repository PostgreSQL,
worker, SPA and exact nextest filter. Confirm exactly one pass against the
served document. Select the binary explicitly before filtering the case.
The focused run must exclude the other three journey binaries, including
when their artifacts are already cached.

Run all four targets through the affected lanes. Compare the union of
ordinary and test-support cases against the original selections, and the
emulator additions separately. Account for each case once per supported
configuration, including ignored cases that require explicit execution.
Keep the S08 cases in the target inventory without counting them as server
relocations.
A missing assertion, fixture, feature or unintended sibling build blocks S09.
Fix the selection or dependency at its owner before proceeding.

---

# 5. Phase 2 — Decompose `wyrd-server`

## 5.1 Current source graph

| Owner | Lines |
|---|---:|
| `components/` | **91,588** |
| `verification/` | **37,058** |
| Seven OTLP decode/JSON modules | 12,962 |
| `config/` | 8,046 |
| `auth/` | 6,623 |
| `mcp/` | 6,142 |
| `scribe_outbox` | 5,836 |
| `oracle/` | 5,114 |
| `boot/` | 4,885 |
| `http/` | 4,563 |
| `query/` | 4,151 |
| `app/` | 3,939 |
| `grpc/` | 3,461 |
| `state.rs` | 2,868 |
| `bifrost/` | 1,876 |

Largest component domains:

| Domain | Lines |
|---|---:|
| Gateway | **31,567** |
| Platform | 8,549 |
| Cards | 7,467 |
| GitHub | 7,316 |
| Experiments | 5,140 |
| Verification HTTP/API | 4,953 |
| Admin | 4,028 |
| Principals | 4,015 |
| RUM | 3,923 |
| Analytics | 3,888 |

The server also contains approximately:

- 301 `State<AppState>` occurrences.
- 35 `OpenApiRouter<AppState>` occurrences.
- 291 `#[utoipa::path]` occurrences.
- 350 `#[tracing::instrument]` occurrences.

These counts identify compilation exposure. They do not establish the measured cost of those macros.

## 5.2 The central problem — `AppState`

The current `state.rs::AppState` wraps an `Arc<AppStateInner>` containing:

```text
ServerSettings
ServerPostgres
StorageHandle
Bifrost
ServerAuth
Gateway
TenantPolicies
ProcessResources
Verification
Mcp
ExternalMcp
PlatformTelemetry
GithubApp
Health
CancellationToken
TestHooks
```

Moving this complete struct into `wyrd-server-core` would preserve the dependency problem. Every handler crate would still reach gateway, verification, Bifrost, authentication and platform implementation details.

**Keep `AppState` at the composition root. No extracted production crate receives it.**

## 5.3 Target crate DAG

All new packages live under:

```text
crates/wyrd/<package-name>/
```

Use the existing workspace package metadata, lints and dependency declarations. All are server-tier packages, with `publish = false`.

Read each row from consumer to dependency. The last column lists allowed
direct server-tier dependencies. Declare only those actually used. Lower-tier
dependencies stay with their existing owners. The root constructs handles and
binds the adapters. No owner may depend on the root or call another owner's
HTTP handlers.

| Package | Responsibility | Server-tier dependencies |
|---|---|---|
| `wyrd-server-foundation` | PostgreSQL handles, scalar settings, limits, targets, shared timing, metrics and lifecycle-neutral errors | None |
| `wyrd-server-otlp-codec` | OTLP decoding, conversion and decoder-local pooling | None |
| `wyrd-server-outbox` | Staged records, sinks, diagnostic writes and audit events built from supplied attribution | Foundation |
| `wyrd-server-bifrost` | Role lifecycle, Oracle integration, peer services and execution of already-authorized queries | Foundation, outbox |
| `wyrd-server-auth` | Identity and permission services, with separate tenant policy and operator credential modules | Foundation, outbox, Bifrost |
| `wyrd-server-http` | Shared request extractors, error responses and middleware | Foundation, auth |
| `wyrd-server-github` | GitHub App and connections from S15, provider operations, webhooks and delivery adapters from S18 | Foundation, outbox, auth, HTTP |
| `wyrd-server-registry` | Cards, experiments, storage inventory, services and routes | Foundation, outbox, Bifrost, auth, HTTP, GitHub connections |
| `wyrd-server-analytics` | Public query admission and collection, Bifrost routes, analytics, usage and RUM | Foundation, outbox, Bifrost, auth, HTTP |
| `wyrd-server-gateway` | Gateway invocation adapters, capture, controls and ingress | Foundation, outbox, Bifrost, auth, HTTP |
| `wyrd-server-verification` | Direct and queued execution, hosted tools, execution-dependent delivery work and preview | Foundation, outbox, Bifrost, auth, HTTP, registry, analytics, gateway, GitHub |
| `wyrd-server-platform` | Identity, provisioning, administration, principals, operators, tenant policy routes and telemetry | Foundation, outbox, Bifrost, auth, HTTP, registry, gateway |
| `wyrd-server-mcp` | Authenticated inbound MCP transport, registration and dispatch | Foundation, auth, HTTP, registry, analytics, gateway, GitHub, verification, platform, Bifrost |
| `wyrd-server` | Boot, configuration, lifecycle, health, AppState, router composition, gRPC/OTLP ingress assembly, embedded SPA and executable | All required owners |

Use these package boundaries for this change. Within each domain keep
service methods independent of route registration. Each package builds
and tests without its consumers. Keep handlers and services together for
now. Registry consumers may therefore rebuild on a Cards handler edit.
The integrated checks distinguish those consumers from unrelated owners.
Separate router packages and an extra hosted package are outside this plan.

### Size objectives

- Composition root below 25,000 lines.
- Ordinary extracted packages generally below 25,000 lines.
- Gateway and verification may exceed that guideline. Keep each execution path with its owner.
- No package exists solely to reexport moved code.

---

## 5.4 Resolve reverse dependencies before moving modules

Before S10, inventory the post-003B production modules, route registrations,
workers, test hooks and external consumers against this table. For each
crossing name the current symbol and caller, destination, required handles,
cutover step and proving journey. Include inherent methods on `AppState`,
trait implementations, constructors, re-exports and feature-only paths that
a manifest graph cannot see. Resolve unassigned owners and cycles in the map
before moving code. Compare actual Cargo edges with §5.3 after each cut.

| Cut | Existing crossing | Resolution |
|---|---|---|
| S10 | Settings import hosted limits and platform facts. Workers and gateway import boot types. | Lower scalar values and shared worker handles. Boot starts and drains workers, maps owner errors and validates assembled configuration. |
| S11 | OTLP parsing references `ServerGate` | Move decoding with `otlp_decode_pool` and decoder tests. Keep admission and Gate preparation at ingress. |
| S12 | Outbox imports gateway capture, verification results, checkpoints, submissions, platform diagnostics and storage intake | Lower owned records, batch keys, telemetry envelopes and writers. Producers decide what to stage. Move cross-owner fixture setup to its test owner. |
| S12–14 | Oracle peer audit calls `audit_event_unauthenticated`. Other audit helpers import `Caller`, HTTP and `AppState`. | Outbox builds and stages events from explicit fields. Auth supplies caller attribution, makes permission decisions and returns typed denials. HTTP renders them. Preserve each check's audit boundary. |
| S13 | `BifrostBuildInputs` takes `TenantPolicies`. Boot binds usage, admission and built-in tables. | Pass the existing admission and budget observer handles. S12 owns usage emission. Boot reconciles tables before activating roles. |
| S13 | Oracle peer service imports root gRPC query stream and status helpers | Put shared stream framing and status conversion with the peer implementation. Public gRPC reuses them. Root owns listener assembly. |
| S13–16 | Inventory, experiments, usage, RUM and platform telemetry import verification authority, query helpers or error constants | Bifrost owns authorized execution, settlement, shared SQL quoting and table-absence detection. Auth owns `SystemReadAuthority`. Analytics owns public admission and bounded collection. Keep scheduling and missing-table outcomes with callers. |
| S14 | Auth and gateway share API keys, invalidation and token grants | Auth owns the credential cache, grant resolution, channel and invalidation. Gateway consumes the same handles. |
| S14–20 | Platform extractor reads `platform_cookie`. Social and CLI login depend on platform sign-in, directory, provisioning and HTTP responses. | Auth owns session cookie names, parsing and verification. HTTP owns extractor rejection. Platform owns identity routes, sign-in, provisioning and redirects. Root OpenAPI reads the same cookie names. |
| S14–20 | Analytics imports principal routes. Usage and expiration import tenant policy helpers. Verification uses operator secrets. | Auth owns principal access and assignment checks. The tenant policy module owns budgets, revisions and pricing conversion. The operator credential module owns secret operations. Inject their handles directly. Gateway owns governance and platform owns administrative routes. |
| S15 | Cards verify repositories and lock associations through `GithubConnections`. GitHub routes import Cards idempotency parsing. | Establish the connection owner before moving Cards. HTTP owns the shared header extractor. GitHub uses the existing tenant connection for association locking. |
| S15–19 | Storage calls `VerificationControl::authorize_evidence` and `hosted::inspection::preview` | Auth owns the audited File staging grant check. Bind preview with hosted inspection above registry. Registry supplies authorized Card file lookup and inventory. |
| S15 | Verification and MCP call `cards::routes`, inventory and experiment tracking | Expose concrete registry operations, `ObjectInventory` and `Tracking` to all adapters. |
| S18–19 | GitHub submits work and reads presented results. Verification uses GitHub extraction and delivery. | Separate provider operations from execution admission, result lookup and recovery as below. |
| S19–21 | Hosted execution imports MCP descriptors, dispatch and `ExternalMcp` | Move descriptors and operations to their domains. Keep outbound invocation independent of inbound registration. |
| S21 | Health aggregates runtime probes across HTTP and gRPC | Root lifecycle combines existing owner probes for both protocols. Keep test-only hooks out of shipped features. |

### Rule for inversion

Prefer concrete state handles.

Use a narrow existing queue, sender, sink or callback when runtime direction differs from compile-time dependency direction.

For GitHub, keep webhook authentication, installation handling, repository
access, extraction and provider writes with the GitHub owner. Separate
pull-request dispatch from the connection methods in `github/service.rs`.
Bind the existing submission capability at composition. Verification owns
background authority, admission and staging of the accepted work.

The return path is independent. `github/delivery.rs` calls
`VerificationControl::presented` and `InputResolver`, while the runner and
inspection call `GithubDeliveries`. Keep execution reads, recorded-outcome
checks, retry and recovery orchestration together on the verification side.
Pass the required presentation data to GitHub for Check and review writes.
Keep the same delivery keys, pending-state rules, cancellation and durable
outcome acknowledgement. A submission callback alone leaves a reverse edge.

Do not introduce a universal `ServerContext` trait, a dependency injection container, a service locator, or one trait per concrete struct.

For hosted MCP, locate domain tool descriptors beside their operations. The inbound MCP adapter registers them. Hosted verification consumes the same operations directly.

---

## 5.5 Exact `AppState` extraction strategy

Each domain receives a concrete, cheaply cloned state containing only the handles used by that domain.

Illustrative registry boundary:

```rust
#[derive(Clone)]
pub struct RegistryState(Arc<RegistryStateInner>);

pub struct RegistryStateInner {
    pub postgres: Arc<ServerPostgres>,
    pub storage: Arc<StorageHandle>,
    pub auth: AuthState,
    pub inventory: ObjectInventory,
    pub tracking: Tracking,
}
```

The final field types must use the existing owners' clone and lifetime semantics. Do not rebuild a service merely to populate a domain state.

The composition root constructs state once.

```rust
let registry = RegistryState::new(/* existing handles */);
let gateway = GatewayState::new(/* existing handles */);
let verification = VerificationState::new(/* existing handles */);
```

Each domain exposes a state-bound router.

```rust
pub fn cards_router(
    state: RegistryState,
) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(declare_card, get_card))
        .with_state(state)
}
```

The handler itself receives its domain state.

```rust
State(state): State<RegistryState>
```

Use local `FromRef` implementations for narrower extraction where helpful.

The HTTP owner implements Axum extraction on local extractor types using the minimum required authentication handles. Auth returns transport-independent identities and errors. Use generic extraction only where Axum requires it. Keep substantial business logic in concrete, non-generic methods.

### Required invariants

- `AppState` remains an inexpensive process-wide handle.
- No extracted crate imports `wyrd_server`.
- No domain receives the full application registry.
- No client, database pool, credential verifier or resource ledger is reconstructed per request.
- Domain state cloning remains an `Arc` operation.
- Boot remains the owner of initialization and shutdown.
- `bind_object_inventory` remains a single composition-time operation.
- Scribe coordination and Forge compaction runtimes retain their current non-clone lifecycle and post-drain ownership.

This cuts dependency propagation without changing request behavior.

---

## 5.6 OpenAPI and Axum decomposition

The current implementation already does the right thing structurally in:

```text
crates/wyrd/wyrd-server/src/http/router.rs
crates/wyrd/wyrd-server/src/http/openapi.rs
```

`build_router` obtains documentation from the actual registered routes.

Preserve this mechanism.

### Domain responsibility

Each extracted router owns:

- Handler implementation.
- `#[utoipa::path]`.
- Its `routes!` registration.
- Domain-specific DTOs.
- Concrete domain state binding.
- Domain-specific middleware.

### Root responsibility

`wyrd-server/src/http/router.rs` retains:

- `WyrdApiDoc::openapi()`.
- Authentication audience grouping.
- Tenant nesting.
- GitHub callback and webhook placement.
- OTLP placement.
- Gateway ingress placement.
- MCP attachment.
- Protected edge composition.
- `split_for_parts()`.
- Serving `/openapi.json`.

Preserve document modifiers in their current order:

```text
SecurityAddon
BrowserSessionAddon
ProblemMediaAddon
TenantRouteAddon
```

Maintain browser-session path discovery before tenant nesting.

Keep `/mcp` outside OpenAPI and preserve default-deny authentication for unknown protected routes.

### Explicit exclusions

- No second list of HTTP operations.
- No checked-in OpenAPI document.
- No runtime switch that disables documentation.
- No separate OpenAPI-only copy of handlers.
- No generic root router instantiated independently for every domain.
- No removal of required tracing instrumentation.

This distributes macro expansion across compilation units while retaining one authoritative route composition.

---

# 6. Atomic production extraction sequence

Every step follows the upstream atomic-cutover convention.

Each step moves ownership, updates consumers, checks and lanes, removes the
old implementation and runs the affected tests. Record the dependency and
journey results under §10. No step needs a timing comparison to proceed.

No intermediate commit leaves two active implementations. When a later
owner still lives in the root, call the extracted service from that module
until its scheduled move. Never bridge the gap with a dependency back to
`wyrd-server`. Record which consumers still share a compilation unit and
repeat their isolation checks as soon as they separate.

## S10 — Foundation and state ownership

Extract `wyrd-server-foundation`.

Move:

- `ServerPostgres`.
- `ServerTarget`.
- `DeploymentProfile`.
- `LimitsConfig`.
- Scalar `ServerSettings` values.
- Shared timing and metrics definitions.

Keep owner-dependent production validation at the root. `ServerSettings::validate(&Bifrost, &ServerAuth)` cannot move unchanged into a foundation package.

**Proof:** A settings or PostgreSQL wrapper unit test does not compile the complete server.

## S11 — OTLP codec

Extract `wyrd-server-otlp-codec`.

Move the seven codec modules with the decoder-local pool and parsing tests.

Keep admission and `ServerGate = Gate<ScribeOutbox>` preparation in the server integration layer.

**Proof:** Parsing tests compile without Axum router composition, PostgreSQL, gateway or verification.

## S12 — Outbox and staged records

Extract `wyrd-server-outbox`.

Move the persistence-facing portions of:

- `CallCapture`.
- Verification result rows and checkpoints.
- Submission staging.
- Diagnostic writes.
- Object inventory intake records.
- `ScribeUsageEmitter` and its batch encoder from `components/usage/projector.rs`.

Keep the emitter's weak outbox reference, deterministic delivery ID, bounded
wait and group-commit acknowledgement before claim retirement. Exercise retry
and shutdown. This is background delivery. Usage reads remain with analytics.

Keep caller-specific execution and permission decisions with their domain owners.

Existing result conversion and persistence semantics must remain identical.

**Proof:** Unit tests cover staging, retry, failure and shutdown behavior. Existing integration journeys continue to observe the same durable records.

## S13 — Bifrost server integration

Extract `wyrd-server-bifrost`.

Move:

```text
BifrostBuildInputs
OracleBuildInputs
ScribeBuildInputs
ComposedBifrost
RoleLifecycle
Scribe
Oracle
Forge
Bifrost
BifrostComposition
ScribeCoordinationRuntime
ForgeCompactionRuntime
BifrostShutdownReport
```

Change the inputs before moving composition. Replace the concrete
`BifrostBuildInputs::tenant_policies` field with the existing
`IngressAdmission` and `IngressBudgetObserver` handles. Boot derives both
from the same process cache and existing operator pool. Bind admission at
Gate and observation at Scribe, retaining the existing role conditions.
Construct the S12 emitter once the outbox exists. Leave
`BuiltinTables::reconcile` in the boot sequence before role activation.
The platform inventory implementation moves with platform at S20.

Build the Bifrost package without server auth, analytics, platform or the
root. Verify admission refusal, accepted usage accounting and startup with
the reconciled built-ins. Preserve the existing peer and single-process
paths without new traits or per-request construction.

Move the associated server-side Oracle adapters and the already-authorized
execution and settlement path of `ScheduledQueryCaller`. Accept an authorized
context, cancellation and concrete runtime handles. Keep the authenticated
entry point with public admission for S16. Neither auth nor HTTP flows back
into the runtime. Preserve one query dispatch path and terminal accounting.

The current analytical engine remains unchanged.

**Proof:** Existing server startup, role lifecycle, query, ingest, shutdown and recovery tests pass. The five integrated Bifrost packages retain a single server composition owner.

## S14 — Authentication and HTTP foundation

Extract `wyrd-server-auth` and `wyrd-server-http` together.

Complete the lower-level work assigned to S14 in §5.4. Separate authentication
logic from `auth/social.rs` and `auth/cli_login.rs` orchestration, which
stays in the platform module until S20. Move shared error rendering,
idempotency parsing and extractors into HTTP. Move identity route
registration from `components/auth/routes.rs` with the handlers. Neither
auth nor shared HTTP imports platform routes.

Use three separate owners in `wyrd-server-auth`. They share a package
because the same lower-level capabilities are needed before platform and
verification can be extracted. Give callers only the handles they use.

| Owner | Responsibility | Consumers |
|---|---|---|
| Authentication and authorization | Identities, sessions, token grants, credential invalidation, caller permission checks and scoped SYSTEM reads | HTTP, domain services and protocol adapters |
| `tenant_policy::TenantPolicies` | One process cache, existing refresh lifecycle, admission, budget observation, revision advancement and pricing conversion | Boot, registry, analytics, platform and verification |
| Operator credential module with `OperatorSecrets` | Seal, renew and open using the configured KMS handle | Operator administration, verification delivery and outbound MCP |

Boot owns worker lifecycle and constructs `OperatorSecrets` once. Supply it
directly to operator administration, verification and `ExternalMcp`. Remove
the lookup through `state.verification.operator_secrets()` in operator
service and boot. Preserve absent-KMS behavior, tenant binding and delivery
retry. Neither policy nor credentials become fields on a universal auth state.
Keep administration, pricing endpoints and sign-in workflows outside these
modules.

Extract only the reusable SYSTEM read resolution from
`verification/authority.rs`. Keep the tenant, registered table UID grants,
parent visibility checks and existing cache behavior. Execution-specific
authority remains with verification. Move the audited File staging decision
from `VerificationControl` here. Any scoped Verifier run grant still permits
staging. Execution still requires authorization on the exact Verifier.

**Proof.** Build auth without the server HTTP, platform, gateway or verification
packages. Exercise TASK-001 transport, audience isolation, tenant routing,
social and CLI sign-in, browser sessions, grant invalidation, scoped and
denied File staging, parent access, policy refresh, operator credential
failures and per-decision audit assertions.

## S15 — Registry

First establish `wyrd-server-github` with the GitHub App and concrete
`GithubConnections` service. Separate its webhook dispatch and any inherent
methods in `pull_requests.rs` and `extraction.rs` that need later owners.
Keep those workflows on the caller side using the connection service until
S18. Keep every inherent implementation with its type. GitHub must compile
without registry.
Preserve repository preflight and the association lock on the declaration's
own transaction. Include disconnect and re-association races in the proof.

Then extract `wyrd-server-registry`.

Move Cards, experiments and storage capabilities. Keep the storage preview
handler with the verification module until S19. Use registry lookup and
authorization followed by hosted inspection with the same path validation,
limits, digest checks and memory accounting. Keep its route, audience,
OpenAPI operation and audit decision unchanged throughout.

Move reusable operations currently embedded in `cards::routes`, including:

```text
list_cards_for
card_resource
authorize_card_ref
get_card_objects_by_ref_for
get_card_by_ref_for
get_card_for
```

Move them into their owning concrete service implementations.

Bind registry routers before returning them to the root.

**Proof.** Run Cards, repository association, experiments, storage, preview,
authorization and hosted-tool journeys. Verify registry uses the GitHub
connection service and builds without gateway, verification, platform or
inbound MCP. S21 checks the integrated build once all consumers are separate.

## S16 — Analytics

Extract `wyrd-server-analytics`.

Move query HTTP routes, Bifrost HTTP routes, analytics, usage and RUM.

Keep the Bifrost runtime in its server integration owner. The public query
service owns the authenticated path currently in
`ScheduledQueryCaller::authenticated` and the `BoundedQuery` collector.
Pass admitted streams to S13 settlement without duplicating stream handling
or extending a type from another crate. Preserve admission, audited denial
and cancellation for hosted and MCP callers. Use S14 principal and policy operations directly,
without importing platform routes.

**Proof:** Query admission, delegated audiences, tenant isolation, browser RUM resource budgets, OpenAPI and cancellation journeys pass.

## S17 — Gateway

Extract `wyrd-server-gateway`.

Move the gateway component after S12 and S14 have taken staging and credential invalidation. Keep gateway configuration failures typed until boot maps them.

Preserve the existing lower-tier `wyrd-gateway` ownership. The new package owns server adapters and HTTP integration.

**Proof:** Direct and streaming invocation, upstream capture, policy enforcement, limits, settlement and protected ingress journeys pass.

No additional wait is permitted on the gateway request path. Gateway builds
without registry, verification, platform or inbound MCP.

## S18 — GitHub and verification dependency inversion

Complete the S15 GitHub package with callbacks, webhook handling,
pull-request extraction, provider presentation and delivery writes. Bind
both directions in §5.4 now. Keep the execution-dependent part of
`GithubDeliveries` in the verification module for S19. Remove imports of
verification services, submission internals and Cards route helpers from
GitHub. Run the S15 repository association journeys with the new webhook path.

**Proof.** Exercise installation, signed webhook handling, duplicate
delivery, extraction, admission, execution, cancellation, retry and restart.
Check the resulting verification evidence and recorded delivery outcome.
The GitHub package builds without registry or verification.

## S19 — Verification runtime

Extract `wyrd-server-verification`.

Move:

```text
verification/
components/verification/
```

Include the preview handler and delivery orchestration assigned above.
Use S14 operator credential access and policy handles, S15 registry services,
S16 query admission and S18 provider operations. Verify the package builds
without platform or inbound MCP.

Move `mcp/external.rs::ExternalMcp` into the hosted execution module
in this step. Boot supplies the existing PostgreSQL, operator credential
and screened HTTP handles. Keep its outbound permission and destination
checks. Hosted tools call domain operations directly. S21 registers the same
descriptors and operations for inbound MCP.

Keep direct and hosted execution in this package with distinct modules and
selectable tests. Preserve existing engine and executor boundaries.

**Proof:** Direct verification, queued work, hosted execution, checkpoints, artifacts, evidence and restart recovery pass.

## S20 — Platform

Extract `wyrd-server-platform`.

Move platform administration, principals, identity routes, operators, tenant-policy routes and fleet diagnostics.

Finish the S14 sign-in and provisioning move. Platform consumes the shared
policy cache and gateway governance operations. It owns the administrative
HTTP surface. Operator administration consumes the S14 credential handle
directly. Platform builds without verification or inbound MCP.

**Proof:** Platform administration, identity, role assignment, operator connection and managed-tenant journeys pass.

This becomes the principal Rust owner for subsequent platform-console implementation.

## S21 — MCP and final root cutover

Extract `wyrd-server-mcp`.

Move authenticated MCP registration and dispatch. Leave outbound invocation
with S19. Replace remaining handler imports,
including operator body decoding, with the owning services or shared request
parsing. Confirm HTTP and gRPC health use the same lifecycle probes.

Reduce `wyrd-server` to:

```text
src/
  main.rs
  lib.rs
  app/
  boot/
  config.rs
  state.rs
  http/
    router.rs
    openapi.rs
    spa.rs
  grpc/
  protocol assembly
```

Remove obsolete component module trees. Migrate direct server consumers in
test and integration code. Keep production CLI and SDK dependencies on the
client side of the boundary.

Retain legitimate root lifecycle exports such as `WyrdServer`, `BootedServer`, `BootExit` and `build_router`. Move domain imports to their actual owners.

**Exit.** Reconcile every §5.4 entry, including health, SPA embedding,
test support, build scripts and conditional exports. Run the two integrated
edits in §10.2 with all consumers present. The composition root is below
25,000 Rust lines, owns no domain implementation and passes the affected
end-to-end journeys.

---

# 7. Phase 3 — Reduce `wyrd-spec` and remaining workspace fan-out

## 7.1 Why `wyrd-spec` is expensive

The current 81,703-line package contains:

| Module | Lines |
|---|---:|
| Card | 19,629 |
| Vala | 13,380 |
| Auth | 8,635 |
| Verification | 6,625 |
| Error catalog | 6,154 |
| Gateway | 5,009 |

It also contains approximately:

- 1,011 `utoipa::ToSchema` references.
- 1,163 server conditional-compilation references.
- 1,237 derive declarations.

Its default feature set is empty. `server` enables schema functionality, while `test-utils` enables test-specific capabilities.

The current graph contains actual cross-module references:

- `ids.rs` calls `card::prompt::is_valid_parameter_name`.
- Card, verification and Vala contracts refer across domain boundaries.
- Error and query definitions refer across boundaries.

A directory-by-directory split would reproduce cycles or create a giant facade.

## S22 — Reduce unnecessary spec feature variants

First preserve the capability boundary.

| Consumer | Spec features |
|---|---|
| Ordinary client and SDK production | Default |
| Server owners requiring OpenAPI schemas | `server` |
| Integration harness | Required test utilities and server schemas |
| Code generation | `server` |
| Isolated specification tests | Minimum required features |

Audit every declaration of `wyrd-spec`.

Align genuinely shared development graphs. Remove redundant feature selection where the same invocation already supplies it.

Do not enable `server` globally. The existing dependency check explicitly prohibits default `wyrd-spec` from reaching `utoipa`, SQL, Tokio and other runtime dependencies.

Retain the central error catalog at:

```text
crates/wyrd-spec/src/error.rs
```

**Exit.** Inspect resolved features for each family separately. Run the
production exclusions, specification tests and code generation check. Preserve
features required by a package built alone, even when a workspace build
would supply them. Record a no-change result if all selections are necessary.

## S23 — Reduce leaf invalidation within `wyrd-spec`

Trace the RUM, graph, GitHub and experiment contracts to their callers.
Remove only unused feature edges or duplicate validation and conversion
already owned in `wyrd-spec`. Keep Rust imports, generated schemas and SDK
output stable. Run affected contract tests and `mise run codegen:check`.
If no such edge or duplicate exists, record that finding and advance.
Moving modules inside one crate gives no Cargo-level isolation. Separate
contract crates or a changed public surface require `SPEC_REVISION_REQUIRED`.

## S24 — Protect the foundational contract core

Keep the following together during this change:

- Durable IDs and foundational newtypes.
- Stable public error catalog.
- Card identity and registration.
- Deeply coupled verification and Vala contracts.
- Shared validation primitives.

Remove the `ids → card::prompt` dependency. Put the shared ASCII identifier
predicate in `ids` with crate visibility. Use it from `validate_identifier`
and the existing public `is_valid_parameter_name` function. Keep the 64-byte
limit on the ID path only. Verify the common invalid-character cases and the
different length behavior, then run the specification and code generation
checks. Preserve all public imports and error codes.

Do not attempt a foundational IDs-only crate as a universal speed fix. Its consumers also depend on authentication, audit, storage, Vala and error contracts.

A foundational public contract change must legitimately rebuild consuming code. The primary mitigation is reducing how frequently ordinary product changes modify that foundation.

### Platform-console rule

Keep approved projections in their owning `wyrd-spec` modules. Route and
presentation changes alone must not modify foundational IDs, validation
or public schemas. Keep unrelated product changes outside this work.

---

# 8. What explicitly should not be split

| Owner | Decision | Reason |
|---|---|---|
| `wyrd-sql` | Keep intact initially | 35,988 lines, existing transaction and tenancy ownership, limited reverse fan-out |
| `wyrd-client` | Keep production library intact | One SDK-facing client is a locked decision |
| `wyrd-auth` | Keep existing shared authentication ownership | Security and shared-shell boundaries matter more than LOC |
| `wyrd-capacity` | Remove from ordinary builds | Reachability is the immediate problem |
| `wyrd-testing` | Retain one full harness owner | Move standalone fixtures below it and optional benchmark work outside its default graph |
| Every HTTP endpoint | Do not create endpoint crates | Excess Cargo scheduling and linking overhead |
| Every data transfer type | Do not create micro-contract crates | Excess dependency edges and poor discoverability |
| Bifrost engine | Leave to Vortex | Its upstream decomposition already exists |
| Card/verification/Vala contracts | Keep coupled until proven separable | Existing reverse dependencies |
| Composition-only helper functions | Keep local | Tiny crates would provide no measurable isolation |

For SQL, respect the existing `WyrdPostgres`, `OperatorPool`, `TenantConn` and caller-owned transaction boundaries.

The build refactoring adds no SQL, permission or storage changes. The incoming Vortex migration is handled separately in §2.5.

---

# 9. Macro expansion and monomorphization

## S25 — Remove demonstrated compilation duplication

Use the S21 build output and the S22 feature audit. If neither shows a
duplicate unit, redundant macro expansion or repeated generic implementation,
record that result and proceed to S26. No nightly profile, additional
package or speculative rewrite is required.

For a demonstrated duplicate, correct the shared owner. Keep Axum handlers
thin, bind state once per domain and move repeated generic work into the
existing concrete service. Keep one schema derive per contract and one
registration per route. Preserve tracing fields and redaction. Do not add
boxing, dynamic dispatch or new runtime work to reduce compilation.

**Exit.** Show the offending duplicate is gone using the same command that
exposed it. Re-run its affected tests and the composed OpenAPI journey for
route or schema changes. Leave intentional feature families intact.

---

# 10. Build isolation

Use the builds already needed for the change. The only controlled source
edits are the two S21 checks below. No per-crate stopwatch, cold rebuild
sequence, SDK switching exercise, repeated samples or timing CI lane.

## 10.1 Focused builds and tests

| When | What to inspect | Failure condition |
|---|---|---|
| S07–S08 | Selected library test artifacts and the S07 emulator target | The root, full harness, capacity driver or an excluded engine appears even as a fresh artifact. |
| S09 | Exact OpenAPI journey and before/after case inventory by feature family | The focused run selects another binary, loses a case or bypasses a real prerequisite. |
| S10–S21 | Each new owner’s normal dependencies plus its actual focused test build | A forbidden edge, full harness, root dependency or unrelated journey binary enters the owner test. |
| S22–S25 | Resolved features for affected consumers and emitted contracts | A client acquires server schemas, a required standalone feature disappears or generated output changes. |

Use the package and target filters in the owning `mise` lane. Capture Cargo
artifact or verbose build output for the actual target, including reused
units. Check package, target kind, profile and enabled features. A normal-edge
tree alone omits dev dependencies. A test-name filter alone cannot limit
which binaries Cargo prepares. A missing selection or incomplete log cannot
prove isolation. Use the locked feature tree to explain unexpected edges.

## 10.2 Integrated edit checks

At S21, warm `mise run build:server` on the tested tree and retain the same
profile, toolchain, features, SPA inputs and target directory. This task
prepares the embedded SPA, selects `wyrd-server`, `workspace-hack` and
`wyrd-testing` together and runs the worker warm-up. A standalone production
build resolves a different graph.

Make one behavior-preserving private body change at a time on an isolated
copy of the tested sources. Keep signatures, routes and generated assets
unchanged. Run the same task with Cargo verbose output. Restore the exact
source bytes and rebuild the unchanged tree before the second edit. Verify
restoration even on interruption. Never clean or override the target directory.

| Edit | Must rebuild | Must stay fresh | Permitted downstream work |
|---|---|---|---|
| Registry `list_cards_http` | Registry | Gateway, analytics, GitHub, auth, Bifrost and outbox | Verification and platform consume registry services. MCP and root may rebuild. |
| Platform `list_tenants` | Platform | Registry, gateway, verification, analytics, GitHub, auth, Bifrost and outbox | MCP consumes platform services. MCP and root may rebuild. |

Use the actual symbols at their new paths. Verify each required fresh unit is
in the selected graph and the edited owner ran. The final binary can relink.
For any other dirty unit, trace its dependency path, feature change or
build-script input. Fix unrelated invalidation before accepting the cut.
A dirty Cargo unit can still reuse rustc incremental work. Record observed
rebuilds without inferring time saved.

## 10.3 Evidence and failure handling

Keep one short build section in the packet's existing implementation
evidence. Record the tested revision, owner changes, commands, selected
counts, relevant fresh and rebuilt packages, and functional results.
Link existing logs. Reuse S21 evidence at S26 unless an intervening change
alters the checked graph, build inputs or owner boundaries. Repeat only
affected checks. Inspect disk once with `mise run inspect:rust:disk` on the
normal build tree. Do not create extra profiles solely to measure them.

If a required check fails, fix the responsible edge, fixture or build input
and rerun that check. If the correction requires a different package
direction or public contract, stop and report the conflicting decision.
Keep duration data from ordinary commands when useful for diagnosis.
No percentage threshold selects a package boundary in this change.

---

# 11. Maintain runtime correctness throughout

Use the accepted 003B selections as the starting point. Re-run affected
ingress, identity, browser, Bifrost ingest, query, role lifecycle and recovery
journeys after each move. Exercise permitted and denied tenant access,
credential invalidation, streaming disconnect and usage accounting where
affected. Compare actual selected cases, assertions and feature combinations.
Require real prerequisites and a positive control for each probe. Preserve
aggregate failures. The temporary pre-003B Board exceptions have expired.

Preserve [authorization](../../../../architecture/wyrd-security-posture.md#authorization-and-policy),
[recording](../../../../architecture/wyrd-design.md#recording-and-eventual-consistency)
and [durability](../../../../architecture/bifrost-design.md#durability-and-visibility).
With listeners connected, warm direct verification issues zero PostgreSQL
statements and a warm Oracle read issues zero catalog statements. Show that
the same probes count a real lookup. Build refactoring does not authorize
changes to reads, public contracts, deployment modes or durability boundaries.

Build refactoring must introduce **zero additional runtime waits**.

| Path | Allowed behavior |
|---|---|
| Direct verification | Warm in-memory resolution, existing sanctioned waits only |
| Gateway | Existing credential and snapshot handling, configured limits and budget operations |
| Oracle | Warm cached cut and definition behavior |
| Scribe | Existing append acknowledgement and fence semantics |
| Audit | Stage on the process outbox without blocking the operation |
| Verification evidence | Existing asynchronous staging and durable Bifrost ownership |

Every extraction involving these paths includes a written wait audit covering PostgreSQL, Scribe, object storage and Vault.

Preserve:

- Permission and tenant checks.
- Audit commit boundaries.
- Statement-count budgets.
- Existing EXPLAIN evidence.
- Cache invalidation.
- Cancellation.
- Shutdown ordering.
- Request IDs.
- Secrets handling.
- Generated contracts.
- SDK and protocol behavior.

Build isolation cannot establish runtime behavior. For every
affected path, link each added or moved wait to its governing allowance and
run focused functional checks with active probes. Follow the repository’s
[testing rules](../../../../AGENTS.md#testing). When the maintainer explicitly
requests hot-path benchmarks for this change, require a full clean
`mise run bench:l1:<engine>` with verdict VALID and comparison to the newest
same-experiment, same-host record under `benchmarks/history/` before PASS.
Smoke, `--steps` and `--allow-dirty` runs cannot supply that evidence.

---

# 12. CI and everyday developer workflow

## 12.1 Focused development lanes

Reuse existing `mise` tasks first. At S07 supply the missing focused Rust
library check, test and lint operations in `mise.toml`. At S09 wire focused
journey selection into the same PostgreSQL and build prerequisites as the
existing server lane. Use these names for operations with no existing owner.

| Task | Required behavior |
|---|---|
| `dev:check <package>` | Locked library check for that package only |
| `dev:test <package> <filter>` | Locked library nextest selection, failing on no matches |
| `dev:lint <package>` | Focused library Clippy with warnings denied |
| `dev:journey <target> <filter>` | Prepare the real server and repository PostgreSQL, select one explicit `wyrd-testing` test target and fail on no matches |
| `build:server` | Preserve the existing test-support feature family, SPA prerequisite and worker warm-up |
| `inspect:rust:disk` | Reuse the existing artifact and cache report |

A pure library test must not inherit `build:server`, template setup or SDK
preparation from an aggregate task. Retain the existing Python, TypeScript,
release and generation lanes.

Ordinary development tasks must not automatically trigger:

- Workspace `--all-features`.
- Workspace `--all-targets`.
- Full SDK regeneration.
- Wheel builds.
- NAPI packaging.
- Benchmarks.
- Unrelated PostgreSQL journeys.
- Full workspace linting.

Required acceptance lanes remain mandatory at the appropriate task boundary.

## 12.2 CI structure

| Lane | Responsibility |
|---|---|
| Fast Rust | Changed owners and directly affected consumers |
| Rust journeys | Real server and PostgreSQL integration |
| SDK Python | Binding verification, stubs, unit and integration journeys |
| SDK TypeScript | Host addon, generated declarations, type checking and journeys |
| Contracts | Code generation and schema parity |
| Graph integrity | Hakari, dependencies and tenant isolation |
| Full workspace | Existing format, lint and aggregate checks |
| Release | Distribution builds and packaging verification |

At S10 extend `scripts/checks/deps.sh` to cover the root and each
extracted server package in the applicable production exclusions. The
current literal `wyrd-server` match misses suffixed names. Compare resolved
direct normal edges against §5.3 for each new owner. Check forbidden
transitive paths separately. Keep the existing client,
SDK, capacity and fixture restrictions. Separately inspect actual test
artifacts including dev and build dependencies. Normal edges alone miss S07.

Update `.github/scripts/select-ci.py`, its selection tests, path filters,
`mise` prerequisites, nextest groups and tenant isolation checks with each
move. Exercise representative changed paths for both owners and consumers,
including the Bifrost-only selection, embedded SPA and storage emulator.
Verify the required suites still select real cases and focused unit lanes
avoid unrelated server builds.

Cache keys must include the compiler version, host, lockfile, relevant profile configuration and feature family.

Do not cache arbitrary source-specific incremental directories across unrelated CI revisions. Cache stable dependencies and toolchain artifacts. Keep complete incremental caches on persistent same-host benchmark runners where their lifecycle is controlled.

---

# 13. Platform-console integration

Follow the [handoff](../HANDOFF.md#bridge-to-task-004) as the sole schedule.
Run one Cargo graph at a time per target directory. Attach build evidence
to the same source revision as the functional results.

After independent TASK-003B PASS, preserve the recorded browser assertions,
generated contracts, shared fetch and Query lifecycle,
embedded SPA and direct server assertions across S07–S25. Future feature
work consumes these owners. No second set of helpers or proxy host is needed.

At S26 correct active selectors in the acceptance map and proposed 004–011
tasks against actual retained packages. Keep historical review evidence
immutable. For 004, trace the real password login through 002 grants, 003B
session and query helpers, Bifrost seeds and 001 Oracle submission observation.
Check the transferred Verify assertions still have a named owner. Leave
implementation of the three searches and populated Verify to 004.

---

# 14. Final acceptance — S26

Do not declare this change complete based on a successful workspace build.

Require all of the following:

- [ ] Both pinned inputs are ancestors, the cold build resolves the six pinned local Git sources and the accepted merge and Phase 0 verdicts are linked.
- [ ] TASK-001–003 behavior survives the approved 003B transfers. Independent 003B PASS and current active-suite results are attached.
- [ ] Full `mise run verify:bifrost` and release `mise run verify:bifrost:cost-contracts` pass alongside the affected SDK and CI checks.
- [ ] No ordinary Python build contaminates shared Rust compiler flags.
- [ ] No ordinary TypeScript build creates a duplicate host-target graph.
- [ ] Ordinary SDK testing does not compile benchmark machinery.
- [ ] Focused client, storage and domain unit tests exclude the server root. S07 storage library and emulator artifact checks and the real emulator cases pass.
- [ ] S09 accounts for every moved case and proves the focused OpenAPI journey selects only its own target.
- [ ] The two §10.2 edits rebuild the intended owner and leave unrelated packages fresh. Any required recheck reflects the final graph.
- [ ] All existing SDK, integration and protocol journeys remain covered.
- [ ] No compatibility crates or transitional reexports remain.
- [ ] The composition root is below 25,000 Rust lines.
- [ ] Every §5.4 caller, worker and route has an owner. The retained graph passes production exclusions and direction checks. CI selects affected owners and journeys at their new paths.
- [ ] Production and default contract dependency exclusions pass.
- [ ] Code generation matches the approved post-003B contracts.
- [ ] The existing disk report covers the active profiles. Apply §1.2 limits to those present and record any unobserved peak or absent profile separately.
- [ ] Release and distribution behavior remains intact.
- [ ] Hot-path verification and wait audits pass.
- [ ] macOS arm64, Linux x86_64 and Linux arm64 verification passes.
- [ ] The §1.2 build boundaries hold. S22–S25 account for each resolved dependency or duplicate and identify where no change was needed.
- [ ] Active selectors and remaining browser transfers resolve against the tested tree.

Record failures against the affected step and keep 004 on hold until
resolved. Submit the tested owner map, commands, selected counts, build
evidence and remaining browser transfers for TASK-004 readiness review.
For A/B/C, provide the parent revision, accepted merge verdict and final
tree results per S00. No timing reconstruction is required.
S26 does not itself mark TASK-004 READY.
