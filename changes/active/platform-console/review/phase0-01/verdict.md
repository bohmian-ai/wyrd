# PHASE0-01

**Verdict: FAIL — FIX_REQUIRED**

Phase 0 has made substantial progress, but the frozen candidate does not satisfy all six steps. Independent discovery and validation confirmed implementation defects in SDK installation, scheduled CI, fixture ownership, disk cleanup and orchestration, together with incomplete build-graph evidence.

The maintainer-approved timing, benchmark and cold-reconstruction exclusions were honored.

## 1. Candidate identity

Independently verified at both review boundaries.

| Property | Verified value | Start | End |
|---|---|---|---|
| Branch | `spike/platform-console` | MATCH | MATCH |
| HEAD | `41608b63edce3d16e15c2d9af1854b997f6e233a` | MATCH | MATCH |
| Diff SHA-256 | `51c7f28b99a012410011757a0aedcbd283b1918936aa012b3e70541bd6e8a0b3` | MATCH | MATCH |
| Untracked SHA-256 | `c0e27b5f61d0cb9795c9654c27a2c9ddd1d9ffb39eaf1715234312c1387656b0` | MATCH | MATCH |
| Untracked inventory | Exactly eight files, all supplied paths | MATCH | MATCH |

The candidate remained immutable throughout review. The supplied verification log independently establishes HEAD and the tracked diff at both boundaries, but omits the untracked checksum.

## 2. Acceptance matrix

| Requirement | Assessment | Independent assessment |
|---|---|---|
| S01 — Python compiler flags | **FAIL** | Correct SDK-local linker configuration and isolated wheel checks. External target installation, editable metadata and verification gaps remain. |
| S02 — TypeScript host builds | **FAIL** | Host builds and all three platform mappings are correct. Standalone NAPI generation has broken target-directory handling. |
| S03 — Benchmark isolation | **FAIL** | Explicit feature separation and required-feature targets are implemented. Scheduled CI lacks SPA preparation, fixture helpers are duplicated and ordinary-feature execution proof is incomplete. |
| S04 — Profiles and linker | **PASS** | Development profile settings match the plan. Shipping profiles, platform defaults and existing Linux arm64 LLD provisioning are preserved. |
| S05 — Predictable resolution | **FAIL** | Focused warm-up families and linting exist. Hakari and dependency checks passed. Mandatory heavyweight fingerprint attribution is missing. |
| S06 — Orchestration and disk | **FAIL** | Cleanup can delete unrelated artifacts and fails open when process inspection fails. Bifrost preparation still occurs after PostgreSQL provisioning. |
| 003B readiness preservation | **PASS** | Structural preservation confirmed. Existing browser fixtures, server ownership, selectors and assertion-transfer obligations remain intact. |

## 3. Validated findings

### FIND-PHASE0-01-01 · High · INCORRECT — Unsafe stale-target deletion

**Location:** `scripts/rust-disk.py:16,154–155,185–191,209`

The generic triple regex classifies unrelated hyphenated directories as obsolete Cargo targets. For example, `target/bifrost-ingest-capacity` contains documented measurement reports and matches the deletion predicate. Valid nonhost target directories also match.

Conversely, cleanup misses the actual randomized `napi-check.XXXXXX` directories.

**Remediation:** Restrict deletion to identified obsolete host targets and explicitly owned temporary directories. Verify unrelated reports, nonhost targets and `debug` survive both cleanup operations.

### FIND-PHASE0-01-02 · High · VIOLATION — Cleanup fails open

**Location:** `scripts/rust-disk.py:72–77,168–170`

When process inspection fails, `_cargo_is_active()` returns `False`, allowing destructive cleanup without establishing that Cargo is idle.

**Remediation:** Refuse cleanup when process inspection is unavailable or unsuccessful. Verify both active-build and inspection-failure refusal paths.

### FIND-PHASE0-01-03 · High · REGRESSION — Scheduled benchmark journeys cannot start cleanly

**Locations**

- `.github/workflows/performance.yml:46–58`
- `mise.toml:857–867`
- `crates/wyrd/wyrd-server/build.rs:81–87,574–586`

The new scheduled job requires `WYRD_REQUIRE_SPA=1` without preparing the SPA. A fresh checkout lacks `dist-spa/index.html`, and the server build script explicitly rejects that condition.

The successful inner invocation at log lines 926–951 ran after earlier SDK and server preparation.

**Remediation:** Reuse `ui:build:spa` as a prerequisite of the outer benchmark-journey task. Verify the scheduled entry point with the SPA initially absent.

### FIND-PHASE0-01-04 · High · INCORRECT — NAPI temporary target handling

**Location:** `mise.toml:2184–2191`

`ts:napi:check` requires an existing target parent despite depending only on `ts:install`. With an absolute `CARGO_TARGET_DIR`, the generation command incorrectly prepends the repository path. The cleanup trap then removes a different directory.

**Remediation:** Resolve one absolute temporary directory and use it consistently for generation and cleanup. Verify standalone execution and cleanup following both success and failure.

### FIND-PHASE0-01-05 · High · REGRESSION — Python installation fails with external targets

**Location:** `sdks/wyrd-sdk-python/scripts/install_dev_extension.py:171–181`

The installer accepts an external Cargo target directory but subsequently calls `built.relative_to(REPO_ROOT)`. That raises `ValueError` after the extension and metadata have already been installed.

**Remediation:** Report the actual path without requiring repository containment. Verify successful installation with a configured external shared target.

### FIND-PHASE0-01-06 · Medium · MISSING — Editable package metadata and entry-point proof

**Locations**

- `sdks/wyrd-sdk-python/scripts/install_dev_extension.py:89–106`
- `sdks/wyrd-sdk-python/pyproject.toml:9–12`
- `phase0-verification.log:354–369`

The handcrafted metadata omits the declared author, license and readme content, and identifies the native distribution as `py3-none-any`.

The recorded CLI tests exercise the Python function in-process. They leave the installed executable and integration imports unverified.

**Remediation:** Preserve the declared distribution metadata and accurate native compatibility information. Verify installed metadata, the actual `.venv/bin/wyrd` entry point and a focused integration import.

### FIND-PHASE0-01-07 · Medium · DRIFT — Duplicate journey fixture ownership

**Locations** relative to `crates/wyrd/wyrd-testing/tests/`

| New duplicate | Existing owner |
|---|---|
| `bifrost/scribe_bench/main.rs:24–75,88–164` | `bifrost/scribe/support.rs:180,203,448`, `recovery.rs:22,51`, `telemetry.rs:869,886` |
| `gateway_bench/main.rs:32–63` | `gateway/resilience.rs:74,1082` |

The split duplicates substantive service bootstrap, SDK construction, Variant ingestion, publication observations and Gateway deployment helpers. Moving the main harness successfully consolidated part of the ownership, but these independent implementations remain.

**Remediation:** Share the existing test-support implementations across ordinary and benchmark targets. Keep benchmark controls and assertions behind the explicit feature.

### FIND-PHASE0-01-08 · Medium · MISSING — Preparation ordering

**Locations**

- `mise.toml:499–510,546–549`
- `scripts/run-bifrost-tests.sh:21–78`
- `rust-build-cycle-plan.md:776–806`

The standalone Bifrost workflows start PostgreSQL and migrate before building their Rust and SDK prerequisites. S06 explicitly requires the opposite order.

**Remediation:** Move shared artifact preparation ahead of the PostgreSQL lifecycle. Preserve Rust-only selection, grouped execution and isolated databases. Extend the prerequisite harness to demonstrate that failed preparation never starts PostgreSQL.

### FIND-PHASE0-01-09 · High · EVIDENCE_GAP — Phase 0 graph exit remains unproven

**Authority:** `rust-build-cycle-plan.md:770,839–843` and `HANDOFF.md:21`.

**Evidence:** `phase0-verification.log:1–33,74–89,283–288,315–341,439–443,910–917,940–957`.

| Required observation | Evidence limitation |
|---|---|
| One ordinary server variant | The log records 21 cached server hashes and another server compilation during Python testing. Executable mtime cannot establish library variant identity. |
| Every remaining heavyweight duplicate explained | The disk report provides aggregate counts without feature, target, profile or compilation-mode attribution. |
| Ordinary dependency and compiler-flag exclusions | `GRAPH_INVARIANTS_OK` and the `dynamic_lookup` heading omit the underlying selections and inspected fingerprints. |
| Both benchmark-control configurations | The benchmark invocation is explicit. The ordinary invocation omits its feature-selection command. Both executions could satisfy the feature-dependent assertion with benchmark features enabled. |
| Exact execution identity | Neither log boundary records the combined untracked checksum. |

The additional server compilation may be an intentional Python binding variant. The supplied evidence cannot establish that distinction.

**Remediation:** Capture an affected-lane package fingerprint report identifying active artifacts, feature sets, targets, profiles, compilation modes and freshness. Separate historical cache artifacts from active builds. Record both benchmark-control commands, the actual exclusion checks and both candidate checksums at execution boundaries.

No cold reconstruction or timing harness is necessary.

## 4. Preserved invariants

- **Hot paths:** Zero added or moved PostgreSQL, Scribe, object-storage or Vault waits. The server change at `service.rs:508–509` only consumes an otherwise unused binding.
- **Security and tenancy:** No new production authorization, tenant-isolation or persistence behavior identified.
- **Benchmark exposure:** The inspected feature wiring separates the ordinary and benchmark graphs. The isolated wheel and clean TypeScript package checks provide supporting evidence.
- **Test integrity:** No newly introduced suppression attributes were identified. The three relocated ignored journeys retain their lifecycle requirements and actually executed through `--run-ignored=all` at log lines 926–939.
- **003B:** The prerequisite preservation assessment is structural. It does not grant TASK-003B implementation acceptance or close its browser obligations.

## 5. Final disposition

**FAIL — FIX_REQUIRED. Do not mark Phase 0 complete or advance through the Phase 0 handoff gate.**

Nine validated findings remain. Correct the implementation defects and provide focused closure evidence against the resulting frozen candidate.

Independent review covered SDK behavior, benchmark ownership, repository orchestration and disk safety, followed by separate findings validation. No additional security specialist was necessary because the candidate introduces no material production security boundary.

The review remained strictly read-only. No files were modified, no Cargo commands, tests or benchmarks were executed, and no commits or pushes were performed. The report and remediation instructions are delivered inline as requested.
