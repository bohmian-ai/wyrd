# TASK-002 — Final remediation validation

**Review** `task-002-03`  
**Validator** `ponytail-rev`  
**Candidate** `9618fc5c52efa3a4d562ca3ad5df49553838f012`  
**Disposition** `FIX_REQUIRED`

## Finding disposition

| Finding | Validation | Closure |
|---|---|---|
| FIND-002-1 | REVISED | Source accepted. Runtime execution deferred to Linux CI with explicit maintainer approval. |
| FIND-002-2 | CONFIRMED | Closed |
| FIND-002-3 | CONFIRMED | Closed |
| FIND-002-4 | CONFIRMED | Closed |
| FIND-002-5 | CONFIRMED | Closed |
| FIND-002-6 | REVISED | Workspace gates satisfied. Tested revision identification remains incomplete. |

No new implementation defect was identified.

## FIND-002-1 — Official startup execution

**Authority** RT-4, RT-6, AC-1 and the explicit maintainer directive.

The accepted startup correction remains unchanged.

- `scripts/server/startup-common.sh:48–61` establishes the matching public origin and published container port.
- `startup-common.sh:69–100` checks both retired browser-key entry points, cookie refusal, human authentication and authenticated navigation.
- `scripts/server/test-startup-prod.sh:158–165` repeats authentication after production restart and requires all four phases.

All four startup scripts independently passed `bash -n`.

`scripts/build.sh:71–82` rejects non-Linux image builds. `.github/workflows/lints-test.yml:296–322` assigns the startup journey to Linux x86_64 and arm64 runners.

TASK-002:207 records the pending Linux execution.

**Disposition** Accepted for TASK-002 under the maintainer-approved CI deferral. No local remediation remains. Runtime success and image provenance remain unverified.

## FIND-002-2 — Production-host and Experiment origins

**Authority** RT-4, RT-6, AC-1.

The remediation preserves the production-host origin initialization and the Experiment fixture's configured public URL.

The only changes to `production-host.integration.test.ts` concern protected response assertions. Experiment source, fixture behavior and production dependencies remain unchanged.

The prior Experiment execution remains credible at 1/1 test and 4/4 Chromium scenarios. The production-host journey has a newly recorded passing execution.

**Disposition** Closed.

## FIND-002-3 — Direct authenticated session survival

**Authority** RT-4, READ-2, AC-1, `architecture/wyrd-security-posture.md:704–714`.

**Owner** `crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/production-host.integration.test.ts:329–359`.

The new `expectProtectedDetail` helper requests the protected Card detail with manual redirect handling and requires all four observations.

- HTTP status 200.
- Absent `Location` header.
- Authenticated Model Card name in the response.
- Absence of the password login form marker.

| Scenario | Assertion | Result |
|---|---|---|
| First original session after ambiguous requests | `expectProtectedDetail(cookieA)` | PASS |
| Second original session | `expectProtectedDetail(cookieA2)` | PASS |
| Selected workspace alongside unrelated cookie | `expectProtectedDetail(\`${cookieB}; ${cookieA}\`)` | PASS |
| Surviving session after ordinary logout | `expectProtectedDetail(cookieA2)` | PASS |
| Revoked first session | Manual 302 with exact tenant login location | PASS |

The two original cookies are independently issued and asserted distinct. Ambiguous home access, detail access, logout and password change retain their 400 assertions. Replacement-password refusal and original-password success remain intact.

`app/server/session.ts:23–25` redirects unauthenticated requests to login. Manual redirect handling prevents that redirect from satisfying the protected response assertions.

TASK-002:200–201 records the managed PostgreSQL production-host invocation with `WYRD_UI_INTEGRATION=1`.

**Recorded execution** 1/1 file, 1/1 test passed in 12.05s.

**Disposition** Closed. The prior false-positive path is eliminated.

## FIND-002-4 — Catalog measurement sensitivity

**Authority** READ-1, READ-3, AC-P.

`tests/integration/pg_principal_roles.rs:2047–2088` retains the positive PostgreSQL lookup and real Gate submission controls inside the binding-cardinality measurements.

The capture owner, catalog implementation, authorization baseline and assertions are unchanged.

The previous evidence remains applicable for both one and fifty bindings, including zero product statements, zero analytical submissions and unchanged grants.

**Recorded execution** `console_permission_catalog` passed in 11.959s.

**Disposition** Closed.

## FIND-002-5 — Exact retained-review membership

**Authority** DATA-1, PERF-2, AC-P, `acceptance.md:355–356`.

**Owner** `crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs:3790–4006`.

### Independent expected result

The test constructs its expected result from the original accepted review response before querying Bifrost.

`accepted()` extracts the response's execution IDs. `sorted()` orders those IDs independently of the analytical result. Each ID is paired with the original generation, and the expected membership must contain exactly two rows.

The SQL orders both selected fields and casts the execution ID to `VARCHAR` for Arrow decoding.

The reader consumes every batch until stream exhaustion, decodes both columns for every row, and compares the complete ordered vector with `expected_rows`.

| Observation | Source validation | Result |
|---|---|---|
| Cold read | Exact ordered membership, one submission and `oracle_read_table_cut` | PASS |
| Warm-loop reads | Exact membership and one submission on every iteration | PASS |
| Warm read | Exact membership, complete SQL equality and one submission | PASS |
| Delayed read | Exact membership, complete SQL equality and one submission before release | PASS |
| Table-only reader | Empty result | PASS |
| Sibling-family reader | Empty result | PASS |
| Card-only reader | `WYRD_PERMISSION_403_DENIED_RBAC` | PASS |

### Measurement and recording order

`pg_principal_roles.rs:3420–3447` establishes the authentication baseline using the same listener and bearer credential. It checks both control requests and zero submissions.

The corrected journey compares the entire captured sequences.

```rust
assert_eq!(warm_sql, authentication, ...);
assert_eq!(during_sql, authentication, ...);
```

The delayed flow enters the existing Scribe stall, completes the SDK query, validates all returned rows, compares the SQL sequence and asserts one submission before calling `held.release()`.

The previous implementation could overlook an incorrect second member or incorrect authentication prefix. Both paths now fail their respective assertions.

TASK-002:202–203 records the exact managed PostgreSQL nextest selection.

| Test | Recorded execution |
|---|---|
| `pg_github_pull_requests::retained_review_warm_query_and_delayed_recording` | PASS, 6.016s |
| `pg_principal_roles::console_transport_controls` | PASS, 2.121s |

**Recorded aggregate** 2/2 passed in 6.021s, 697 skipped.

**Disposition** Closed. No production Oracle or recording changes are necessary.

## FIND-002-6 — Mandatory gates and revision-linked evidence

**Classification** `EVIDENCE_GAP`  
**Authority** `acceptance.md:16–20,350–358`, `changes/spec-driven-development.md:415–419`, TASK-002-R2 §§4–5.

### Mandatory execution

TASK-002:204–206 records the complete sequential gate invocation.

| Gate | Evidence | Result |
|---|---|---|
| `mise run fmt:check` | Workspace formatting clean | PASS |
| `mise run lints` | Full workspace Clippy and separate shipped server binary | PASS |
| `mise run ui:check` | 49/49 files, 307/307 tests | PASS |
| `git diff --check` | Recorded clean and independently checked against the remediation range | PASS |

The recorded aggregate completed with exit 0 in 10m29s.

`mise.toml:57–62` confirms that the workspace lint task includes locked workspace, all-feature, all-target Clippy and the separate server binary configuration.

The earlier package-scoped substitution has been corrected. Both updated focused commands, their environment, selections and results are recorded.

### Remaining evidence gap

TASK-002:198–207 identifies:

- Predecessor candidate `92d9acaf031e2db2a39e36ebe942f07ae7740c1d`.
- Prior review commit `89e776f0b`.
- Original base `ea2c9e59e543215bdd439eefbac02ab0ec836495`.
- Darwin arm64 host.
- Commands and execution outcomes.

It does not explicitly identify the tested corrected source revision or an equivalent immutable working-tree identity covering the reported executions.

The phrase “final remediation source” describes the gate target without identifying the tested revision. The candidate commit contains the tests and appended evidence together. That establishes which source is under review but does not independently identify the checkout used for the recorded runs.

This was an explicit outstanding obligation in `task-002-02`, retained in TASK-002-R2 §5.

**Smallest correction**

Append a verified statement identifying the exact corrected source used for the focused runs and gates. If those executions used the source committed as `9618fc5c5`, identify that revision explicitly after confirming source equivalence.

Existing executions may be credited without repetition where their provenance can be established.

**Disposition** Open solely for tested-source identification.

## Regression and scope assessment

The remediation contains three changed files relative to `89e776f0b`.

- TASK-002 evidence.
- One Rust integration test.
- One TypeScript integration test.

The preceding review commit contains only review artifacts. The source delta from `92d9acaf0` therefore contains the same two test changes.

No production implementation, deployment configuration, dependency, authorization owner, migration or runtime contract changed.

No new PostgreSQL, Scribe, object-storage or Vault wait was introduced or moved.
