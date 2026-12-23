# PHASE0-03

**Verdict: FAIL — FIX_REQUIRED**

All ten prior findings are closed. Independent validation confirmed one new, fix-induced S05 regression affecting standalone benchmark warm-up. S06 passes.

## 1. Candidate identity

Independently verified at both review boundaries.

| Property | Verified value | Start | End |
|---|---|---|---|
| Branch | `spike/platform-console` | MATCH | MATCH |
| HEAD | `41608b63edce3d16e15c2d9af1854b997f6e233a` | MATCH | MATCH |
| Diff SHA-256 | `6f8ded588062abce0316148e2853aa35688c9e0723209207c24e4af9cc612861` | MATCH | MATCH |
| Untracked SHA-256 | `6b85cbbf601cf2912104a439f7bdafa06494dc28d8e6a861c6339157fe7dd5cc` | MATCH | MATCH |
| Untracked inventory | Exactly 11 files outside excluded review directories | MATCH | MATCH |

The candidate remained immutable. The Round 3 verification log independently records matching identities at both boundaries.

## 2. Per-finding validation

R2 and R3 refer to the supplied `phase0-r2-verification.log` and `phase0-r3-verification.log`, respectively.

| Finding | Disposition | Validation |
|---|---|---|
| FIND-PHASE0-01-01 | **CLOSED** | Carried forward. Exact cleanup selection and protected artifact preservation remain intact. |
| FIND-PHASE0-01-02 | **CLOSED** | Carried forward. Process inspection remains fail-closed. R3 line 70 confirms disk regression execution. |
| FIND-PHASE0-01-03 | **CLOSED** | Scheduled benchmark journeys retain their SPA dependency at `mise.toml:874`. R2 lines 1158–1172 confirm all four journeys. |
| FIND-PHASE0-01-04 | **CLOSED** | Carried forward. Absolute temporary target handling and failure cleanup remain unchanged. |
| FIND-PHASE0-01-05 | **CLOSED** | Carried forward. External Python installation targets remain supported. |
| FIND-PHASE0-01-06 | **CLOSED** | Carried forward. Package metadata, compatibility tags, entry points and wheel isolation remain preserved. |
| FIND-PHASE0-01-07 | **CLOSED** | Carried forward. Shared fixture ownership and relocated journey assertions remain intact. |
| FIND-PHASE0-01-08 | **CLOSED** | Real mise orchestration observes PostgreSQL wrapper entry independently of preparation success. All four outer cases passed at R3 lines 35–39. |
| FIND-PHASE0-01-09 | **CLOSED** | Carried forward. Graph selections, fingerprint attribution and compiler-flag evidence remain applicable. |
| FIND-PHASE0-02-01 | **CLOSED** | `--lib --bins` selects the required targets. R3 lines 46–56 confirm all five artifacts and their expected features. |

### PostgreSQL ordering proof

`scripts/test-bifrost-prerequisites.sh:111–248` extracts the six tasks’ operative configuration, invokes real mise, executes the production runner and records PostgreSQL wrapper entry before dispatching the inner command.

The harness compares exact exit status and complete ordered event sequences.

| Outer scenario | Exit | Events | PostgreSQL observation | Result |
|---|---:|---:|---|---|
| Full preparation failure | 23 | 2 | No startup | PASS |
| Rust preparation failure | 19 | 1 | No startup | PASS |
| Full preparation success | 0 | 15 | Prepared, then migration and eight lanes | PASS |
| Rust preparation success | 0 | 8 | Prepared, then migration and five lanes | PASS |

Removing preparation, starting PostgreSQL prematurely, losing the prepared environment variable or skipping a lane would fail these assertions. The previous evidence gap is resolved.

### Benchmark artifact proof

R3 lines 46–56 establish successful warm-up execution and subsequent artifact inspection.

| Artifact | Features | Fresh |
|---|---|---|
| `wyrd_server` library | `bench`, `test-support` | True |
| `wyrd-server` binary | `bench`, `test-support` | True |
| `wyrd_testing` library | `bench`, `default` | True |
| `wyrd_capacity` library | None | True |
| `capacity` binary | None | True |

The original target-selection defect is corrected.

## 3. Newly validated blocking finding

### FIND-PHASE0-03-01 · Medium · REGRESSION

**Standalone benchmark warm-up requires an SPA bundle without preparing it.**

**Authority:** S05, `rust-build-cycle-plan.md:736–746`.

**Locations**

- `mise.toml:109–113`
- `crates/wyrd/wyrd-server/build.rs:81–88,574–586`
- `crates/wyrd/wyrd-server/wyrd-ui/.gitignore:3`

Round 3 introduces `WYRD_REQUIRE_SPA=1` into `impl:warm:bench`. The task has no SPA preparation dependency.

On a checkout without the ignored `dist-spa/index.html`, invoking `mise run impl:warm:bench` reaches the server build script, which explicitly rejects the missing bundle and exits with status 1.

The supplied successful execution establishes artifact coverage when the SPA is available. It does not resolve this deterministic failure when the bundle is absent.

The scheduled benchmark journey remains correctly protected by its own dependency at `mise.toml:874`. Finding `FIND-PHASE0-01-03` stays closed.

**Smallest correction:** Reuse the existing `ui:build:spa` dependency on `impl:warm:bench`. Preserve `WYRD_REQUIRE_SPA=1`, explicit benchmark features and `--lib --bins`.

**Closure evidence:** Exercise the focused warm-up with the SPA initially absent. Confirm SPA preparation precedes compilation and all five required artifacts retain their expected features. No cold Cargo reconstruction or benchmark execution is required.

## 4. Acceptance matrix

| Requirement | Verdict | Assessment |
|---|---|---|
| S01 — Python compiler flags | **PASS** | SDK-local configuration, installation and packaging evidence preserved. |
| S02 — TypeScript host builds | **PASS** | Host reuse, platform mappings and temporary target isolation preserved. |
| S03 — Benchmark isolation | **PASS** | Feature separation, shared fixtures and scheduled SPA preparation preserved. |
| S04 — Profiles and linker | **PASS** | Existing profile evidence and approved exclusions preserved. |
| S05 — Predictable resolution | **FAIL** | Required artifacts are selected correctly. Standalone warm-up lacks its required SPA preparation. |
| S06 — Orchestration and disk | **PASS** | Disk safeguards and falsifiable preparation-before-PostgreSQL proof are complete. |
| 003B readiness preservation | **PASS** | Fixture paths, server ownership, selectors and assertion-transfer obligations remain structurally preserved. |

## 5. Review coverage and disposition

A fresh remediation validator assessed both outstanding findings and the carried-forward evidence. A separate focused reviewer independently confirmed the new S05 regression. No additional production security, tenancy or durability specialist was warranted.

- **Hot paths:** Zero added or moved PostgreSQL, Scribe, object-storage or Vault waits.
- **Test integrity:** No prior assertions lost or weakened.
- **Verification limits:** Approved benchmark, timing, cold-reconstruction and aggregate-lane exclusions remain honored. Runtime evidence was inspected from the supplied logs.
- **Read-only compliance:** No files modified, Cargo commands executed, tests run, benchmarks run, commits created or pushes performed.

**Final disposition: FAIL — FIX_REQUIRED. Keep the Phase 0 handoff gate closed.**

Ten prior findings are closed. One bounded remediation remains, `FIND-PHASE0-03-01`. Preserve all existing closures and restrict the next review to the warm-up prerequisite correction and its focused execution evidence.
