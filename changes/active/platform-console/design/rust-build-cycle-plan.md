# Wyrd Rust build architecture and cycle-time plan

Follow the [implementation assignment](../HANDOFF.md#bridge-to-task-004)
in order. This plan supplies the procedures and acceptance checks for that
assignment. [Console revision 5](../spec.md) governs the product and
[TASK-003B](../tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md)
owns the cutover between S06 and S07. Keep all evidence in platform-console.

The investigation found three distinct problems.

1. Cargo is compiling equivalent dependency graphs with different flags, features, and target directories.
2. `wyrd-server` combines 200,747 lines of Rust into one library, with another 105,818 lines in one integration-test target.
3. The testing infrastructure makes small changes pay for server, benchmark, analytical engine, and SDK capabilities they do not exercise.

The upstream Bifrost work provides a useful extraction methodology and measurement harness. Its results also demonstrate why splitting crates alone will be insufficient.

**Scope of investigation:** Read-only inspection of the current checkout, Cargo artifacts, manifests, build tasks, upstream history, and upstream measurement records. No files changed. No builds or benchmarks ran.

---

# 1. Executive summary and quantified targets

## 1.1 Current baseline

The following inventory is historical, from `556ba5b37` after TASK-001-R2. Recollect it at S00. All pre-merge file counts, graphs and fixture locations below are discovery aids.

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

These are engineering targets, not claims about performance already achieved. Establish the exact local baseline in S00.

Measure on the maintainer's macOS arm64 machine and a dedicated Linux x86_64 reference runner. Require functional parity on Linux arm64.

| Workflow | Median target | P95 ceiling |
|---|---:|---:|
| Warm no-op Cargo check | 1 s | 2 s |
| Warm no-op focused nextest | 3 s | 5 s |
| Private domain edit → check | 3 s | 6 s |
| Private domain edit → focused unit test | **8 s** | **15 s** |
| HTTP handler edit → focused test | 12 s | 20 s |
| Router composition edit → server build | 15 s | 30 s |
| Server edit → focused HTTP journey, excluding fixture provisioning | 25 s | 45 s |
| Isolated contract edit → focused consumer test | 15 s | 30 s |
| Foundational `wyrd-spec` edit → server check | 45 s | 90 s |
| Python-only source edit → focused test | 5 s | 10 s |
| TypeScript-only edit → focused test | 5 s | 10 s |
| Native Python binding edit → importable extension | 25 s | 45 s |
| Native TS binding edit → importable addon | 20 s | 40 s |
| Warm release-fast leaf edit → server | 30 s | 50 s |
| Switching Rust → Python → TS → Rust with unchanged sources | 10 s total Cargo work | 20 s |

Additional budgets:

| Resource | Target |
|---|---:|
| Ordinary development target directory after the prescribed mixed-language sequence | ≤35 GiB |
| Development plus active release-fast artifacts | ≤50 GiB |
| Routine laptop high-water mark | ≤60 GiB |
| Duplicate host target directories | Zero |
| Global Python linker flags on ordinary dependencies | Zero |
| Server variants in ordinary testing/SDK graph | One |
| Server compilation during a pure domain unit test | Zero |
| Server compilation during a public SDK-only build | Zero |
| Cold dev server build | ≥30% reduction against A |
| Cold published `dist` build | No regression greater than 5% against A |

Require **at least 5×** on the representative loop in §10.1. The 10× figure is aspirational. Measure this through complete developer journeys, including repeated builds and fixture startup. A faster `cargo check` alone does not satisfy the goal.

No architecture can guarantee that every possible six-hour task finishes within a fixed duration. This plan makes repeated compilation of unrelated work an explicit failure.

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

Extend the integrated measurement owner:

```text
scripts/measure-bifrost-build.py
```

It already supplies:

- Controlled source mutations.
- SHA-256 restoration verification.
- Child-process cleanup.
- Cargo timing collection.
- Feature graph capture.
- Warm-up runs.
- Repeated measurements.
- Partial summaries after interruption.

Generalize this implementation once for workspace measurements. Retain the Bifrost-specific measurement classes and their existing invocation.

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
   and the locked build from §10.2. Match each resolved Git URL and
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

Use a clean, isolated snapshot of console A at
`f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` with its own lockfile and no
local overrides. Capture A before merging. Capture B on the verified merge
before S01. Capture C at S26. Use the same external driver on
both clean trees. Take the pinned measurement script from Git for A without
changing A. Extend that owner once for workspace classes and preserve its
existing Bifrost interface. S01 starts only when both captures are reproducible.

Record the source tree, toolchain, host, flags, Cargo environment, target
directory, graph, fingerprints, per-package times, link and execution times,
fixture setup, addon installation and disk bytes deduplicated by inode.
Freeze real mutations, qualified tests, expected results and commands per class
before recording A. Keep the same behavior through later path changes.
Record A→B, B→C and A→C separately on the same host and toolchain. Report
which changes came from integration and which came from subsequent work.
An empty selection, failed fixture or missing workflow supplies no sample.

Inventory the [three passed reviews](../HANDOFF.md#1-completed--passed-tasks)
and their actual selections, including account 10/10 and Board 30/32 with
the two named failures. Preserve the full exit code separately from focused
passing timings. Record proof under §10.4. No pre-merge optimization or test
relocation belongs in S00.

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

## S07 — Move standalone fixtures below `wyrd-testing`

`wyrd-server/src` contains 24 references to `wyrd_testing` for capabilities such as:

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
gateway mock response builders
allocation-count support
```

Keep server-specific fixture conversions in `wyrd-testing`.

For example, the peer CA currently reaches `TestBifrostPeerTls`. Split certificate generation from the conversion into server configuration.

Maintain the existing all-features prohibition against `wyrd-dev-fixtures` depending on `wyrd-server`.

Place server-tier-only fixtures that genuinely need server owners in the appropriate owner's test module.

**Exit:** No production server `src` unit test needs `wyrd-testing` solely to obtain a standalone fixture.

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

- Move cross-engine schema agreement tests into the existing integration journey owner.
- Use server-free certificate fixtures for transport unit tests.
- Move real server and Bifrost integration tests into the harness-owned test targets.
- Remove unnecessary `wyrd-testing`, Bifrost engine and server-side tonic dev dependencies from the client manifest.
- Preserve every cross-crate integration assertion.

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

Create exactly four server journey targets initially.

| Target | Existing modules |
|---|---|
| `server_transport` | Router smoke, OpenAPI contract, ingress, gRPC, protected HTTP, sandbox worker |
| `server_platform` | Identity, browser sessions, platform administration, principals, operator connections |
| `server_verification` | Verification, approvals, hosted runtime, artifacts, citations, deferred evidence |
| `server_registry` | Cards, experiments, analytics, GitHub, storage, RUM |

Assign all remaining modules to the corresponding owner during the same cutover. Preserve the existing feature-conditioned cases and their supported execution modes.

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

### Important constraint

Compare against the post-003B suite immediately before relocation. Require
a ≥25% drop in median focused journey time and a combined cold test build
within 10% of baseline. If four targets fail, measure two (transport/platform
and verification/registry) with the same rules and UI grouping. If both fail,
revert the unsuccessful relocation and report the blocker before continuing.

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

```text
                         wyrd-server
                 boot, lifecycle, composition
                              │
              ┌───────────────┴───────────────┐
              │                               │
      HTTP domain routers              protocol adapters
              │                               │
    ┌─────────┼─────────┐                ┌────┴────┐
    │         │         │                │         │
 platform   registry   analytics        MCP      OTLP
    │         │         │                │         │
    └──────┬──┴────┬────┘                │         │
           │       │                     │         │
         gateway   verification ─────────┘         │
           │       │                               │
           └───┬───┘                               │
               │                                   │
        domain services                       OTLP codec
               │
          server-auth
               │
        server-bifrost
               │
         server-outbox
               │
         server-foundation
               │
      existing Wyrd owner crates
```

The following table is authoritative for direction. Dependencies listed are the principal new server-tier edges. Existing lower-tier dependencies remain available only to their rightful owners.

| Package | Moves from `wyrd-server/src` | New server-tier dependencies |
|---|---|---|
| `wyrd-server-foundation` | `postgres.rs`, settings, limits, target values, shared metrics definitions, request timing, lifecycle-neutral errors | None |
| `wyrd-server-otlp-codec` | Seven `otlp_*` parsing and conversion modules | None |
| `wyrd-server-outbox` | `scribe_outbox`, shared staged persistence records and sink implementations | Foundation |
| `wyrd-server-bifrost` | Bifrost composition from `state.rs`, role lifecycle, server Oracle integration, non-HTTP Bifrost adapters | Foundation, outbox |
| `wyrd-server-auth` | `auth/`, authenticated identities, permission owners, credential extraction, browser-session primitives | Foundation, outbox, Bifrost |
| `wyrd-server-http` | HTTP error mapping, shared request extraction and middleware primitives | Foundation, auth |
| `wyrd-server-registry` | Cards, experiments, storage inventory, their domain services and HTTP routes | Foundation, outbox, Bifrost, auth, HTTP |
| `wyrd-server-gateway` | `components/gateway`, gateway ingress, controls, capture, invocation adapters | Foundation, outbox, Bifrost, auth, HTTP |
| `wyrd-server-github` | GitHub connection and delivery services, callbacks and webhook handlers | Foundation, outbox, auth, HTTP, registry |
| `wyrd-server-verification` | `verification/`, `components/verification`, hosted executors and direct execution | Foundation, outbox, Bifrost, auth, HTTP, registry, gateway, GitHub |
| `wyrd-server-platform` | Platform, principals, admin, operators, tenant-policy routes, platform telemetry | Foundation, outbox, Bifrost, auth, HTTP, registry |
| `wyrd-server-analytics` | Analytics, query routes, Bifrost HTTP routes, usage and RUM | Foundation, outbox, Bifrost, auth, HTTP |
| `wyrd-server-mcp` | MCP transport, authenticated dispatch, tool registration | Foundation, auth, registry, verification, Bifrost |
| `wyrd-server` | Boot, configuration assembly, lifecycle, AppState, router composition, gRPC/OTLP ingress assembly, executable | All required owners |

These are candidate package boundaries subject to §10.4. Keep responsibilities together when a split fails its gate. Avoid creating a separate crate for every HTTP component.

### Size objectives

- Composition root below 25,000 lines.
- Ordinary extracted packages generally below 25,000 lines.
- Gateway and verification permitted to exceed that limit until their measured edit paths justify another split.
- No package exists solely to reexport moved code.

---

## 5.4 Resolve reverse dependencies before moving modules

The current server contains real cycles that prevent straightforward Cargo extraction.

| Existing dependency | Resolution |
|---|---|
| Auth state uses gateway API keys and channel invalidation | Move gateway credential cache and shared invalidation ownership into server-auth |
| Gateway consumes auth route token types | Move token-grant resolution into the authentication service |
| Platform extractor reads `platform::console::platform_cookie` | Authentication owns session cookie parsing and constants |
| Verification calls `cards::routes` helpers | Move operations into registry services and call them from HTTP and verification |
| Verification hosted execution uses storage inventory | Registry owns the concrete inventory capability |
| Verification calls experiments tracking | Registry owns `Tracking` |
| Gateway uses verification telemetry envelopes | Move shared staging envelopes into the outbox owner |
| GitHub calls verification control | Supply verification submission capability at composition |
| Verification calls GitHub connections | GitHub exposes its concrete connection service |
| Verification calls MCP descriptors and helpers | Move tool argument contracts and dispatch operations to the corresponding domain owner |
| Hosted execution uses `ExternalMcp` | Separate outbound MCP capability from inbound MCP registration |
| Outbox imports gateway and verification runtime state | Move owned persistence records and staging contracts below producers |
| Config imports hosted runtime limits and platform facts | Move scalar settings below runtime owners, retain full validation at composition |
| OTLP parsing references `ServerGate` | Separate parsing from server-owned admission and preparation |

### Rule for inversion

Prefer concrete state handles.

Use a narrow existing queue, sender, sink or callback when runtime direction differs from compile-time dependency direction.

For GitHub and verification:

```text
GitHub delivery event
    ↓
Existing verification submission capability
    ↓
Verification owner
    ↓
GitHub connection service, when required
```

The submission capability is constructed by the root. GitHub does not depend on the verification engine implementation.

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

The authentication owner implements its shared request extractors through the minimum required authentication state boundary. Use generic extraction only where Axum requires it. Keep substantial business logic in concrete, non-generic methods.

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

A step moves ownership, updates all consumers, updates dependency checks and lanes, removes the previous implementation, compiles, runs the affected tests, and records timing evidence.

No intermediate commit leaves two active implementations.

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

Move all seven codec modules, approximately 12,962 lines.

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

Move the associated server-side Oracle adapters.

The current analytical engine remains unchanged.

**Proof:** Existing server startup, role lifecycle, query, ingest, shutdown and recovery tests pass. The five integrated Bifrost packages retain a single server composition owner.

## S14 — Authentication and HTTP foundation

Extract `wyrd-server-auth` and `wyrd-server-http` together.

Close the authentication, gateway credential cache and platform-cookie cycles in the same commit.

Move authentication extraction, permission handling, shared HTTP error translation and middleware primitives.

Preserve the server-tier ownership required by `architecture/wyrd-security-posture.md`.

**Proof:** TASK-001 transport journeys, audience isolation, tenant routing, browser sessions, credential cache behavior and audit assertions remain intact.

## S15 — Registry

Extract `wyrd-server-registry`.

Move cards, experiments and storage capabilities.

Move reusable operations currently embedded in `cards::routes`, including:

```text
list_cards_for
card_resource
authorize_card_ref
get_card_objects_by_ref_for
```

Move them into their owning concrete service implementations.

Bind registry routers before returning them to the root.

**Proof:** Cards, experiments, storage, authorization and hosted-tool journeys pass. A private card handler edit does not recompile gateway implementation or verification implementation solely through HTTP composition.

## S16 — Analytics

Extract `wyrd-server-analytics`.

Move query HTTP routes, Bifrost HTTP routes, analytics, usage and RUM.

Keep the Bifrost runtime in its server integration owner.

**Proof:** Query admission, delegated audiences, tenant isolation, browser RUM resource budgets, OpenAPI and cancellation journeys pass.

## S17 — Gateway

Extract `wyrd-server-gateway`.

Move the current 31,567-line gateway component after credential invalidation and staging dependencies have been lowered.

Preserve the existing lower-tier `wyrd-gateway` ownership. The new package owns server adapters and HTTP integration.

**Proof:** Direct and streaming invocation, upstream capture, policy enforcement, limits, settlement and protected ingress journeys pass.

No additional wait is permitted on the gateway request path.

## S18 — GitHub and verification dependency inversion

Extract `wyrd-server-github`.

Move connection, callback, webhook, delivery and pull-request behavior.


Use the narrow verification submission capability described in §5.4.

Expose `GithubConnections` to hosted verification.

**Proof:** GitHub installation, pull-request extraction, delivery, execution and resulting verification evidence remain correct.

## S19 — Verification runtime

Extract `wyrd-server-verification`.

Move:

```text
verification/
components/verification/
```

This starts at approximately 42,011 lines.

Close remaining hosted-tool dependencies on MCP, registry and GitHub through their newly established owners.

Keep direct execution in the same owner as the initial extraction. Preserve existing engine/executor boundaries.

**Proof:** Direct verification, queued work, hosted execution, checkpoints, artifacts, evidence and restart recovery pass.

### Conditional second extraction

Permit a later `wyrd-server-hosted` extraction only when the measurement harness establishes all three:

1. Hosted implementation edits exceed the 15-second focused-test ceiling.
2. A prototype produces at least a 25% repeated improvement.
3. The additional package does not regress direct verification or release rebuilds by more than 5%.

The initial plan does not require that extra crate.

## S20 — Platform

Extract `wyrd-server-platform`.

Move platform administration, principals, identity routes, operators, tenant-policy routes and fleet diagnostics.

Keep the concrete tenant-policy cache below consumers that require it. The platform package owns its administrative HTTP surface.

**Proof:** Platform administration, identity, role assignment, operator connection and managed-tenant journeys pass.

This becomes the principal Rust owner for subsequent platform-console implementation.

## S21 — MCP and final root cutover

Extract `wyrd-server-mcp`.

Move authenticated MCP registration and dispatch. Keep outbound MCP handling available independently to verification.

Reduce `wyrd-server` to:

```text
src/
  main.rs
  lib.rs
  app/
  boot/
  config/
  state.rs
  http/
    router.rs
    openapi.rs
  grpc/
  protocol assembly
```

Remove obsolete component module trees and migrate direct consumers in CLI, MCP and testing code.

Retain legitimate root lifecycle exports such as `WyrdServer`, `BootedServer`, `BootExit` and `build_router`. Move domain imports to their actual owners.

**Exit:** The composition root is below 25,000 Rust lines, has no domain implementation backlog, and passes the end-to-end build and journey matrix.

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

## S23 — Reduce leaf invalidation within `wyrd-spec`

Inspect the dependency paths for RUM, graph, GitHub and experiment edits.
Remove avoidable coupling within the existing pure contract owner where the
measurements show a benefit. Keep the same Rust imports, schema generation
and SDK output. Record the rebuild set even when no change qualifies.
Separate contract packages and a new public import surface are outside this
bridge. A required ownership change returns `SPEC_REVISION_REQUIRED`.

## S24 — Protect the foundational contract core

Keep the following together during this change:

- Durable IDs and foundational newtypes.
- Stable public error catalog.
- Card identity and registration.
- Deeply coupled verification and Vala contracts.
- Shared validation primitives.

Move the parameter-name validator out of the Card implementation dependency if the owning pure validation layer can eliminate the existing `ids` reverse reference.

Do not attempt a foundational IDs-only crate as a universal speed fix. Its consumers also depend on authentication, audit, storage, Vala and error contracts.

A foundational public contract change must legitimately rebuild consuming code. The primary mitigation is reducing how frequently ordinary product changes modify that foundation.

### Platform-console rule

For the passed console and TASK-004 onward, keep approved typed console projections inside the specification authority while isolating their package-level invalidation from unrelated shared contracts where the approved ownership permits it.

Do not make every console projection change a modification to the root specification library.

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

## S25 — Profile compiler work and repair measured hotspots

Use the S00 harness to identify where Rust spends its time.

Enable optional diagnostic collection outside the normal compiler cache.

```bash
mise exec -- cargo +nightly rustc \
  --locked \
  -p wyrd-server-gateway \
  --lib \
  -- \
  -Zself-profile
```

Run equivalent captures for the server composition root, verification, HTTP, registry and specification owners.

Use a separately provisioned diagnostic toolchain and target directory. Never switch the ordinary development cache between stable and nightly during measurements.

Collect:

- Macro expansion.
- Type checking.
- Trait solving.
- MIR construction.
- Monomorphization.
- LLVM code generation.
- Linking.
- Generic instantiation counts.
- Large generated functions.

### Axum

Make handlers thin.

```text
Extract request
    ↓
Authenticate and authorize
    ↓
Invoke concrete service method
    ↓
Map typed response or error
```

Keep substantial work outside generic `Handler`, `Service`, extractor and middleware instantiations.

Bind domain router state before aggregation.

Avoid duplicating large layer stacks across individual routes.

Do not introduce boxing on request paths solely to improve compilation without measuring its runtime impact.

### Utoipa

Keep each schema derive with its owning contract.

- Remove genuinely duplicated DTO definitions.
- Preserve runtime document generation.
- Preserve one handler registration per endpoint.
- Avoid blanket schema enablement in client-only builds.
- Keep domain-specific OpenAPI expansion inside domain packages.

### Tracing

Preserve mandatory server handler instrumentation.

- Use explicit skipped sensitive inputs.
- Keep structured fields.
- Move reusable work outside instrumented wrappers.
- Avoid formatting expensive data into spans unnecessarily.
- Remove duplicated internal instrumentation only where observability remains equivalent and measurement establishes a material benefit.

### Generic Rust code

Use the established pattern of a small generic boundary calling a concrete implementation.

Prioritize repeated large instantiations in:

- HTTP response conversion.
- Serialization.
- Gateway protocol conversion.
- Verification executor dispatch.
- Error mapping.
- Test fixture construction.

Every optimization must show at least a 10% improvement in its affected compilation unit or a measurable end-to-end developer improvement.

---

# 10. Verification and measurement harness

## 10.1 Measurement classes

Use the following stable identifiers throughout the change.

| Class | Source mutation and operation |
|---|---|
| `cold_server_dev` | Fresh target, build server |
| `cold_server_dist` | Fresh target, build distribution server |
| `warm_noop_check` | No changes, focused check |
| `warm_noop_test` | No changes, focused nextest |
| `otlp_private_edit` | Private OTLP parsing implementation |
| `cards_private_edit` | Card service implementation |
| `platform_handler_edit` | Platform handler body |
| `gateway_private_edit` | Gateway request conversion |
| `verification_private_edit` | Verification implementation |
| `hosted_private_edit` | Hosted executor implementation |
| `router_wiring_edit` | Root route composition |
| `openapi_edit` | Domain operation metadata |
| `integration_test_edit` | Existing focused journey assertion |
| `spec_leaf_edit` | Independent leaf contract |
| `spec_foundation_edit` | Foundational specification implementation |
| `client_private_edit` | SDK-facing client implementation |
| `python_source_edit` | Editable Python source → focused pytest without native rebuild |
| `typescript_source_edit` | TS source → focused test without native rebuild |
| `server_http_edit` | Server handler → real focused HTTP journey |
| `python_native_edit` | Python binding |
| `typescript_native_edit` | TS binding |
| `sdk_switch` | Rust → Python → TS → Rust |
| `release_fast_edit` | Optimized private implementation rebuild |
| `disk_mixed_workflow` | Prescribed mixed development sequence |

Each mutation must compile and preserve behavior. Select real private code or existing test assertions, rather than adding comments that may only change parser-level work.

When an extraction moves an anchor, update its location and validate the new package through Cargo output.

**Acceptance loop.** On each reference host run, in order, one
`cards_private_edit` to a focused unit test, one `platform_handler_edit` to
its focused test and one `server_http_edit` to a real passing TASK-001 ingress
journey. Use the same qualified cases and successful assertions across A, B
and C. Sum the three wall times in each repetition, from writing each edit
through successful command exit, including linking, server and fixture startup,
execution and teardown. Exclude only the source/cache resets between edits.
Divide the median A sum by the median C sum on that host. Never average ratios
or replace a journey with a unit test. For the separate §1.2 HTTP budget also
report the duration excluding only measured fixture provisioning.

Time each private-domain edit separately for check and test, restoring the
warm baseline between them. Apply the §1.2 limits to each applicable owner.
Measure native edits through successful import in a fresh interpreter or Node
process. For disk and switching, use one new target per configuration. Warm
the server, Python testing extension and both TS addons, then repeat the
unchanged Rust → Python → TS → Rust sequence. Sum Cargo time on the repeat.
Measure deduplicated development bytes before adding the optimized server,
combined bytes after it and peak bytes throughout. Keep cold builds separate.

## 10.2 Baseline commands

Use `wyrd-server` for the registry example at A and B. After extraction use
the package that actually owns the case. Verify one exact match before timing.
A has no `release-fast` profile. Use Cargo command-line config for A only,
matching the integrated release inheritance, incremental setting, 64 codegen
units and disabled LTO. Do not modify A's manifest.

### Server build

```bash
mise exec -- cargo build \
  --locked \
  -p wyrd-server \
  --bin wyrd-server \
  --timings \
  --message-format=json
```

### Focused development check

```bash
mise exec -- cargo check \
  --locked \
  -p wyrd-server \
  --lib \
  --timings \
  --message-format=json
```

### Test compilation

```bash
mise exec -- cargo test \
  --locked \
  -p wyrd-server \
  --lib \
  --no-run \
  --timings \
  --message-format=json
```

### Focused test execution

```bash
mise exec -- cargo nextest run \
  --locked \
  -p wyrd-server \
  --lib \
  -E 'test(=<existing-qualified-test-name>)'
```

Use the real qualified name selected and verified during S00.

### Optimized development build

```bash
mise exec -- cargo build \
  --locked \
  --config 'profile.release-fast.inherits="release"' \
  --config 'profile.release-fast.incremental=true' \
  --config 'profile.release-fast.codegen-units=64' \
  --config 'profile.release-fast.lto="off"' \
  --profile release-fast \
  -p wyrd-server \
  --bin wyrd-server \
  --timings
```

### Feature graphs

```bash
mise exec -- cargo tree \
  --locked \
  -p wyrd-testing \
  -e features \
  --prefix depth
```

Repeat for server, Python testing, TS testing, client and production graphs.

### Artifact metadata

```bash
mise exec -- cargo metadata \
  --locked \
  --format-version 1 \
  --no-deps
```

Use Cargo's reported target directory instead of assuming the repository's `target/` path.

## 10.3 Sampling procedure

For each applicable edit class:

1. Record the immutable revision, toolchain and environment.
2. Start from a verified clean source snapshot.
3. Build the selected graph once.
4. Run one discarded warm-up.
5. Apply the first controlled mutation.
6. Measure build, link and test execution separately.
7. Restore and verify source content.
8. Return the cache to the baseline source state outside the measurement.
9. Repeat for five measured samples.
10. Report all samples and median.
11. Use 20 repetitions per warm class and acceptance loop at A, B and C. Report the median and nearest-rank P95 (19th sorted value). Five samples are for intermediate decisions only.

Cold builds use genuinely fresh target directories and three repetitions per final configuration.

Record downloaded-dependency preparation separately. Network delays do not count as compilation.

Alternate baseline and candidate measurement batches on the same host when testing close results.

## 10.4 Required evidence per step

```text
changes/active/platform-console/results/build-timings/<step>/
  environment.json
  commands.json
  graph/
  timings/
  samples.json
  disk.json
  summary.md
  decision.md
```

The decision record contains:

- Relevant before-and-after medians.
- All affected package names.
- Unexpected recompilations.
- Disk change.
- Functional verification results.
- Decision to retain or revert the boundary.
- Any missed target and its actual cause.

### Acceptance policy

| Change | Minimum proof |
|---|---|
| Flag or feature repair | The unwanted compilation family disappears |
| Harness dependency removal | Server disappears from the targeted unit-test graph |
| Package extraction | Focused edit improves ≥25% or independently removes a required reverse dependency |
| Macro optimization | Measured compile improvement with equivalent behavior |
| Linker change | ≥20% complete focused-test improvement on supported affected platforms |
| Additional package beyond the planned graph | Repeated prototype evidence and no material downstream regression |
| Final architecture | Meets §1.2 workflow and disk targets |

A dependency-enabling extraction may have neutral immediate timing. Its dependent extraction must demonstrate the combined benefit before the pair is accepted.

---

# 11. Maintain runtime correctness throughout

At integration run the ingress, identity and browser selections recorded at
A plus Bifrost ingest, query, role lifecycle and recovery journeys. Re-run
affected selections after each move. Exercise permitted and denied tenant
access, credential invalidation, streaming disconnect and usage accounting.
Compare actual selected cases, assertions and feature combinations. Confirm
each probe observes a positive control. Missing fixtures, new failures or
a different cause for a known Board failure block progress. Preserve the
aggregate exit and the [handoff exceptions](../HANDOFF.md#bridge-to-task-004).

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

Build measurements prove compiler and developer-loop costs only. For every
affected path, link each added or moved wait to its governing allowance and
run focused functional checks with active probes. Follow the repository’s
[testing rules](../../../../AGENTS.md#testing). When the maintainer explicitly
requests hot-path benchmarks for this change, require a full clean
`mise run bench:l1:<engine>` with verdict VALID and comparison to the newest
same-experiment, same-host record under `benchmarks/history/` before PASS.
Smoke, `--steps` and `--allow-dirty` runs cannot supply that evidence.

---

# 12. CI and everyday developer workflow

## 12.1 New development lanes

| Task | Intended operation |
|---|---|
| `dev:check <package>` | Focused Cargo check |
| `dev:test <package> <filter>` | Focused nextest |
| `dev:lint <package>` | Focused Clippy |
| `dev:journey <target> <filter>` | Required server build and one isolated journey |
| `dev:python <filter>` | Current editable extension and focused pytest |
| `dev:typescript <filter>` | Current host addon and focused TS tests |
| `build:server` | Ordinary test-support server |
| `build:server:fast` | Optimized incremental server |
| `measure:rust:build` | Controlled compilation measurements |
| `inspect:rust:disk` | Artifact and cache report |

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
| Build performance | Controlled reference measurements |

Cache keys must include the compiler version, host, lockfile, relevant profile configuration and feature family.

Do not cache arbitrary source-specific incremental directories across unrelated CI revisions. Cache stable dependencies and toolchain artifacts. Keep complete incremental caches on persistent same-host benchmark runners where their lifecycle is controlled.

---

# 13. Platform-console integration

Follow the [handoff](../HANDOFF.md#bridge-to-task-004) as the sole schedule.
Run one Cargo graph at a time per target directory. Record measurements at
the same source boundary as the corresponding functional evidence.

Before TASK-003B, check the existing client startup journey, both Rust UI
fixtures and the server integration selectors against the merged tree. Keep
the old hosts until 003B has recorded every transfer. After its independent
PASS, preserve the generated contracts, shared fetch and Query lifecycle,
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

- [ ] Both pinned inputs are ancestors, the cold build resolves the six pinned local Git sources and A/B/C records are complete.
- [ ] TASK-001–003 behavior survives the approved 003B transfers. Independent 003B PASS and current active-suite results are attached.
- [ ] Full `mise run verify:bifrost` and release `mise run verify:bifrost:cost-contracts` pass alongside the affected SDK and CI checks.
- [ ] No ordinary Python build contaminates shared Rust compiler flags.
- [ ] No ordinary TypeScript build creates a duplicate host-target graph.
- [ ] Ordinary SDK testing does not compile benchmark machinery.
- [ ] Focused client and domain unit tests do not compile `wyrd-server`.
- [ ] All existing SDK, integration and protocol journeys remain covered.
- [ ] No compatibility crates or transitional reexports remain.
- [ ] The composition root is below 25,000 Rust lines.
- [ ] Each extracted package has an enforceable dependency direction.
- [ ] Production and default contract dependency exclusions pass.
- [ ] Code generation matches the approved post-003B contracts.
- [ ] Disk usage meets the defined mixed-development budget.
- [ ] Release and distribution behavior remains intact.
- [ ] Hot-path verification and wait audits pass.
- [ ] macOS arm64, Linux x86_64 and Linux arm64 verification passes.
- [ ] Every §1.2 budget passes and the §10.1 loop improves at least 5× on each reference host.
- [ ] Active selectors and remaining browser transfers resolve against the tested tree.

Record failures against the affected step and keep 004 on hold until
resolved. Submit the tested owner map, commands, selected counts, timing
evidence and remaining browser transfers for TASK-004 readiness review.
S26 does not itself mark TASK-004 READY.
