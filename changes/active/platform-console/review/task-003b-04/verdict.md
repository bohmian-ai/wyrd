# task-003b-04 — TASK-003B-R3

**Verdict: FIX_REQUIRED**

**Six of seven findings closed.** `FIND-003B-14` remains open as a narrowly bounded evidence gap. No production defect, actual tenant disclosure, or R3-induced regression was established.

The cumulative disposition is **22 of 23 findings closed**. No specification revision is required.

## 1. Immutable review record

| Input | Reviewed identity |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Pre-003B base | `2c090fced6a6d25ff7a3da063a720df83ddef85a` |
| R1 candidate | `ec66c47eff79ddb7cee9c2bc8954754a41145a95` |
| R2 candidate | `ef15446be649401dc9320cfa0e31c5d31d22421d` |
| R3 candidate | `f60ce76cf0bc5d3462e1857c20522542f3457ecc` |
| Specification | `SPEC-platform-console`, approved revision 5 |
| Original task | `TASK-003B-single-owner-contracts-and-spa-cutover.md` |
| Prior verdict | `review/task-003b-03/verdict.md` |
| Remediation | Embedded `TASK-003B-R3-close-observation-gaps.md` |

Verified the ancestry chain and inspected the exact R2-to-R3 diff. HEAD remained unchanged throughout review.

The diff contains five test/script files and two review/evidence documents, with 566 insertions and 59 deletions. No production code changed.

Uncommitted architecture documents, the Rust build-cycle plan and the verification-engine packet were excluded.

## 2. Scope, authority and independence

The review applied the approved specification, original task, acceptance ledger, prior validated findings, embedded R3 remediation, committed architecture, repository instructions, testing guidance and maintainer review workflow.

### Independent assignments

| Reviewer | Assignment |
|---|---|
| `ponytail-rev` | All seven closure decisions, R3 diff, affected consumers, assertion sensitivity and regression assessment |
| `domain-rev` | Independent focused validation of the remaining native-query refusal observation gap under 14 |

Both reviewers returned reports. The domain reviewer independently confirmed the concrete failure scenarios under 14.

Additional architecture, lifecycle, deployment and maintainability specialists were unnecessary because R3 changes existing verification machinery without changing production ownership or behavior.

### Maintainer waivers honored

- Rocky Linux 9 runtime execution remains deferred to CI.
- The official Debian `WYRD_PROFILE=dev` image is accepted.
- Finding 02 requires no runtime JavaScript byte change from a type-only mutation.
- The existing decisions for 06, 07, 15, 16, 17 and 18 remain intact.

All 16 previously closed findings remain closed. No fresh rediscovery pass was performed.

## 3. Reconciled acceptance matrix

All IDs use the `FIND-003B-` prefix.

| ID | Requirement and verified observation | Result |
|---|---|---|
| **02** | TASK 318–330, 687–696. `verify-spa-rebuild.sh:73–151` measures nanosecond mtime and SHA-256 around the actual mutated projection regeneration. Stale refusal, consumer compilation, rebuild and embedded serving remain intact. Post-commit execution credited. | **PASS** |
| **09** | RT-4, acceptance 398. `account.integration.test.ts:2400–2507` arms observation before selection, observes replacement documents including login, persists results and requires positive destination-path evidence. `AccountPage.tsx:242–261` permits direct navigation to login. One selection check and source-tab behavior remain covered. | **PASS** |
| **10** | AC-P, specification 199, acceptance 395. `account.integration.test.ts:2206–2287` uses `recorder.ts:185–222` settlement before all three zero-read assertions. The independent 51-key oracle, actual cursor, exact ordering and separate 55-row journey remain intact. | **PASS** |
| **12** | Acceptance 342, 373. `pg_browser_sessions.rs:3661,4051–4150` isolates each cancel POST from subsequent status reads. The same-Origin positive control establishes sensitivity to session resolution and cancellation dispatch. Durable outcomes remain checked. | **PASS** |
| **14** | TASK 525, 542, acceptance 432. `pg_experiment_ui_e2e.rs:1163–1182,1283–1290,1386–1398,1509–1521` tightens SDK classification but inspects a lossy rendering of the refused response. Protected structured fields and actual HTTP status remain incompletely observed. | **FAIL** |
| **20** | RT-1/3, TASK 723. `startup-common.sh:236–257` traverses both `/` and `/var/lib/wyrd` while retaining unlimited depth and fail-closed handling. Both official Dockerfiles declare the volume. Debian startup and all four negative controls credited. | **PASS** |
| **23** | TASK 73, 669–681. `pg_browser_sessions.rs:3799–3840,3999–4012` reuses `human_login.rs:42–81`, rejects empty cookies, preserves successful-login assertions and establishes tenant B credential validity before wrong-workspace refusals. | **PASS** |

### Cancellation observation reconciliation

The corrected capture windows establish the required distinction.

| Trigger | Session resolutions | Cancel dispatches | Durable outcome |
|---|---:|---:|---|
| Foreign Origin | 0 | 0 | `pending` |
| Same Origin | 1 | 1 | `cancelled` |

The measurements terminate before the subsequent execution-status GETs. The positive control exercises both measured SQL owners.

**FIND-003B-12 is closed.**

## 4. Validated remaining finding

### FIND-003B-14 — EVIDENCE_GAP — CONFIRMED

**Authority:** TASK-003B lines 525 and 542, `acceptance.md:432`, and the prior verdict’s requirement to inspect refused native responses for protected seeded values.

**Affected test:** `crates/wyrd/wyrd-server/tests/integration/pg_experiment_ui_e2e.rs`

**Locations:** `1283–1290`, `1386–1398`, `1509–1521`.

### What R3 successfully corrected

- Both cross-tenant directions require the established foreign-table concealment classification.
- The denied principal retains its RBAC classification assertion.
- The disclosure helpers now include seeded analytical values.
- The denied native query invokes the alpha disclosure helper.

These improvements are credited.

### Remaining observation gap

The three disclosure assertions inspect `transport.to_string()`. That representation omits information available in the actual refusal.

The independently validated path is:

| Owner | Relevant behavior |
|---|---|
| `wyrd-server/src/query/routes.rs:542–554,702–705` | Produces native-query refusals. |
| `wyrd-server/src/http/error.rs:148–174,317–324` | Serializes the problem response, including structured error information. |
| `wyrd-client/src/bifrost/query.rs:217` | Uses the client HTTP transport. |
| `wyrd-client/src/transport/http.rs:859,885–890` | Converts an unsuccessful response into a typed problem error without retaining its actual HTTP status. |
| `wyrd-client/src/error.rs:157–165,250–255` | Reconstructs the typed Vala error from problem information. |
| `wyrd-spec/src/vala/error.rs:447–458` | Formats the reconstructed table-not-found error. |
| `wyrd-spec/src/error.rs:1390–1402` | Formats the RBAC message while omitting its structured details. |

### Concrete false-pass scenarios

| Refusal | Regression that could pass R3 |
|---|---|
| Denied same-tenant viewer | The expected RBAC code and message are returned alongside structured `details` containing `alpha-0000`. The formatted message remains clean. |
| Tenant A querying tenant B | The expected table-not-found code and valid typed table fields are returned alongside a `detail` containing `beta-secret-0000`. Reconstruction discards that disclosure. |
| Tenant B querying tenant A | The corresponding alpha disclosure is present in a discarded problem field. |
| Cross-tenant HTTP classification | The actual HTTP status disagrees with the expected 404 while the reconstructed typed error retains its expected classification. |

These cases use existing problem fields and the existing refusal path. They require no hypothetical new transport mechanism.

The first scenario is independently material even at the SDK boundary because the structured RBAC details remain available to callers.

**Consequence:** The passing Experiment journey establishes SDK error classification and partial disclosure protection. It cannot establish the complete refusal observation required by the prior finding.

No production disclosure or incorrect production HTTP status was demonstrated.

### Smallest correction

Preserve the existing SDK assertions. Reuse the Experiment journey’s existing authenticated HTTP client, tokens at lines 762–776 and native-query inputs to inspect the actual three refused responses.

Assert:

- Actual HTTP status.
- Exact problem code.
- Absence of the protected seeded values throughout the decoded problem, including `detail` and `details`.

Cover the existing six alpha and three beta analytical labels seeded at lines 554 and 723.

No production transport, error, authorization or query changes are required.

## 5. Verification assessment

The supplied candidate execution evidence is credited wherever the assertion establishes the required observation.

| Verification | Result | Review assessment |
|---|---|---|
| `mise run fmt:check` | PASS | Credited |
| Integration clippy with `-D warnings` | PASS | Credited |
| Committed R2-to-R3 `git diff --check` | PASS | Independently verified |
| Both changed shell scripts | PASS | Independently syntax-checked separately |
| `CI=true mise run ui:check` | 37/37 | Credited |
| `mise run verify:spa-rebuild` | PASS | Credited against committed R3 HEAD |
| `mise run test:board:ui` | 1/1, 10/10 active Chromium cases | Credited |
| Displaced server transfers | 1/1 | Credited |
| Experiment UI journey | 1/1 | Execution credited, observation gap retained under 14 |
| Debian startup development and production | PASS | Credited |
| Four startup negative controls | 4/4 | Credited |
| Rocky Linux 9 runtime | Deferred | Approved waiver |

### Committed SPA rebuild

The task evidence document records this execution as pending. The supplied subsequent execution explicitly identifies the committed R3 HEAD and reports:

```text
VERIFIED ISOLATED SAME-PATH SPA REBUILD:
/assets/index-549d5eab.js "6b4db178d546115986c89c84ba20c2c3"
-> /assets/index-43918d5e.js "43af3fe33defe0c4ecc7fe62d0dc530e"
```

The post-commit result resolves that pending execution. No additional run is required for 02.

### Debian image

Credited candidate image:

```text
sha256:ab4f91c999da9ec80cf06518a8cffdbfde3f19d54528616441462fb013bf82ab
```

The declared-volume negative control reproduces the previous omission and demonstrates rejection by the corrected scanner. Deep-root rejection, scanner failure propagation and duplicate-process detection remain covered.

### Independent execution limits

The read-only environment prevented independent rebuild, migrated PostgreSQL, Chromium and container reruns. Candidate identity, ancestry, committed diff cleanliness and separate shell syntax checks were independently verified. The implementation executions were assessed against their actual source observations.

## 6. Regression and convergence assessment

| Category | Disposition |
|---|---|
| Newly closed findings | 02, 09, 10, 12, 20, 23 |
| Incomplete R3 correction | 14 |
| R3-induced regressions | None established |
| Lost or weakened prior assertions | None established |
| Newly discovered unrelated defects | None |
| Expanded product expectations | None |
| Specification changes | None required |

R3 resolves the browser observation lifecycle, measurement settlement, cancellation sensitivity, login fixture ownership, projection timestamp precision and declared-volume inventory issues.

The remaining gap has one cause. The native-query test observes the formatted typed error after the client has discarded part of the original response.

The next remediation should remain confined to that observation boundary.

### Hot-path assessment

| Added or moved production wait | Result |
|---|---|
| PostgreSQL | None |
| Scribe | None |
| Object storage | None |
| Vault | None |

R3 introduces no production hot-path change. No benchmark is required for this bounded review.

---

# TASK-003B-R4-complete-native-refusal-observation.md

**Specification:** `SPEC-platform-console`, approved revision 5
**Original task:** `TASK-003B-single-owner-contracts-and-spa-cutover.md`
**Implementation base:** `f60ce76cf0bc5d3462e1857c20522542f3457ecc`
**Finding:** `FIND-003B-14`

## Outcome

Establish that the three existing refused native-table queries return the required HTTP classifications without disclosing protected seeded data anywhere in their problem responses.

## Correction boundary

Modify the existing `experiment_ui_journey` in:

```text
crates/wyrd/wyrd-server/tests/integration/pg_experiment_ui_e2e.rs
```

Reuse its existing HTTP client, authenticated principals, tenant-scoped query endpoint, native-query inputs and seeded data.

Preserve all existing SDK classification assertions and successful populated-table, empty-table, file, preview and download observations.

## Required closure scenarios

| Existing trigger | Actual HTTP status | Exact problem code | Disclosure observation |
|---|---:|---|---|
| Denied tenant A viewer querying tenant A | 403 | `WYRD_PERMISSION_403_DENIED_RBAC` | No protected alpha values |
| Tenant A querying tenant B | 404 | `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` | No protected beta values |
| Tenant B querying tenant A | 404 | `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` | No protected alpha values |

Inspect the complete decoded problem before lossy SDK reconstruction. Preserve the existing Run-name and file-content exclusions and cover the seeded analytical values.

The corrected assertions must fail if a protected value appears in structured details, if a protected value appears in the problem detail, or if the HTTP status is incorrect despite the expected problem code.

## Verification

Run formatting and the focused integration lint.

```bash
mise run fmt:check
mise exec -- cargo clippy --locked -p wyrd-server --test integration -- -D warnings
```

Using the existing migrated test-PostgreSQL harness, execute:

```bash
mise exec -- cargo nextest run --locked \
  --run-ignored all --no-capture \
  -p wyrd-server --test integration \
  -E 'test(=pg_experiment_ui_e2e::experiment_ui_journey)'
```

Record the candidate identity, exact selection, **1/1 executed**, and the observed refusal classifications and disclosure coverage.

## Exclusions

- Do not reopen the other 22 findings.
- Do not change production authorization, error serialization, SDK transport or Bifrost behavior solely for this evidence gap.
- Do not introduce another server fixture or authentication workflow.
- Do not rerun unrelated browser, image, SPA or deployment suites.
- Preserve all maintainer waivers.

---

## Final disposition

**FIX_REQUIRED — one existing evidence gap remains.**

| Artifact | Intended path |
|---|---|
| Verdict | `changes/active/platform-console/review/task-003b-04/verdict.md` |
| Validation record | `changes/active/platform-console/review/task-003b-04/findings-validation.md` |
| Focused domain review | `changes/active/platform-console/review/task-003b-04/task-review-domain.md` |
| Remediation | `changes/active/platform-console/review/task-003b-04/TASK-003B-R4-complete-native-refusal-observation.md` |

Returned inline as requested. No files were written, no implementation was launched, and the candidate remains unchanged.
