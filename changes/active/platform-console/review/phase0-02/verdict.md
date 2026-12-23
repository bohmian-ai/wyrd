# PHASE0-02

**Verdict: FAIL — FIX_REQUIRED**

Eight of nine prior findings are closed. One evidence gap remains, and independent validation confirmed one additional S05 implementation defect.

The maintainer-approved benchmark, timing, cold-reconstruction and aggregate-lane exclusions were honored.

## 1. Candidate identity

Independently verified at both review boundaries.

| Property | Verified value | Start | End |
|---|---|---|---|
| Branch | `spike/platform-console` | MATCH | MATCH |
| HEAD | `41608b63edce3d16e15c2d9af1854b997f6e233a` | MATCH | MATCH |
| Diff SHA-256 | `5ef1369ebae84c865745abc85aaab6ed221bf0d3113c3cb1a7a20cce49cc2397` | MATCH | MATCH |
| Untracked SHA-256 | `6b85cbbf601cf2912104a439f7bdafa06494dc28d8e6a861c6339157fe7dd5cc` | MATCH | MATCH |
| Untracked inventory | Exactly 11 supplied paths | MATCH | MATCH |

The candidate remained immutable. The supplied verification log also records matching identities at both boundaries.

## 2. Per-finding validation

Evidence references below refer to `phase0-r2-verification.log`.

| Finding | Disposition | Independent validation |
|---|---|---|
| FIND-PHASE0-01-01 | **CLOSED** | Exact host detection, Cargo markers and explicit temporary names replace broad matching. Both cleanup scenarios protect reports, nonhost targets and debug artifacts. |
| FIND-PHASE0-01-02 | **CLOSED** | Shared cleanup guard refuses active Cargo and failed, empty or unavailable process inspection. Regression execution recorded at lines 52–54. |
| FIND-PHASE0-01-03 | **CLOSED** | Scheduled task depends on SPA preparation. Lines 992–1173 record the SPA build and all four successful benchmark-feature journeys. |
| FIND-PHASE0-01-04 | **CLOSED** | `mise.toml:2197–2215` creates the parent and consistently uses one absolute temporary target. Lines 543–922 record generation and failure cleanup. |
| FIND-PHASE0-01-05 | **CLOSED** | `_display_path()` supports external targets. The regression fixture exercises installation outside the repository. |
| FIND-PHASE0-01-06 | **CLOSED** | Declared metadata, native compatibility tag and console entry point are preserved. Lines 366–369 and 516–536 support installed CLI, integration imports and isolated wheel verification. |
| FIND-PHASE0-01-07 | **CLOSED** | Ordinary and benchmark binaries share `scribe_helpers` and `gateway_harness`. Relocated journey assertions remain intact. |
| FIND-PHASE0-01-08 | **OPEN — EVIDENCE_GAP** | Production task ordering is corrected. The regression harness cannot observe actual PostgreSQL startup. |
| FIND-PHASE0-01-09 | **CLOSED** | Both checksums, graph selections, ordinary and benchmark controls, compiler-flag scan and active artifact identities are supported. Independent fingerprint traversal resolves the Python differences. |

### Additional fingerprint verification

The independent review corroborated the supplied report against local Cargo fingerprint files.

| Build family | Server artifact | Assessment |
|---|---|---|
| Ordinary Rust | `2f4e94a39bf18010` | `test-support`, fresh |
| TypeScript testing | `2f4e94a39bf18010` | Exact ordinary artifact reused |
| Python testing | `5923ced591504ad4` | Intentional Python dependency variant |
| Benchmark | `5cd3b37157224528` | Explicit `bench,test-support` |
| Public SDKs | Absent | Expected exclusion |

All 20 differing Python and TypeScript package pairs trace to Python feature activation in `wyrd-cards`, `wyrd-config`, `wyrd-skald-prompt`, `wyrd-utils` and `wyrd-interfaces`. Targets, profiles and compilation modes match. Rust flags are empty.

The supplied scan also reports zero `dynamic_lookup` matches across 1,696 inspected fingerprint files.

## 3. Validated blocking findings

### FIND-PHASE0-01-08 · Medium · EVIDENCE_GAP

**Bifrost preparation failure proof remains incomplete.**

**Authority:** S06, `rust-build-cycle-plan.md:776–806`, prior finding 08 and the repository's falsifiable-proof requirement.

**Locations**

- `mise.toml:499–524`
- `scripts/test-bifrost-prerequisites.sh:112–136`
- Verification log line 52

The configured dependencies correctly place preparation before PostgreSQL provisioning.

However, the regression harness invokes `--prepare-only` directly and creates its own PostgreSQL marker exclusively when preparation succeeds. Exit status 23 therefore guarantees an absent marker regardless of actual PostgreSQL activity.

Replacing the configured preparation command with `true` would still satisfy the current assertions while permitting PostgreSQL startup without prerequisite builds.

**Required correction:** Exercise the configured outer task wiring with a controlled failing prerequisite and an observable PostgreSQL lifecycle boundary. Verify the failure status, zero startup attempts on failure and a successful control reaching that boundary. Cover both preparation selections.

No production ordering defect was established.

### FIND-PHASE0-02-01 · Medium · INCORRECT

**Benchmark warm-up omits the benchmark server and testing libraries.**

**Authority:** S05, `rust-build-cycle-plan.md:736–746`.

**Location:** `mise.toml:109–112`.

`impl:warm:bench` selects three packages but restricts compilation to `--bin capacity`.

Only `wyrd-capacity` owns that binary. Its dependency graph excludes both `wyrd-server` and `wyrd-testing`. Package feature resolution alone does not compile those libraries.

Consequently, the warm-up can succeed while leaving the benchmark server and testing harness unwarmed. The supplied verification log contains no execution of this warm-up task.

**Required correction:** Include the library targets alongside `--bin capacity`, preserving explicit benchmark features. Verify that the exact warm-up produces the benchmark-enabled server and testing libraries and the capacity executable.

This requires focused build evidence only. No benchmark execution is necessary.

## 4. Acceptance matrix

| Requirement | Verdict | Assessment |
|---|---|---|
| S01 — Python compiler flags | **PASS** | SDK-local linker configuration, editable installation, metadata, entry points, imports and wheel isolation verified. |
| S02 — TypeScript host builds | **PASS** | Host artifact reuse, platform mappings, temporary target isolation and package verification supported. |
| S03 — Benchmark isolation | **PASS** | Feature separation, shared fixtures, scheduled preparation and both benchmark-control configurations verified. |
| S04 — Profiles and linker | **PASS** | Development settings and shipping profiles preserved. Approved linker comparison exclusion honored. |
| S05 — Predictable resolution | **FAIL** | Fingerprint attribution and dependency checks pass. Benchmark warm-up misses required targets. |
| S06 — Orchestration and disk | **FAIL** | Disk safety and preparation wiring corrected. Failure-boundary regression proof remains inadequate. |
| 003B readiness preservation | **PASS** | Existing fixture paths, server ownership, selectors and assertion-transfer obligations remain structurally preserved. |

## 5. Preserved invariants and review coverage

- **Hot paths:** Zero added or moved PostgreSQL, Scribe, object-storage or Vault waits. The server change only consumes an otherwise unused binding.
- **Security and tenancy:** No material production authorization, persistence or tenant-isolation changes identified.
- **Test integrity:** No weakened prior journey assertions identified. All three relocated benchmark journeys executed successfully.
- **Independent coverage:** A fresh remediation validator reviewed all nine closures. Separate focused reviewers independently checked fingerprint attribution, PostgreSQL ordering proof and the newly discovered warm-up defect. No additional production security specialist was necessary.

## 6. Final disposition

**FAIL — FIX_REQUIRED. Keep the Phase 0 handoff gate closed.**

The remaining remediation is bounded to two items.

| Finding | Required work |
|---|---|
| `FIND-PHASE0-01-08` | Replace the synthetic startup observation with falsifiable orchestration evidence. |
| `FIND-PHASE0-02-01` | Correct benchmark warm-up target selection and verify the resulting artifacts. |

Preserve the eight closed findings and unchanged acceptance evidence. Neither correction requires a cold reconstruction, timing comparison, benchmark execution or full aggregate lane.

The review was strictly read-only. No files were modified, no Cargo commands, tests or benchmarks were executed, and no commits or pushes were performed. The verdict and remediation instructions are delivered inline as requested.
