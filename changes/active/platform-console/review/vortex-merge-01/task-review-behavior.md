# TASK review — Vortex merge 01 — Behavior

## 1. Metadata & Immutable Identities

| Field | Value |
|---|---|
| Review | `vortex-merge-01` |
| Reviewer | `behavior-rev` |
| Role | Primary independent discovery |
| Date | 2026-12-20 |
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Candidate | `WORKING_TREE` |
| Console A `HEAD` | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming `MERGE_HEAD` | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| Unmerged paths | None |
| Discovery disposition | **FIX_REQUIRED** subject to independent validation |

Both parent identities and both cumulative diff checksums matched the assigned candidate. Rechecking the checksums at the end of discovery produced the same results.

| Subject | Bytes | SHA-256 |
|---|---:|---|
| `git diff HEAD` | 32,333,840 | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| `git diff MERGE_HEAD` | 36,885,251 | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |

All three separately supplied untracked files matched.

| Path | SHA-256 |
|---|---|
| `crates/vala/bifrost-oracle/src/oracle/live/tests.rs` | `1a8f443212a071c100bdd89801e009408420463411f240a4cd80774e04f216aa` |
| `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` | `77411d3ec8a7d3e47049e4bea8c56c507a8b8cc21794b67d86fdd4b379fcf101` |
| `crates/vala/bifrost-storage/src/tables/expiration_tests.rs` | `06fe2904d99b41107688ca4694a195b34d9ea40b6c5dde145d31f3acbcb940c4` |

### Sibling Git objects

The repository root for each fork is `/home/thorrester/Documents/GitHub/<fork>`. I verified the relevant committed objects locally using `git cat-file -e <sha>^{commit}`. The table records the committed objects referenced by the manifests, independently of the siblings’ currently checked-out branches.

| Fork | Required incoming object | Candidate object | Locked packages |
|---|---|---|---:|
| `arrow-rs` | `9924758fdc4d94e7bf12d4de99f01d623a28fcba` | `f45d930c50c2513d5a2245cea46b826230536240` | 20 |
| `datafusion` | `95ef4d64504438dd8544b81df2b266b5d9ed9825` | Same | 35 |
| `datafusion-distributed` | `7f0aa22cb7904c08c263ec1e7a146f112609db73` | Same | 1 |
| `iceberg-compaction` | `be6db90f44f0f9488c7f987815cf40ee560a4686` | Same | 1 |
| `iceberg-rust` | `9850dfd7161fb7f654ad6ef02625142775ad5189` | Same | 3 |
| `vortex` | `1f7280e2c1b0e5fd02dfb0f78c94720917d66bfa` | Same | 38 |

The 98 local Git package sources remain present. The Arrow revision differs for all 20 affected packages.

## 2. Scope & Method

### Governing material

I inspected the following authority and acceptance material.

- `changes/active/platform-console/HANDOFF.md`, particularly lines 9–41 and 66–74.
- `changes/active/platform-console/design/rust-build-cycle-plan.md`, particularly §§2.1–2.5, S00, §§10.2, 10.4 and 11.
- `changes/active/platform-console/acceptance.md` and the existing TASK-001–003 verdicts for prior selections and observations.
- `changes/active/bifrost-vortex-nextgen-olap/specs/phase1-2-bulk-orphan-cleanup.md`, including the recorded OC-3 decision.
- `AGENTS.md`, applicable nested instructions, `TESTING.md`, `agent_docs/maintainer-style.md`, `agent_docs/rust.md`, `changes/spec-driven-development.md` and `.agents/skills/wyrd-task-review/SKILL.md`.
- The authorization, recording, durability, Oracle resource and explanation sections of `architecture/wyrd-security-posture.md`, `architecture/wyrd-design.md` and `architecture/bifrost-design.md`.

The maintainer’s removal of repeated compilation timing requirements is applied throughout. Remote fork publication, S01–S26 implementation, TASK-003B implementation and unrequested benchmarks are outside this review.

### Source and evidence inspection

I used CodeGraph before source investigation, followed by read-only Git, shell and Python inspection through `mise exec`. The principal commands and comparisons were:

```bash
mise exec -- git rev-parse HEAD MERGE_HEAD
mise exec -- git rev-parse --verify '4eb345e78^{commit}'
mise exec -- git ls-files -u
mise exec -- git ls-files --others --exclude-standard
mise exec -- git diff HEAD
mise exec -- git diff MERGE_HEAD
mise exec -- git diff --cached
mise exec -- git diff --check HEAD
mise exec -- git diff -U0 HEAD -- <assigned-test-roots>
mise exec -- git diff -U0 MERGE_HEAD -- <assigned-test-roots>
mise exec -- git show <parent>:<path>
mise exec -- git grep -nE 'vala[-_]bifrost[-_]redux' -- <live-roots>
mise exec -- git hash-object crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql
mise exec -- git -C <fork> cat-file -e <revision>^{commit}
mise exec -- git -C <arrow-rs> diff --stat 9924758fdc4d f45d930c50c2
mise exec -- git -C <iceberg-compaction> show be6db90f44f0:Cargo.toml
```

I compared package names, versions and sources from all three lockfiles, counted fork references, compared frozen file sizes with the incoming parent, inspected untracked module contents and compared function inventories against parent owners.

The cumulative changes cover 1,073 files relative to A and 3,811 relative to incoming. The six assigned test roots contain 130 changed paths relative to A and 158 relative to incoming, with 72 paths common to both sets. I inspected both cumulative test diffs programmatically for removed functions, assertions, error checks, fixture changes and selector changes. I read the affected assertion and implementation bodies for the material differences identified below and the specifically assigned journeys.

This was a read-only source review. I did not execute builds, migrations, browser suites or nextest commands. Reported pass counts are implementer claims. They do not establish independent execution against the pinned subject.

### Navigation map

| Boundary | Owners and consumers inspected |
|---|---|
| Build and dependency resolution | Root manifest and lock, `workspace-hack`, `.config/nextest.toml`, `.github`, `mise.toml`, `scripts/checks/deps.sh`, Bifrost runner scripts |
| Bifrost extraction | `bifrost-storage`, `bifrost-ingest`, `bifrost-forge`, `bifrost-execution`, `bifrost-oracle`, server composition, testing harness |
| Arrow conversion | `wyrd-client/src/experiments/table.rs`, committed Arrow cast implementation |
| Publication | Bulk commit → `BifrostCatalog::publish_pinned_snapshot` → `olap_catalog::publish_snapshot` → approved SQL functions |
| Query behavior | Oracle provider planning and footer cache, profile metrics and document emission, published and distributed journeys |
| Public surfaces | `wyrd-spec`, `wyrd-client` transport and bulk requests, MCP discovery/read operations, Rust SDK journeys, TS error projection |
| Console continuity | Configured origin, scoped transport, identity, direct execution, statement capture, Board and Account selections |

Deep runtime wait, recovery and resource invariants remain separately assigned to `invariant-rev`. Detailed SQL capability, tenancy and authorization analysis remains separately assigned to `domain-rev`. The matrix below retains those acceptance obligations without treating specialist coverage as already established.

## 3. Coverage Matrix

`PASS` denotes a source or artifact property established during this review. `FAIL` denotes an observed contradiction or inadequate assertion. `UNRESOLVED` denotes missing execution evidence, pending integration checks or specialist coverage.

| Requirement | Implementation or artifact | Assertion or evidence | Result |
|---|---|---|---|
| HANDOFF Step 1, §2.4 exact incoming history | `HEAD`, `MERGE_HEAD`, Git object database | Both exact commits resolve, zero unmerged paths, both checksums match | PASS |
| §2.1 five-owner cutover | Root `Cargo.toml`, `crates/vala/bifrost-*/Cargo.toml`, `bifrost-oracle/Cargo.toml:24–38` | Five owners present. Oracle consumes the four lower owners. Retired package absent from the active graph declarations | PASS |
| §2.4 step 2 retired paths and imports | Live crates, SDKs, manifests, scripts, `.config`, `.github`, `mise.toml`, examples and active benchmark sources | No live `vala-bifrost-redux` or `vala_bifrost_redux` match in the scanned roots | PASS |
| §2.3 build conventions | `mise.toml`, nextest configuration, `scripts/run-bifrost-{tests,journeys}.sh`, TS testing addon, Hakari manifest | Grouped Rust journeys and extracted-package selections retained | PASS |
| §2.4 step 1 local source availability | Six sibling Git repositories | All required objects resolve, including both Arrow revisions | PASS |
| §2.4 steps 1 and 4 exact fork revisions | `Cargo.toml:377`, `Cargo.lock:312` and remaining Arrow entries | Candidate advances Arrow across 20 packages | FAIL — BEH-01 |
| §2.4 nested dependency fidelity | Committed `iceberg-compaction` manifest | All four nested Iceberg declarations use the required local URL and `9850dfd7161fb7f654ad6ef02625142775ad5189` | PASS |
| §2.4 step 4 preserve unrelated pins | `Cargo.lock` | Eight registry versions are absent from both parents | FAIL — BEH-02 |
| §2.4 step 4 complete deliverable | Untracked modules, index, unstaged diff | Three required modules are outside the index and 119 tracked paths have unstaged edits | FAIL — BEH-03 |
| §2.4 step 4 isolated fetch, locked build and metadata | §10.2 server command and feature graphs | No candidate-bound isolated fetch/build or resolved metadata comparison supplied | UNRESOLVED — BEH-04 |
| §2.4 step 4 ancestry | Git merge state | Both intended parents are present. No integrated commit exists for the final ancestor checks | UNRESOLVED — BEH-04 |
| §2.4 step 4 deterministic checks | Hakari, dependency checker, tenant-isolation checker, code generation, CI selection | Passes reported. Final confirmation required after dependency and source corrections | UNRESOLVED |
| §2.4 step 5 preserve focused and complete lanes | `mise.toml:462–475, 519–559, 1087–1096` | Scoped engine, SQL, server and cost-contract lanes remain. Configured-origin split retains its exact test | PASS |
| AGENTS testing gates | `mise.toml:885–914, 1019–1026` | Eleven changed oversized files received new frozen baselines | FAIL — BEH-05 |
| §2.5 unchanged migration and existing migrations | `vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql` | Exact blob `5a45bcca620575043a02c4ddbce99be3f69b94a3`. Only added migration relative to A | PASS |
| §2.5 OC-3 approval | `phase1-2-bulk-orphan-cleanup.md:94–100` | Date, source, blob, file and both function names recorded. Broader proposal remains draft | PASS |
| §2.5 automatic cleanup disabled | `bifrost-forge/src/forge/compact.rs:171,207`, `gc.rs:652` | Production default is false. Explicit true values found in tests | PASS |
| §2.5 default-disabled regression proof | `bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:1847–1858,2022–2040` | Supposed default case explicitly supplies false | FAIL — BEH-06 |
| §2.5 empty database and A upgrade | `vala-sql/tests/integration/pg_migration.rs:20–44,227–273` | Fresh test can return without a fixture. Upgrade fixture removes the new objects from a current database | UNRESOLVED — BEH-07 |
| §2.5 publication writer, conflicts, deadline and tenant isolation | `bifrost-storage/src/catalog/bifrost_catalog.rs:1064–1110`, `pg_migration.rs:389–550`, Forge orphan-cleanup cases | SQL outcomes and persisted pointers asserted. Required production-writer and pre-expiry wait observations remain incomplete | FAIL — BEH-07 |
| §11 ordinary query and explanation behavior | `oracle/exec/provider.rs:582–631,741`, `tests/bifrost/oracle/published.rs:315–409` | A’s successful plain explanation under storage stall is replaced by a mandatory timeout | FAIL — BEH-08 |
| §11 retained profile observations | `oracle/profile.rs:1464`, `oracle/profile/tests.rs:17–55`, untracked `profile/document.rs` | Exact duration conversion and retry-count assertions from A are missing | FAIL — BEH-09 |
| §11 ingest pressure and recovery | `scribe/key_flush.rs:509–570`, `scribe/lifecycle.rs:1568–1574`, `scribe/usage.rs:720–735` | Pressure case still measures actual saturation, refusal and retry. Restart fixture rebinds live state. Outbox settlement precedes explicit freeze | PASS for inspected assertion structure |
| §11 usage accounting and journey aggregate | `scribe/usage.rs:691,924,2058,2114`, `acceptance.md:231–248,291–296` | 510/513 claimed. Exact three failures and same-cause baseline correspondence absent | UNRESOLVED — BEH-10 |
| §11 physical storage and filtering | `server/rum.rs:480–557`, `oracle/distributed.rs:5647–5700`, `oracle/tracking.rs` | Vortex files and Bloom metadata inspected. Rewritten pruning permits either row-group or page exclusion. Tracking imports transferred | UNRESOLVED pending execution and invariant review |
| §11 tenant mounts and authorization | `scribe/describe.rs:1682–1718`, `server/expiration.rs`, `forge/partition_expiry.rs`, MCP and SDK denial cases | Cross-mount and same-mount negatives remain distinct. Several expected denial codes changed | UNRESOLVED pending domain review |
| §11 verification and gateway retry | `verification_runtime/isolated_capacity.rs:479–549`, `mcp/verification.rs:3810–4050`, `verification_runtime.rs:6748–6768` | Retry count changed, root attribution remains checked. MCP recovery now waits for resumed work | UNRESOLVED pending runtime review |
| §11 MCP and SDK projections | `mcp/{analytics,usage,verification}.rs`, `oracle/mcp.rs`, SDK `query_bifrost.rs`, `verifier_building_blocks.rs`, `verify_in_real_time.rs` | Read dispatch now uses `wyrd.read`. Staging capacity derives from the server floor. SDK error expectations changed | UNRESOLVED pending matching functional evidence |
| §11 ingress, identity, invalidation and disconnect | `mise.toml:1149–1206`, existing TASK-001–003 selections | No supplied merged-candidate results for the complete affected selections | UNRESOLVED — BEH-11 |
| §11 warm reads, positive controls and statement budgets | `pg_verification_routes.rs:1890–1956`, `pg_principal_roles.rs:3563–3647`, `acceptance.md:54–74` | Correct cold and warm probes exist. Supplied server selector excludes both required modules | UNRESOLVED — BEH-11 |
| §11 browser continuity | `HANDOFF.md:66–74`, Board and Account suites | Claimed totals match prior totals. Same causes, actual names and aggregate exit remain unverified | UNRESOLVED — BEH-11 |
| §11 wait audit | Oracle provider, Scribe, gateway, verification and recording owners | Planning footer access identified below. Complete source-based inventory and allowance matching pending specialist review | UNRESOLVED |
| AGENTS Rust documentation | `oracle/profile/document.rs`, `oracle/plan_and_helpers.rs`, Scribe construction | Missing mandatory documentation on changed Rust items | FAIL — BEH-12 |

## 4. Proposed Findings

### BEH-01 — INCORRECT — Arrow revision differs from the explicitly approved integration pin

**Requirement.** HANDOFF Step 1, `rust-build-cycle-plan.md:265–285,294–300`. Keep the six specified local Git revisions and match the resolved metadata and lock to them.

**Location.** `Cargo.toml:377` and subsequent Arrow declarations, `Cargo.lock:312` and the other 19 Arrow source entries, `crates/shared/wyrd-client/src/experiments/table.rs:11,212–240`.

**Starting conditions and trigger.** Resolve the integrated workspace using the candidate manifest.

**Expected behavior.** Every Arrow package resolves from the approved local repository at `9924758fdc4d94e7bf12d4de99f01d623a28fcba`, while the existing console experiment-table conversion behavior remains intact.

**Actual behavior.** The candidate uses `f45d930c50c2513d5a2245cea46b826230536240` throughout the Arrow family.

There is a genuine conflict. Console A already depended on the newer Arrow implementation. The committed sibling diff contains one additional commit:

```text
f45d930 Port Arrow C++ 24.0.0 safe cast policy onto Arrow 60.2.0
16 files changed, 6535 insertions(+), 139 deletions(-)
```

The candidate retains this call:

```rust
cast_with_conversion_options(column, field.data_type(), &ConversionOptions::SAFE)
```

The required incoming Arrow object lacks the `ConversionOptions` declaration. The newer object contains it at `arrow-cast/src/cast/mod.rs:648`.

**Consequence.** The candidate fails the exact pin requirement. Blindly restoring the incoming revision would also break the current client source. Replacing SAFE conversion with an ordinary permissive cast would risk silently altering experiment values.

**Smallest testable correction.** Resolve the conflict explicitly with the maintainer. Preserve the approved six revisions and the existing safe conversion contract if feasible. Otherwise obtain a bounded amendment approving the specific Arrow object before accepting it. Recheck `a_cast_follows_the_arrow_cpp_safe_cast`, the affected experiment upload journeys, every Arrow source in Cargo metadata and the lock, and the isolated build. Do not silently substitute a weaker conversion policy.

### BEH-02 — INCORRECT — Lock resolution changes unrelated registry pins

**Requirement.** `rust-build-cycle-plan.md:294–300` requires preserving unrelated pins.

**Location.** `Cargo.lock:304,5585,6216,7255,7664,9233,13865,13871`.

**Starting conditions and trigger.** Merge the incoming engine dependency graph with console A’s existing application dependencies.

**Expected behavior.** Retain existing unrelated package revisions unless a changed dependency constraint actually requires different resolution.

**Actual behavior.** Eight registry package versions in the candidate occur in neither parent.

| Package | Console A | Incoming when present | Candidate |
|---|---|---|---|
| `arrayvec` | `0.7.8` | `0.7.8` | `0.7.9` |
| `kurbo` | `0.13.1` | — | `0.13.2` |
| `moxcms` | `0.8.1` | — | `0.8.2` |
| `pic-scale` | `0.7.15` | — | `0.7.17` |
| `pxfm` | `0.1.30` | — | `0.2.2` |
| `smallvec` | `1.15.2` | `1.15.2` | `1.16.7` |
| `zune-core` | `0.5.4` | — | `0.5.5` |
| `zune-jpeg` | `0.5.15` | — | `0.5.17` |

The graph comparison identifies existing consumers including `hayro`, `hayro-interpret`, `hayro-syntax`, `image` and `tiff`. Both parents already agreed on the older `arrayvec` and `smallvec` versions.

**Consequence.** The integration changes dependencies beyond the reviewed inputs and confounds attribution of subsequent build and behavioral differences.

**Smallest testable correction.** Restore the parent versions through Cargo resolution. For any version that cannot be retained, demonstrate the exact incompatible requirement and resolve only that dependency closure. Regenerate Hakari as needed and compare the resulting package/version/source inventory against both parents.

### BEH-03 — MISSING — Required extracted modules and conflict resolutions are outside the merge index

**Requirement.** HANDOFF Step 1 and §2.4 steps 2 and 4 require a reproducible integrated source tree containing both parents’ resolved behavior.

**Location.**

- `crates/vala/bifrost-oracle/src/oracle/live.rs:1349`
- `crates/vala/bifrost-oracle/src/oracle/profile.rs:876`
- `crates/vala/bifrost-storage/src/tables/mod.rs:1418`
- The three untracked files recorded in §1.

**Starting conditions and trigger.** Materialize the candidate from the merge index, or stage tracked edits without adding the three new files.

**Expected behavior.** The delivered source includes every module referenced by the resolved owners, including production profile recording and both extracted test modules.

**Actual behavior.** The working tree declares:

```rust
mod tests;
mod document;
mod expiration_tests;
```

Their files are untracked. `git ls-files --stage` does not contain the new files. The working tree also contains 119 tracked paths with unstaged changes.

The untracked contents are legitimate parts of the integration:

- `live/tests.rs` contains 1,252 lines and carries forward incoming live-route tests plus A’s `later_routes_open_under_the_current_threshold`.
- `profile/document.rs` contains 790 lines of requested-profile implementation and tests.
- `expiration_tests.rs` contains 274 lines including the built-in layout ledger and expiration resolution coverage.

The live and expiration moves did not reveal a missing corresponding parent function in the inspected inventories. A separate profile assertion loss is recorded in BEH-09.

**Consequence.** The existing index cannot reproduce the reviewed candidate. Adding tracked changes alone leaves missing module sources, including a production module required by ordinary compilation.

**Smallest testable correction.** Include all three files and all intended resolutions in the eventual integrated index. Materialize that exact candidate for isolated verification and compare its source inventory against the tested tree. Preserve the existing review-before-commit instruction.

### BEH-04 — EVIDENCE_GAP — Isolated resolution, server build, graph and ancestry proof are outstanding

**Requirement.** `rust-build-cycle-plan.md:294–300,1796–1805,1857–1868`, HANDOFF Step 1.

**Location.** `Cargo.toml:377`, `Cargo.lock:312`, `crates/shared/workspace-hack/Cargo.toml`, `changes/active/platform-console/results/build-timings/`.

**Starting conditions and trigger.** A checkout containing the complete intended integration starts with a fresh target and access to the six local Git repositories.

**Expected behavior.** The locked fetch succeeds, the production server builds, resolved Git metadata agrees with the approved revisions, and the integrated revision retains both parents.

**Actual behavior.** The local object checks and lock inspection establish object availability. No isolated fetch/build output, resolved Cargo metadata comparison, candidate feature-graph evidence or integrated revision ancestry result was supplied.

The required production build is specifically:

```bash
mise exec -- cargo fetch --locked

mise exec -- cargo build \
  --locked \
  -p wyrd-server \
  --bin wyrd-server \
  --timings \
  --message-format=json
```

The reported Clippy and integration builds do not establish that an isolated production checkout resolves and builds without existing artifacts.

**Consequence.** Missing tracked modules, stale local resolution and feature differences can escape the existing verification record. Final ancestry remains an explicit integration obligation.

**Smallest testable correction.** After resolving BEH-01–03, run the isolated locked fetch and production build with the approved local sources. Record resolved Git URLs and full revisions, the deterministic graph checks, and the source identity used. Check both parents with `git merge-base --is-ancestor` against the resulting integrated revision at the authorized commit boundary. No repeated compilation timing samples are required.

### BEH-05 — VIOLATION — The file-size gate was changed to accept eleven modified frozen files

**Requirement.** AGENTS testing rules prohibit circumventing a gate. `rust-build-cycle-plan.md:301–304` requires preserving the incoming verification lanes. The gate defines its own immutable baseline at `mise.toml:885–898`.

**Location.** `mise.toml:901–914,1019–1026`.

**Starting conditions and trigger.** Apply the candidate’s changes to already oversized Bifrost owners and run `lint:bifrost:file-lines`.

**Expected behavior.** An entry remains exempt only while its original path, line count and SHA-256 remain identical. A modified oversized owner must be brought within the ceiling and removed from the exception list.

**Actual behavior.** The candidate changes the baseline to the new source contents.

| Frozen owner | Incoming lines | Candidate lines |
|---|---:|---:|
| `forge/worker.rs` | 9,547 | 9,668 |
| `scribe/execution_lanes.rs` | 5,456 | 5,561 |
| `scribe/memtable.rs` | 5,865 | 5,984 |
| `scribe/mod.rs` | 2,943 | 3,021 |
| `scribe/parquet_writer.rs` | 4,321 | 4,333 |
| `scribe/persistence.rs` | 3,861 | 3,944 |
| `scribe/replay.rs` | 2,903 | 2,788 |
| `scribe/shards.rs` | 13,527 | 13,597 |
| `scribe/staging_runtime.rs` | 3,072 | 3,087 |
| `scribe/wal.rs` | 6,328 | 6,327 |
| `gate/mod.rs` | 3,379 | 3,432 |

For example, the incoming `scribe/mod.rs` entry is:

```text
2943 955fb581ab6272801a096b71688b0c37d0509f6f808d094e44336485c992d513
```

The candidate replaces it with:

```text
3021 e1b131dd377556ae3312f22d77282fdb17454c19c3f7f10894b53451203a98f9
```

The unchanged gate implementation still describes the required response as:

```text
grandfathered file changed; bring it within %d lines and delete its entry
```

**Consequence.** The reported lint pass does not exercise the original acceptance boundary. Even files whose sizes decreased remain changed and above the ceiling.

**Smallest testable correction.** Preserve the original frozen entries for genuinely unchanged files. For changed files, retain the required behavior in the owning modules within the 2,500-line ceiling and remove their obsolete entries. If the maintainer intends a different merge-specific governance decision, obtain that decision explicitly before changing the baseline. Rerun the original gate and scoped Bifrost checks.

### BEH-06 — EVIDENCE_GAP — The default-disabled cleanup test explicitly supplies the expected default

**Requirement.** HANDOFF lines 26–32, §2.5 lines 316–322 and OC-3 lines 94–100 require automatic bulk orphan cleanup to remain disabled. AGENTS requires falsifiable assertions.

**Location.** `crates/vala/bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:1847–1858,2018–2040`, `crates/vala/bifrost-forge/src/forge/compact.rs:207`, `gc.rs:652`.

**Starting conditions and trigger.** A production-configured Forge worker runs its normal scheduled maintenance pass against an aged, unreferenced bulk object.

**Expected behavior.** The ordinary default configuration preserves that object. A deliberately enabled test configuration can exercise cleanup separately.

**Actual behavior.** Production currently initializes the flag to false, but the test labelled `r4_bulk_default_disabled` overrides it:

```rust
for (name, enable_bulk_orphan_gc) in [
    ("r4_bulk_default_disabled", false),
    ("r4_bulk_opt_in_enabled", true),
] {
```

```rust
promoted.fixture.config = bifrost_oracle::forge::ForgeConfig {
    snapshot_retention: std::time::Duration::ZERO,
    enable_bulk_orphan_gc,
    ..bifrost_oracle::forge::ForgeConfig::default()
};
```

Changing the production default to true would leave both test variants passing.

**Consequence.** The acceptance test misses precisely the accidental activation prohibited by the maintainer’s approval.

**Smallest testable correction.** Construct the disabled case from the production default without overriding `enable_bulk_orphan_gc`. Set the flag explicitly only in the opt-in case. Preserve the real worker pass, aged Forge-object reclamation, aged bulk preservation, young-object protection and referenced-object protection. Demonstrate that enabling the production default breaks the disabled case.

### BEH-07 — EVIDENCE_GAP — Snapshot publication proof does not close every required deployment and writer condition

**Requirement.** `rust-build-cycle-plan.md:330–340`, OC-3 and AGENTS falsifiable journey proof.

**Location.**

- `crates/vala/vala-sql/tests/integration/pg_migration.rs:20–44,227–273,389–550`
- `crates/vala/bifrost-oracle/src/bulk/commit.rs:253–268`
- `crates/vala/bifrost-storage/src/catalog/bifrost_catalog.rs:1064–1110`
- `crates/vala/bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:2721–2822`

**Starting conditions and trigger.** Install on an empty database and upgrade a database already migrated at console A. Publish a snapshot against a valid pointer, conflicting version, conflicting pointer and a maintenance lock held across the original publication deadline.

**Expected behavior.** Repository migrations execute on both starting states. The real catalog writer supplies the pinned version, expected pointer and original deadline. A publication known to have entered the wait before expiry rejects after expiry. Persisted pointers identify the exact effect on both tenants.

**Actual behavior.**

1. The pre-existing fresh migration case has a missing-fixture branch with `return` at line 22. A passing count alone cannot establish that its database work ran.
2. The new upgrade case starts from `PgFixture::start()`, drops both functions and deletes the new migration ledger row. This is useful targeted upgrade coverage. No separate evidence establishes the required empty install or the exact A-migrated starting database.
3. The new case invokes `publish_snapshot` directly. It does not exercise the production writer’s transfer of `pinned_table_version`, `expected_location` and `publication_deadline` together through `publish_pinned_snapshot`.
4. Its expiry variant obtains a 150 ms deadline, spawns the writer and sleeps 300 ms. It never observes that this writer entered the lock wait before the deadline.
5. The incoming Forge case improves the evidence by observing an ungranted lock via `pg_locks` and checking PostgreSQL time after it expires. It also calls the SQL binding directly and does not establish that the observed wait began while the deadline was still valid.

The new case does retain useful exact assertions for `Published`, stale-version `Conflict`, stale-pointer `Conflict`, `Expired`, and both tenants’ persisted pointers after the operations.

**Consequence.** The supplied cases can pass with a writer that drops or replaces the caller’s deadline, or with a delayed test task that starts its attempted publication after expiry. A skipped fresh fixture can also contribute a green result.

**Smallest testable correction.** Supply successful repository-migrator evidence for a genuinely empty database and the A upgrade state. Reuse the existing real catalog writer and lock-observation machinery to establish a blocked publication while PostgreSQL still considers its deadline valid, then observe expiry before releasing maintenance. Verify the pointer before and after the operation for both tenants. Keep the existing direct SQL conflict coverage. No migration amendment is needed.

### BEH-08 — REGRESSION — Plain EXPLAIN storage-stall acceptance was reversed

**Requirement.** `rust-build-cycle-plan.md:1944–1960` requires comparing actual assertions, preserving behavior and introducing zero additional runtime waits. AGENTS prohibits weakening tests. `architecture/bifrost-design.md:1945–1954` distinguishes plain explanation from executed analysis.

**Location.**

- `crates/wyrd/wyrd-testing/tests/bifrost/oracle/published.rs:315–409`
- `crates/vala/bifrost-oracle/src/oracle/exec/provider.rs:582–631,741`
- Console A `crates/wyrd/wyrd-testing/tests/bifrost/oracle/published.rs:389–405`

**Starting conditions and trigger.** A tenant has an Iceberg-published table, the metadata cache is cold and the fixture stalls object reads. Submit plain `EXPLAIN SELECT id FROM …`.

**Expected behavior.** Console A explicitly requires plain explanation to settle successfully while storage is stalled. Executing SELECT and EXPLAIN ANALYZE retain their timeout and cancellation requirements.

**Actual behavior.** The candidate deletes A’s special branch:

```rust
if explain == "EXPLAIN " {
    let outcome = tokio::time::timeout(Duration::from_secs(60), query)
        .await
        .map_err(|_| format!("{sql} waited on a stalled storage read"))??;
    outcome.map_err(|error| format!("{sql} with storage stalled failed: {error}"))?;
    stall.release();
    continue;
}
```

The retained test documentation still requires a plain explanation to settle while storage reads are stalled. The implementation instead runs all three statement forms through `stall.wait_until_reached()` and accepts only `WYRD_VALA_504_QUERY_TIMEOUT`.

The provider’s planning path awaits `self.cache_footers(...)`. A cold cache invokes `open_cached_vortex_file`. Console A also contained a planning footer-cache path, so this evidence establishes a reversed acceptance assertion. It does not independently establish when the production wait first appeared.

**Consequence.** The revised journey now fails if the console’s previous successful explanation behavior is restored. It no longer protects that behavior and cannot demonstrate the required wait-preservation claim.

**Smallest testable correction.** Reconcile both parent expectations explicitly against the governing Oracle contract and measured A behavior. Restore successful plain explanation under the stalled-read condition where A’s promise applies, preserving real SELECT and ANALYZE timeout/cancellation checks. If the incoming planning mechanism requires changing that promise, obtain the required decision before changing the acceptance assertion. Include the cold-footer wait in the integrated wait audit.

### BEH-09 — REGRESSION — Oracle profile migration loses exact metric assertions

**Requirement.** §2.4 step 2 and §11 require porting console deltas and comparing assertions. AGENTS prohibits deleted or weakened tests.

**Location.**

- Console A `crates/vala/vala-bifrost-redux/src/oracle/profile.rs:780–811`
- `crates/vala/bifrost-oracle/src/oracle/profile/tests.rs:17–55`
- `crates/vala/bifrost-oracle/src/oracle/profile.rs:1464`
- `crates/vala/bifrost-oracle/src/oracle/profile/document.rs:607–790`

**Starting conditions and trigger.** An Oracle profile records a five-microsecond cut read, one selection retry and an executed empty filter.

**Expected behavior.** Folding the root emits `Oracle.cut_read` as exactly 5,000 nanoseconds, `Oracle.selection_retries` as exactly one and zero filter output rows.

**Actual behavior.** Console A supplied deterministic values and checked:

```rust
assert_eq!(
    events.get("Oracle.cut_read"),
    Some(&ProfileValue::Nanoseconds(5_000))
);
assert_eq!(
    events.get("Oracle.selection_retries"),
    Some(&ProfileValue::Count(1))
);
```

The incoming test retained by the candidate instead uses an elapsed timer and checks:

```rust
matches!(
    events.get("Oracle.cut_read"),
    Some(ProfileValue::Nanoseconds(_))
)
```

The zero-row and elapsed-compute checks survive. The requested-profile document tests also survive in the untracked module. The search for `Oracle.selection_retries` in the candidate crate found the production emission at `profile.rs:1464` and no corresponding assertion.

**Consequence.** A broken duration conversion or missing retry metric can pass the candidate suite.

**Smallest testable correction.** Extend the existing enabled-profile folding test with the deterministic duration and retry assertions from A. Retain the incoming executed-operator checks. Exercise the actual folding and event-emission owner once.

### BEH-10 — EVIDENCE_GAP — The required Rust Bifrost acceptance result and usage failure correspondence are incomplete

**Requirement.** `rust-build-cycle-plan.md:301–304,1944–1950`, HANDOFF Step 1 and the applicable usage selections in `acceptance.md:231–248,291–296`.

**Location.**

- `mise.toml:462–469,1087–1096`
- `scripts/run-bifrost-tests.sh`
- `scripts/run-bifrost-journeys.sh:1–18`
- `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs:691–735,924–1036,2058–2179`

**Starting conditions and trigger.** Run the integrated Rust Bifrost acceptance scope with its repository PostgreSQL lifecycle, selected Rust surfaces and unchanged failure propagation.

**Expected behavior.** The specified aggregate runs, or equivalent evidence establishes every selected case, feature combination, prerequisite and aggregate exit. Each remaining failure has a documented correspondence to the accepted starting behavior.

**Actual behavior.** The supplied results report individual component passes, 23/23 fast cost cases and 510/513 Bifrost journeys. They do not identify the three failing cases, provide their assertion failures or establish their baseline causes.

`git show 8b9714377` confirms that the following console cases were introduced in that historical change:

```text
console_ambiguous_publication
console_capacity_is_not_history
console_storage_lifetime
```

That proves introduction history. It does not prove those are the three current failures or that their causes match the recorded baseline.

The candidate also changes `ambiguous_publication` by settling the outbox before freezing the writable state. The broader usage proof therefore cannot be carried forward solely from the original introduction commit.

The Rust runner propagates failed lanes. HANDOFF explicitly permits two Board cases with unchanged causes. It does not independently establish an exception for three unnamed usage failures.

**Consequence.** The current evidence cannot distinguish an expected forward-looking RED from a merge regression in accounting, capacity, publication or recovery. The reported results do not establish a successful required aggregate.

**Smallest testable correction.** Run `mise run verify:bifrost:rust` on the corrected candidate and preserve its complete result, including selected tests, features, prerequisites and exit. Identify every failing case and compare its failing assertion and cause against A. Resolve regressions. Carry forward an expected RED only when its governing acceptance record and actual baseline evidence support that treatment. Preserve the covered fast cost-contract cases and rerun them after dependency corrections.

### BEH-11 — EVIDENCE_GAP — Required console, ingress, identity, warm-read and browser regression evidence is missing

**Requirement.** `rust-build-cycle-plan.md:1944–1995`, HANDOFF lines 20, 38–41 and 66–74, TASK-001–003 accepted selections and `acceptance.md:54–74`.

**Location.**

- `mise.toml:554–559,1149–1206,1211–1221`
- `crates/wyrd/wyrd-server/tests/integration/pg_verification_routes.rs:1890–1956`
- `crates/wyrd/wyrd-server/tests/integration/pg_principal_roles.rs:3548–3647`
- `changes/active/platform-console/review/task-001-03/verdict.md:112–113,212–258`
- `changes/active/platform-console/acceptance.md:54–74,140–168`

**Starting conditions and trigger.** Exercise the integrated server with the same real ingress, credentials, identity providers, browser sessions and warm-cache conditions used by the passed console tasks.

**Expected behavior.** Preserve permitted and denied tenant access, credential invalidation, SDK ingress, streaming disconnect, request accounting and scoped fixed-cost reads. The direct and Oracle warm probes must count their real cold controls and observe zero prohibited warm work. Browser acceptance must identify the two historical failures and preserve the full nonzero exit.

**Actual behavior.** The reported 159 server tests use a selector whose modules are:

```text
pg_bifrost_bulk_load_journeys
pg_experiment_tracking
pg_grpc_ingest_smoke
pg_grpc_smoke
pg_merge_http_protected
pg_router_smoke
pg_verification_runtime
```

That selector does not include `pg_principal_roles`, `pg_verification_routes`, `pg_browser_sessions`, the complete identity journeys or the Caddy ingress lane.

The existing direct test has a real cold target control and explicitly checks:

```rust
assert!(
    execution.is_empty(),
    "warm direct execution issues no PostgreSQL statement: {execution:?}"
);
```

The scoped Oracle test similarly checks one actual submission, separately observes authentication and rejects additional warm routing or catalog work. Neither is established by the supplied Bifrost server count.

The Board and Account totals match HANDOFF numerically. No supplied run output establishes the two exact failure names, unchanged failure causes, fixture availability, teardown and aggregate exit.

**Consequence.** The integration could regress a previously accepted console path or introduce a warm SQL read while every reported Bifrost server case still passes. Equal browser totals can also conceal a different failing case.

**Smallest testable correction.** Reproduce the affected TASK-001–003 selections against the corrected candidate, including the existing ingress and identity journeys, credential invalidation and disconnect cases, direct and Oracle cold/warm controls, and applicable statement-budget and EXPLAIN cases. Record actual selectors, feature combinations, result identities and exits. Preserve both existing browser suites and compare the two known failures by name and cause. Supply the §11 wait inventory covering all affected paths with their governing allowances.

### BEH-12 — VIOLATION — Changed Rust items lack required rustdoc

**Requirement.** AGENTS Code rules and `agent_docs/rust.md:233–242` require documentation for every new or materially modified item, including private helpers, with `# Errors` for fallible operations.

**Location.**

- `crates/vala/bifrost-oracle/src/oracle/profile/document.rs:299,308,364,391,397,405,482,492,531`
- `crates/vala/bifrost-oracle/src/oracle/plan_and_helpers.rs:1197–1204`
- `crates/vala/bifrost-ingest/src/scribe/mod.rs:1216–1222`

**Starting conditions and trigger.** Review the integrated profile-document owner, service-scoped query restriction and Scribe construction helpers as new or changed Rust items.

**Expected behavior.** The owner explains the behavior and relevant invariants of the affected helpers, and documents fallible outcomes.

**Actual behavior.** The newly separated profile document contains undocumented private items including:

```rust
fn of(root: &dyn ExecutionPlan, remote_metrics_missing: bool) -> Self
fn visit(
fn coverage(&self, outcome: QueryTerminalOutcome) -> QueryProfileCoverage
fn subtree_size(plan: &dyn ExecutionPlan) -> u32
fn bounded(text: &str) -> String
fn node_metrics(
```

`restrict_service_population` returns `Result<LogicalPlan, BifrostError>` without the required `# Errors` section. The Scribe construction helper also has two merged documentation fragments:

```text
embedded factories. It creates persistence before the fixed shard
Attaches memory workloads and encoder retention to `pools`, and
```

**Consequence.** The candidate does not meet the repository’s explicit merge documentation requirement. The affected code owns profile completeness, bounded output, population restriction and server construction behavior.

**Smallest testable correction.** Complete the mandatory documentation on the changed items, including the failure contract for population restriction and the actual responsibility of the Scribe helper. Review the remaining changed items for the same requirement and rerun formatting and scoped lint checks.

## 5. Non-blocking Verification Limits / Observations

### Configured-origin selection

The split at `mise.toml:557–559` preserves the original broad selection except for the exact configured-origin case, then immediately selects that case separately with `WYRD_PUBLIC_URL=https://console.example.test:8443`.

`pg_router_smoke.rs:3010–3015` reads the environment variable and rejects the localhost default. The second invocation supplies a real prerequisite. I found no dropped configured-origin assertion or selector exclusion that independently warrants a finding.

### Assertion transfers that retain useful controls

- `scribe/key_flush.rs` changes the fixture row count from 5,000 to 4,000 but still measures the full memory budget, checks that the individual key remains below its target, requires retryable refusal and verifies recovery. The changed fixture number alone does not weaken the pressure proof.
- `scribe/lifecycle.rs` rebinds the verification fixture to the restarted server. `wyrd-testing/src/verification.rs:174–177` identifies the live state, pool and outbox being rebound.
- `server/rum.rs` replaces Parquet inspection with decoded Vortex runs and footer Bloom metadata. It retains the minimum physical-file and distinct-hour checks. Selecting `event_id` for the unfiltered baseline requires actual column data instead of permitting a metadata-only count.
- `forge/partition_expiry.rs`, `server/expiration.rs` and `scribe/describe.rs` use the relevant tenant mounts. The latter two preserve distinct foreign-mount and own-mount negative observations.
- `oracle/tracking.rs` carries the existing journey through an owner import change. `server/owner_inspection.rs` preserves A’s behavior while supplying the incoming query request’s new fields.
- `verify_in_real_time.rs` derives its staging fixture from the server’s minimum outbox capacity. The actual refusal assertions remain.
- `mcp/analytics.rs`, `mcp/usage.rs` and `oracle/mcp.rs` use the discoverable `wyrd.read` path. Read discovery and actual dispatch are both exercised.

### Remaining review limits

- The reduced gateway call count in `isolated_capacity.rs:538–549`, the widened denial reason in `verification_runtime.rs:6761–6765`, and the changed SDK denial codes require reconciliation with the runtime and domain reviewers’ source findings. I have not independently established that those adjustments constitute unsupported behavior.
- The distributed rewritten-filter case at `distributed.rs:5665–5673` accepts page-level pruning as an alternative to disjoint row-group pruning. That alternative is present in the incoming parent. The exact mechanism and required pruning evidence remain part of the invariant review.
- I found no newly introduced `#[allow]` or `#[ignore]` in the inspected unstaged resolution diff. Existing ignored integration journeys require their configured `--run-ignored=all` selections.
- A complete item-by-item audit of all imported Rust source and every runtime assertion was not established by this read-only discovery pass. The source comparisons and focused traces above should not be interpreted as independent execution of the reported suites.
- The integrated merge commit does not yet exist. Its absence is expected at this review boundary. BEH-04 preserves the explicit ancestry check for the authorized integration step.
- No remote publication, repeated timing experiment or benchmark is requested by this report.

**Primary discovery conclusion:** The candidate is not ready for acceptance on the supplied evidence. The exact dependency conflict, unrelated lock churn, frozen-gate changes, incomplete deliverable, lost assertions and outstanding deterministic verification require independent validation and closure.
