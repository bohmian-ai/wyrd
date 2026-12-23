# task-003b-05 — TASK-003B-R4

**Verdict: FIX_REQUIRED**

**`FIND-003B-14` is closed. All 23 original findings are closed.**

The approved SPA verification replacement introduces one independently confirmed evidence gap, `FIND-003B-24`. The replacement does not independently verify that changed asset and HTML bytes produce changed ETags.

No production defect, tenant disclosure, or runtime regression was established. The correction requires only a focused test assertion within the existing fast lane.

## 1. Immutable review record

| Input | Reviewed identity |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Pre-003B base | `2c090fced6a6d25ff7a3da063a720df83ddef85a` |
| R1 candidate | `ec66c47eff79ddb7cee9c2bc8954754a41145a95` |
| R2 candidate | `ef15446be649401dc9320cfa0e31c5d31d22421d` |
| R3 candidate | `f60ce76cf0bc5d3462e1857c20522542f3457ecc` |
| R4 candidate | `2e62b051c087eb00ff174afccaf29a6d6c0e5950` |
| Specification | `SPEC-platform-console`, approved revision 5 |
| Original task | `TASK-003B-single-owner-contracts-and-spa-cutover.md` |
| Prior verdict | `review/task-003b-04/verdict.md` |
| Remediation | Embedded `TASK-003B-R4-complete-native-refusal-observation.md` |

Verified ancestry, R3 as the immediate parent of R4, and the exact R3-to-R4 diff. HEAD remained unchanged throughout review.

The diff contains seven files, with 678 insertions and 310 deletions. Production runtime code is unchanged.

All specified unrelated working-tree changes were excluded.

## 2. Scope and independent review

Review was restricted to the two requested boundaries.

| Reviewer | Assignment | Result |
|---|---|---|
| `ponytail-rev` | Finding 14 closure, approved SPA retirement, replacement assertions and affected consumers | Returned |
| `spa-validation` | Independent focused validation of the proposed ETag evidence gap | Confirmed |

The second reviewer was assigned specifically to establish whether retained coverage independently protects the displaced ETag assertion.

No further specialists were necessary given unchanged production authorization, tenancy, deployment, persistence and runtime behavior. No fresh discovery pass was performed.

### Governing authority

- `SPEC-platform-console` revision 5, RT-1, RT-2 and applicable acceptance requirements.
- `TASK-003B`, lines 318–329, 525, 542, 578–580, 641–650 and 687–696.
- Platform-console acceptance ledger, line 432.
- `task-003b-04/verdict.md` and embedded R4 remediation.
- Committed architecture, repository testing requirements and maintainer guidance.
- `changes/implementation-execution.md`, equivalent verification.
- Explicit maintainer approvals supplied for this review.

### Maintainer decisions honored

- Rocky Linux 9 runtime execution remains deferred to CI.
- Official Debian verification using `WYRD_PROFILE=dev` remains credited.
- Retirement of `verify:spa-rebuild`, its shell script and the detached-worktree two-build requirement is approved.
- Historical committed R3 rebuild evidence remains credited.
- The type-only runtime-hash waiver under 02 remains intact.
- Existing decisions for 06, 07, 15, 16, 17 and 18 remain intact.

None of the 22 previously closed findings was reopened.

## 3. Reconciled acceptance matrix

| Requirement | Source and observation | Result |
|---|---|---|
| 14 — complete protected-value coverage | `pg_experiment_ui_e2e.rs:1155–1188` checks all six alpha and three beta labels alongside existing Run-name and file-content exclusions. | PASS |
| 14 — denied same-tenant query | `pg_experiment_ui_e2e.rs:1278–1325` preserves SDK classification and independently checks actual HTTP 403, exact RBAC code and full problem text. | PASS |
| 14 — tenant A querying tenant B | `pg_experiment_ui_e2e.rs:1407–1454` preserves SDK classification and checks actual HTTP 404, exact table-not-found code and complete beta exclusions. | PASS |
| 14 — tenant B querying tenant A | `pg_experiment_ui_e2e.rs:1551–1598` performs the reciprocal checks against protected alpha values. | PASS |
| 14 — existing successful journeys | Existing populated-table, empty-table, file, preview and download observations remain intact. Migrated PostgreSQL journey executed 1/1. | PASS |
| SPA retirement | Dedicated mise task, detached-worktree script and obsolete probe hooks removed. No remaining active references identified. | PASS |
| Browser projection mutation | `scripts/test_gen_ts_types.py:406–466` mutates the real bundle and compiles a strict TypeScript consumer. | PASS |
| Freshness and recovery | `scripts/test_gen_ts_types.py:467–538` compiles the real `build.rs`, establishes freshness, observes required stale refusal and restores freshness with changed fixture assets. | PASS |
| Unchanged regeneration | `scripts/test_gen_ts_types.py:540–549` checks unchanged SHA-256, nanosecond mtime and continued freshness. | PASS |
| Conditional serving | `spa.rs:595–630,1155–1250` exercises current and mismatched validators, including 304 and 200 responses and asset-byte comparisons. | PASS |
| Changed generated ETags | `scripts/test_gen_ts_types.py:526–538`, `spa.rs:958–977` compare generated modules without independently comparing either emitted ETag. | **FAIL** |
| Historical two-build evidence | Committed R3 rebuild execution retained under explicit maintainer approval. | PASS |

## 4. Closure of FIND-003B-14

**Classification:** `EVIDENCE_GAP`
**Disposition:** **CLOSED**

R4 addresses the previously identified observation failure at the existing journey owner.

Each refused query now shares its typed request between the SDK and direct HTTP observation. The direct request uses the existing authenticated principal, tenant-scoped endpoint and real server.

| Trigger | HTTP status | Exact problem code | Protected values |
|---|---:|---|---|
| Denied A viewer querying A | 403 | `WYRD_PERMISSION_403_DENIED_RBAC` | Alpha |
| A querying B | 404 | `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` | Beta |
| B querying A | 404 | `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` | Alpha |

The complete response text is inspected before extracting the problem code. The production serializer at `http/error.rs:165–174` preserves the seeded ASCII markers in ordinary detail and structured details.

The assertions would fail on the previously missed regressions:

- A protected analytical label appearing in structured `details`.
- A protected Run name or file content appearing in `detail`.
- Disclosure of any previously unchecked seeded label.
- An incorrect actual HTTP status accompanying the expected problem code.
- An incorrect SDK refusal classification.

The existing successful and negative observations remain intact. No production authorization or transport change is required.

## 5. Findings validation

### FIND-003B-24 — EVIDENCE_GAP — CONFIRMED

**Requirement:** TASK-003B lines 542 and 648, preserving executable coverage and deterministic ETags through the approved SPA verification replacement.

**Affected locations**

- Removed R3 `scripts/checks/verify-spa-rebuild.sh:172–178`
- R4 `scripts/test_gen_ts_types.py:526–538`
- R4 `crates/wyrd/wyrd-server/src/http/spa.rs:958–977,1210–1250`
- Production owner `crates/wyrd/wyrd-server/build.rs:107,124,146–158,403–411`

#### Expected observation

When the existing fixture changes both the entry JavaScript bytes and the HTML document bytes, the generated ETag for each resource changes.

The retired script independently compared both emitted validators.

#### Actual observation

The replacement currently establishes:

```python
assert "/assets/index-22222222.js" in v2_generated
assert v1_generated != v2_generated
```

The changed filename alone guarantees a different generated module. Both ETags could remain constant and these assertions would still pass.

The Rust conditional-request tests establish that an arbitrary mismatched validator returns 200 and a matching validator returns 304. They do not establish that the generated validator changes across changed representations.

#### Falsifiable regression

Suppose `build.rs` emitted the same quoted ETag for every version of the HTML document and entry asset.

The current replacement could still pass because:

- The generated asset filenames differ.
- The generated modules differ.
- The current validator matches itself.
- The arbitrary stale validator remains different.

A previously cached HTML document could consequently receive an incorrect 304 after deployment.

The production implementation currently derives both validators from their respective bytes. This finding concerns the displaced regression assertion.

#### Independent validation

The focused reviewer confirmed the failure scenario against the removed script, replacement tests, actual ETag generator and retained coverage. No other retained assertion was found that independently distinguishes changed generated validators.

#### Smallest correction

Compare the emitted index and asset ETags independently between the two existing fixture versions in the fast generator test. Verify their stability after unchanged regeneration.

No detached worktree, Vite rebuild, additional mise task, production change or new server fixture is required.

This preserves the approved retirement and the type-only mutation waiver.

## 6. Verification evidence

| Verification | R4 result | Review disposition |
|---|---|---|
| `mise run fmt:check` | PASS | Credited |
| `git diff --cached --check` | PASS | Credited |
| Committed R3-to-R4 `git diff --check` | PASS | Independently verified |
| `mise run codegen:check` | 9/9 generator tests, 7/7 theme tests | Credited |
| Focused server Clippy, library and integration | PASS, zero warnings | Credited |
| Required-SPA `http::spa::tests::*` | 5/5, 0.067s | Credited |
| Migrated PostgreSQL `experiment_ui_journey` | 1/1, 33.311s | Credited |
| Historical R3 `verify:spa-rebuild` | PASS | Preserved |
| Rocky Linux 9 runtime | Deferred | Approved waiver |

The recorded execution results were checked against the candidate's test selectors, source assertions and committed evidence. Runtime commands were not independently rerun in the read-only sandbox.

The successful fast-lane executions establish the assertions they contain. They cannot establish the missing ETag comparison.

## 7. Hot-path assessment

| Dependency | Added or moved production waits |
|---|---|
| PostgreSQL | None |
| Scribe | None |
| Object storage | None |
| Vault | None |

R4 changes verification machinery only. No benchmark is required.

## 8. Convergence assessment

| Category | Disposition |
|---|---|
| Previously closed findings | 22/22 remain closed |
| Remaining original finding 14 | Closed |
| Original findings overall | **23/23 closed** |
| Newly confirmed replacement evidence gap | 1 |
| Production defects established | 0 |
| Specification revisions required | 0 |

The original remediation is complete. The remaining gap arose from replacing the verification mechanism during R4.

The next review should be restricted to the independent ETag comparisons and their focused execution evidence. No additional investigation of the experiment journey or other closed findings is warranted.

---

# TASK-003B-R5-preserve-generated-etag-observations.md

**Specification:** `SPEC-platform-console`, approved revision 5
**Original task:** `TASK-003B-single-owner-contracts-and-spa-cutover.md`
**Implementation base:** `2e62b051c087eb00ff174afccaf29a6d6c0e5950`
**Finding:** `FIND-003B-24`

## Outcome

Preserve verification that changed SPA representations receive changed validators within the approved fast verification lane.

## Correction boundary

Extend the existing test:

```text
scripts/test_gen_ts_types.py
```

```text
test_mutated_browser_projection_typechecks_trips_build_rs_staleness_and_preserves_mtime
```

Reuse the already compiled `build.rs`, existing disposable manifest, two fixture versions and unchanged regeneration step.

Observe the generated `SPA_INDEX_ETAG` and the ETag associated with each fixture's entry asset independently.

## Required closure scenarios

| Trigger | Required observation |
|---|---|
| Initial fixture generation | Both emitted validators are present and nonempty. |
| Changed HTML document bytes | The emitted index ETag differs from its initial value. |
| Changed entry JavaScript bytes | The emitted asset ETag differs from its initial value. |
| Unchanged regeneration | Both emitted validators remain stable, alongside existing SHA-256, mtime and freshness assertions. |

The corrected test must fail if either generated validator remains constant across the two changed representations, even when the asset filename changes.

## Verification

```bash
mise run codegen:check
```

Record the committed candidate identity, successful execution of the existing mutation test and complete generator-lane result.

Run the applicable formatting check and committed diff whitespace check.

## Exclusions

- Do not reopen findings 01–23.
- Do not restore `verify:spa-rebuild` or its shell script.
- Do not restore detached-worktree builds or environment probe hooks.
- Do not require runtime JavaScript changes from a type-only mutation.
- Do not introduce another mise task.
- Do not change production ETag generation.
- Do not rerun unrelated PostgreSQL, browser, deployment or image suites.
- Preserve all existing maintainer waivers and historical verification credit.

---

## Final disposition

**FIX_REQUIRED — one independently confirmed replacement evidence gap.**

| Artifact | Intended path |
|---|---|
| Verdict | `changes/active/platform-console/review/task-003b-05/verdict.md` |
| Validation record | `changes/active/platform-console/review/task-003b-05/findings-validation.md` |
| Focused SPA validation | `changes/active/platform-console/review/task-003b-05/task-review-spa.md` |
| Remediation | `changes/active/platform-console/review/task-003b-05/TASK-003B-R5-preserve-generated-etag-observations.md` |

Returned inline as requested. No files were written, no implementation was launched, and the candidate remains unchanged.
