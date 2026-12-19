# TASK-002 — Remediation findings validation

**Review** `task-002-02`  
**Validator** `ponytail-rev`  
**Disposition** `FIX_REQUIRED`  
**Candidate** `92d9acaf031e2db2a39e36ebe942f07ae7740c1d`

## 1. Closure summary

| Finding | Validation | Closure | Classification |
|---|---|---|---|
| FIND-002-1 | REVISED | Source corrected. Linux execution outstanding. | EVIDENCE_GAP |
| FIND-002-2 | CONFIRMED | Closed | — |
| FIND-002-3 | REVISED | Source corrected. Session-survival assertions insufficient. | EVIDENCE_GAP |
| FIND-002-4 | CONFIRMED | Closed | — |
| FIND-002-5 | REVISED | Measurement established. Exact result insufficiently asserted. | EVIDENCE_GAP |
| FIND-002-6 | REVISED | Focused journeys credited. Mandatory lint and revision evidence outstanding. | EVIDENCE_GAP |

The remediation addresses all three previously identified implementation defects. Four evidence gaps remain. No additional production defect was established.

Locations below are relative to `crates/wyrd/wyrd-server/` unless otherwise indicated.

## 2. Individual findings

### FIND-002-1 — Official startup execution

**Authority** RT-4, RT-6, AC-1, TASK-002:88, prior remediation §§1 and 6.G.

**Decision** REVISED to EVIDENCE_GAP.

The source correction is sound.

| Location | Validation |
|---|---|
| `scripts/server/startup-common.sh:48–61` | Selects an ephemeral loopback port before container creation, constructs the public origin and publishes the corresponding nginx port. |
| `startup-common.sh:52–56` | Supplies `WYRD_PUBLIC_URL` unless already supplied by `serving_env`. |
| `startup-common.sh:69–100` | Checks both retired key entry points, absence of issued session cookies, password redirect and authenticated navigation. |
| `scripts/server/test-startup-dev.sh:22–27` | Uses the corrected shared startup and human-login path. |
| `scripts/server/test-startup-prod.sh:158–165` | Repeats human login after the production restart and requires all four phases. |
| `scripts/server/test-startup-identity.sh:19–30,52–65` | Continues using the shared origin and passes it to the provider journey. |

The ephemeral socket is closed before Docker binds the port. This selects an available port without retaining an exclusive reservation. I found no demonstrated regression requiring an alternative mechanism.

Rust's exact Origin validation remains intact. The existing loopback HTTP cookie policy supports the selected address.

I independently ran `bash -n` against each of the four scripts. All passed.

**Remaining evidence**

The host reports `Darwin arm64`. `scripts/build.sh:71–82` explicitly rejects non-Linux image builds. `mise.toml:1802` assigns these journeys to Linux CI, and `.github/workflows/lints-test.yml:296–322` provides the image job on Linux x86_64 and arm64.

Neither official startup result nor image provenance is recorded for the candidate.

**Verdict rationale**

`FIX_REQUIRED` applies. The platform restriction explains why the local execution is unavailable. TASK-002 explicitly requires both startup journeys, and the prior remediation explicitly requires their Linux results.

The CI assignment identifies where verification runs. It does not waive the required observation. The review has sufficient source and authority to determine that the supplied evidence is incomplete.

`BLOCKED` would apply if necessary external access prevented obtaining the required review input altogether. `PASS` with an outstanding mandatory execution would contradict the candidate-review acceptance criteria.

### FIND-002-2 — Production-host and Experiment origins

**Authority** RT-4, RT-6, AC-1, prior remediation §1.

**Decision** CONFIRMED CLOSED.

`tests/integration/pg_experiment_ui_e2e.rs:775–781` configures the predetermined localhost origin through `with_public_url_for_test` before starting Rust.

`wyrd-ui/app/lib/server/production-host.integration.test.ts:43–64,189–196` allocates the BFF port before fixture initialization, establishes the matching environment value and restores the prior environment after execution.

The TypeScript fixture starts its native server through `sdks/wyrd-sdk-ts/wyrd/tests/support/server.ts:271–300`. The Rust test server consumes the configured public URL at `crates/wyrd/wyrd-testing/src/server.rs:6121–6127`.

Both browser fixtures now establish zero-grant users by creating a valid initial assignment and removing its bindings before password login. This preserves the user creation contract and the downstream denied-user scenarios.

| Journey | Recorded execution | Source assessment |
|---|---|---|
| `experiment_ui_journey` | 1/1, 76.10s | All four Chromium scenarios retained, reported 4/4 in 43.78s. |
| `production-host.integration.test.ts` | 1/1, 10.99s | Authenticated Card detail, analytical query, file preview, download and refusal assertions retained. |

The existing production-host duplicate-cookie proof has a separate limitation under FIND-002-3.

### FIND-002-3 — Workspace cookie multiplicity

**Authority** RT-4, READ-2, AC-1, security posture:704–714, prior remediation §2.

**Decision** REVISED to EVIDENCE_GAP.

The production correction preserves multiplicity through the existing owners.

- `wyrd-ui/app/server/cookies.ts:30–68` retains incoming name/value pairs in order. Setting or deleting a name removes all previous occurrences while preserving unrelated names.
- `app/lib/server/auth/browser-sessions.ts:289–313,322–364` forwards every matching workspace cookie for password change, read and logout. Switching delegates to the corrected read.
- A selected read handles 401 by clearing the cookie and returning no session. Other 4xx refusals preserve the problem. Server failures retain the upstream failure path.
- Enumeration continues through the separate multi-session operation.
- `src/auth/browser.rs:85–138` remains authoritative for rejecting ambiguous workspace selection.

The new unit test verifies duplicate preservation, unrelated-cookie filtering, forwarding for all three operations, 400 propagation and deletion.

**Built-host observations**

| Required observation | Actual assertion | Assessment |
|---|---|---|
| Ambiguous protected access refused | Home and detail return 400 without protected Card name. | PASS |
| Ambiguous logout refused without revocation | 400 asserted. Subsequent session checks follow redirects. | UNRESOLVED |
| Ambiguous password change refused | 400, new password rejected, original password accepted. | PASS |
| Both original sessions independently usable | Final HTTP status 200 with automatic redirects. | UNRESOLVED |
| Selected workspace works alongside unrelated cookie | Final HTTP status 200 with automatic redirects. | UNRESOLVED |
| Ordinary logout revokes only selected session | 303 and selected-session 302 checked manually. Surviving session follows redirects. | UNRESOLVED |

**Concrete evidence gap**

`app/lib/server/production-host.integration.test.ts:333–337,348` uses default redirect-following `fetch` calls and checks only the resulting status.

`app/server/session.ts:23–25` redirects an unauthenticated request to the tenant login page. `app/routes/tenant-login.tsx:51–58` can return a successful login page.

Consequently, a revoked second session can satisfy the asserted 200 after redirection. The same weakness affects the unrelated-workspace positive control.

The earlier authenticated Card detail assertion establishes that the initial session worked before the mutations. The separate production identity journey establishes ordinary session behavior under different inputs. Neither establishes survival of this particular ambiguous pair.

An independent focused source check confirmed this gap.

**Smallest correction**

Disable redirect following on the four positive protected reads and require a direct authenticated 200. Retain the existing negative, password and logout assertions.

No cookie-owner redesign is warranted.

### FIND-002-4 — Catalog measurement sensitivity

**Authority** READ-1, READ-3, AC-P, prior remediation §3.

**Decision** CONFIRMED CLOSED.

`tests/integration/pg_principal_roles.rs:2047–2088` establishes both positive controls inside the one-binding and fifty-binding loop.

The access lookup produces captured PostgreSQL work. The actual tenant query against `bifrost.verification.results` produces exactly one Gate submission.

Both use the `catalog.request` instrumentation selected by the measurement owner. The response body is consumed, and captures are drained before measuring catalog requests.

`crates/wyrd/wyrd-testing/src/statements.rs:85–103,105–139` confirms that the capture observes SQLx events and Gate dispatch through the selected tracing scope.

| Measurement | One binding | Fifty bindings |
|---|---|---|
| Known SQL lookup | Observed | Observed |
| Known Oracle submission | 1 | 1 |
| Bearer catalog request | 1 | 1 |
| Cookie catalog request | 1 | 1 |
| Product SQL | 0 | 0 |
| Bifrost submissions | 0 | 0 |
| Authentication sequence | Exact baseline | Exact baseline |
| Grants | Unchanged | Unchanged |

Existing no-store, authenticated refusal, catalog metadata and cold/warm route assertions remain.

`console_permission_catalog` is recorded passing in 11.959s. The prior measurement sensitivity gap is closed.

### FIND-002-5 — Retained-review Oracle evidence

**Authority** DATA-1, PERF-2, AC-P, `acceptance.md:355–356`, prior remediation §4.

**Decision** REVISED, EVIDENCE_GAP.

The new journey materially improves coverage.

`tests/integration/pg_github_pull_requests.rs:3790–3996` uses the populated GitHub fixture, real SDK query, existing transport listener, statement capture and recording stall.

| Observation | Source assessment |
|---|---|
| Cold lookup | Positive `oracle_read_table_cut` observed. |
| Cold submission | Exactly one. |
| Authorized result | Two rows and first generation checked. |
| Table-only reader | Empty result. |
| Sibling-family reader | Empty result. |
| Card-only reader | `WYRD_PERMISSION_403_DENIED_RBAC`. |
| Connected warm query | Exact authentication prefix, no additional SQL, one submission. |
| Recording stall | Existing Scribe mechanism enters the stall before the reader runs. |
| Caller completion | SDK stream consumed before `held.release()`. |
| Exact retained membership | Incomplete assertion. |

Recorded results are `retained_review_warm_query_and_delayed_recording` passing in 5.988s and `console_transport_controls` passing in 5.256s.

**Concrete evidence gap**

The SQL selects `generation, execution_id` ordered by both fields. The reader at `pg_github_pull_requests.rs:3831–3857` checks only the row count and the first nonempty batch's first generation.

It never checks the selected execution IDs or the second row's generation.

A duplicated member, incorrect execution ID or wrong second generation could satisfy the current assertions. The separate retained-history journey verifies another fixture and cannot establish the exact result returned during this stall.

Additionally, the delayed query at lines 3985–3992 discards a prefix based on the authentication baseline length without comparing the prefix contents. The normal warm query performs the stronger comparison.

An independent focused source check confirmed both limitations.

**Smallest correction**

Compare the complete ordered result against the original review response's generation and accepted execution IDs using the existing `accepted` and `sorted` helpers at lines 2967–2980. Apply that comparison to cold, warm and delayed reads.

Compare the delayed SQL sequence directly with the authentication baseline before releasing the recording stall.

No production Oracle change is indicated.

### FIND-002-6 — Execution and repository-gate evidence

**Authority** RT-6, AC-1, `TESTING.md:91–107`, `acceptance.md:358`, prior remediation §§5–7.

**Decision** REVISED, EVIDENCE_GAP.

The previously missing functional journeys now have recorded outcomes. I verified the named selectors against their source owners.

#### Section 6.B

| Exact test name | Recorded outcome |
|---|---|
| `pg_browser_sessions::console_service_key_is_headless_only` | PASS, 5.272s |
| `pg_browser_sessions::persisted_api_key_browser_session_is_rejected` | PASS, 5.274s |
| `pg_browser_sessions::cli_login_propagates_unavailable_browser_session_store` | PASS, 6.027s |
| `pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence` | PASS, 10.371s |
| `pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` | PASS, 12.348s, LEAK reported |
| `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` | PASS, 13.239s |
| `pg_principal_roles::console_transport_controls` | PASS, 5.256s |
| `pg_browser_sessions::local_signup_is_tenant_bound_and_rate_limited` | PASS, 16.338s |
| `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership` | PASS, 16.618s |
| `pg_principal_roles::console_permission_catalog` | PASS, 11.959s |
| `pg_principal_roles::console_card_execution_split_and_revocation` | PASS, 14.836s |
| `pg_github_pull_requests::retained_review_warm_query_and_delayed_recording` | PASS, 5.988s |

The record accounts for twelve distinct passing selectors across the reported executions. The disclosed nextest process-handle leak remains a qualification. It does not independently establish a failed behavioral assertion.

#### Sections 6.C–6.F

| Section | Journey | Recorded outcome |
|---|---|---|
| C | Rust SDK `github_connection::pg_tests::connections_associate_only_after_github_confirms_them` | 1/1, 2.894s |
| D | `production-host.integration.test.ts` | 1/1, 10.99s |
| E | `pg_experiment_ui_e2e::experiment_ui_journey` | 1/1, four Chromium scenarios |
| F | `identity_ui_e2e::production_ui_bff_journey` | PASS |
| F | `identity_ui_e2e::usage_ui_journey` | PASS, 3/3 scenarios |
| F | `identity_ui_e2e::onboarding_ui_journey` | PASS, 12/12 scenarios |

The identity lane retains Keycloak, Dex, Mailpit, two BFF replicas and two Wyrd replicas.

`onboarding.integration.test.ts:510–514` checks the provider-returned public origin before forwarding its callback path and query to the fixture server. This matches the existing callback delivery mechanism in `identity_ui_e2e.rs:447–452`. It retains the provider exchange and callback validation.

#### Section 6.H

| Gate | Assessment |
|---|---|
| `mise run ui:check` | Recorded PASS |
| `mise run fmt:check` | Recorded PASS |
| Package-scoped Clippy | Recorded PASS |
| `mise run lints` | Prior result carried forward inadequately |
| Remediation `git diff --check` | Independently verified PASS |

The candidate changes three Rust integration test files.

`mise.toml:57–62` defines `mise run lints` as workspace Clippy with all features and all targets, followed by the shipped server binary at its own feature configuration.

The recorded package-scoped invocation does not exercise equivalent feature and target coverage. The earlier workspace run did not include these changed test sources.

`changes/implementation-execution.md:195–215` requires equivalent verification to preserve the relevant features and targets. An independent focused check confirmed that the substitution is insufficient.

The remediation record at TASK-002:169–197 also identifies the predecessor but omits an explicit tested corrected revision and complete reproducible invocation for the added focused test. The candidate identity supplied for review establishes the source under inspection. It does not independently identify the checkout used for every recorded execution.

**Smallest correction**

Run the mandatory workspace lint task against the corrected source. Record the tested revision, applicable exact invocations and final outcomes. Recover existing execution records where available.

## 3. Regression assessment

No additional production regression was validated within the twelve-file remediation delta.

The review covered the shared startup consumers, current browser-session owner, password and logout actions, switching, session enumeration, production-host fixture, Experiment users, onboarding callback, catalog probes and retained-review measurement path.

The remaining defects concern proof strength and mandatory execution evidence. They remain under their existing stable finding IDs.

## 4. Hot-path wait inventory

| Boundary | Added or moved wait | Disposition |
|---|---|---|
| Oracle parent-table classification | None | Existing in-memory classification and permission inspection. PERF-2. |
| Oracle plan visibility and profile recording | None | Existing owners retained. DATA-1, PERF-2. |
| Catalog grant compilation | None | Existing synchronous definitions and scope compilation. |
| Catalog cookie authorization | Existing route resolution | Existing authorization work and cold tenant resolution accounted for under READ-3. |
| Browser-session forwarding | None added | Existing Rust session resolution remains authoritative. |
| Scribe | None added or moved | Recording stall exists only in the test. |
| Object storage | None | Unchanged. |
| Vault | None | Unchanged. |

The remediation adds no production Rust wait. Exact runtime result verification remains open under FIND-002-5.

No benchmark was requested for this change. The repository instructions and `acceptance.md:356` exclude adding one to this review.
