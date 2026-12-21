# verdict.md — TASK-003B · task-003b-03

**Verdict: FIX_REQUIRED**

**13 of 19 prior findings closed.** Six remain open, and one independently validated regression was introduced by R2. No specification revision is required.

The remaining work is bounded to verification sensitivity and shared test-fixture ownership. No production authorization failure, cross-tenant disclosure, or new hot-path wait was established.

## 1. Immutable review record

| Input | Reviewed identity |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Pre-003B base | `2c090fced6a6d25ff7a3da063a720df83ddef85a` |
| R1 candidate | `ec66c47eff79ddb7cee9c2bc8954754a41145a95` |
| R2 candidate | `ef15446be649401dc9320cfa0e31c5d31d22421d` |
| Specification | `SPEC-platform-console`, approved revision 5 |
| Original task | `TASK-003B-single-owner-contracts-and-spa-cutover.md` |
| Prior verdict | `review/task-003b-02/verdict.md` |

Both earlier commits are ancestors of R2. HEAD remained unchanged throughout review.

The remediation diff covers 30 files, with 2,099 insertions and 563 deletions. The cumulative candidate remained available for tracing affected dependencies and displaced assertions.

Uncommitted architecture edits, the Rust build-cycle plan and the verification-engine packet were excluded.

### Maintainer approvals honored

- Rocky Linux 9 runtime execution remains deferred to CI.
- The official Debian development-profile image `sha256:bc5c008f1550d7346cff5930485f6bd9c194ff34013d78fcbd40fa2c2e7a75f9` is credited.
- 02 does not require a type-only change to alter runtime JavaScript bytes.
- 06 is nonblocking and has been consolidated.
- 07 and 17 were evaluated against the demonstrated syntax classes only.
- 15 accepts the shared development launcher, aligned documentation and supplied dual-origin Chromium evidence.

**05, 19 and 22 remain closed.** No rediscovery pass was performed over unaffected TASK-003B code.

## 2. Authority and independence

The review applied the approved specification, original task, acceptance ledger, prior verdict and embedded R2 remediation task, repository instructions, applicable architecture, testing guidance, maintainer style and review workflow.

### Independent assignments

| Reviewer | Assignment |
|---|---|
| `ponytail-rev` | All 19 closure decisions, R2 diff, affected consumers and final reconciliation |
| `domain-rev` | Browser identity, tenant isolation, displaced server assertions, SDK/MCP and Experiment evidence |
| `system-rev` | Installation, Kind, image inventory, Rocky aggregation and compiler provisioning |
| `focused-rev` | Independent validation of 02 timestamp precision |
| `settling-validation` | Independent validation of 10 browser measurement settlement |
| `fixture-validation` | Independent validation of newly introduced login-fixture duplication |

All selected reviewers returned reports. The additional specialists address the material changes to identity evidence and deployment enforcement. Separate broad architecture and repository rediscovery reviews were unnecessary under the bounded remediation authorization.

The validator reconciled the differing initial assessments of 10 against the actual navigation mechanism and Playwright load-state behavior.

## 3. Prior finding closure

| Disposition | FIND-003B IDs |
|---|---|
| **Closed — 13** | 01, 03, 04, 06, 07, 08, 11, 13, 15, 16, 17, 18, 21 |
| **Open — 6** | 02, 09, 10, 12, 14, 20 |
| **New — 1** | 23 |
| **Previously closed, untouched** | 05, 19, 22 |

## 4. Reconciled acceptance coverage matrix

All IDs below use the `FIND-003B-` prefix.

| ID | Requirement and reviewed evidence | Result |
|---|---|---|
| 01 | TASK 262–275, 318–327. `Lowering.require`, `fresh` and input-copy checks enforce synthesized-name ownership. Both audiences exercise indirect `RegisteredCard` collisions. | **PASS** |
| 02 | TASK 318–330, 687–696. Mutated projection survives stale refusal, TypeScript consumption, Vite rebuild and serving. The timestamp comparison lacks nanosecond precision. | **FAIL** |
| 03 | RT-4, READ-2. `http.ts:143–207,356–397` and `contracts.test.ts:243–273` validate consumed collections and prove non-retryable malformed responses. | **PASS** |
| 04 | Shared problem ownership. `TenantLayout.tsx:231` removes the fabricated server code. Existing server-code handling remains intact. | **PASS** |
| 06 | `tests/support/browser.ts:127` owns reset-code extraction for both journeys. Nonblocking waiver honored. | **PASS** |
| 07 | Browser dependency boundary. `boundaries.test.ts:499–508` covers resolved callable exports and response-text decoding. Supplied negative controls credited. | **PASS** |
| 08 | TASK 496–502. `identity_ui_e2e.rs:1385–1422,2513–2537` isolates family filters under simultaneous conflicting variables. | **PASS** |
| 09 | RT-4, acceptance 398. The revoked-switch observer does not survive document replacement and can report an empty result without observing the destination. | **FAIL** |
| 10 | Specification 199, acceptance 395. All three zero-read counters exist. The same-document navigation can satisfy a previously reached idle state before resulting requests settle. | **FAIL** |
| 11 | Acceptance 456–460. `production-auth.integration.test.ts:463–475,647–675` checks Chromium’s actual session and isolates each provider switch with destination and authenticated-shell observations. | **PASS** |
| 12 | Acceptance 342, 373. Typed previews, attachment refusal coverage, real-cookie cancellation and ordered generation-scoped membership are credited. Cancellation resolution and dispatch counts remain unmeasured. | **FAIL** |
| 13 | Acceptance 502. `mcp.rs:755–764,823–845,880–915` checks successful termination, three rows and precise RBAC refusal. Both cancellation executions are recorded. | **PASS** |
| 14 | Acceptance 429–432. Exact seeded text, populated and empty results and expanded HTTP coverage are credited. Native-table refusals still admit unrelated errors and incomplete disclosure checks. | **FAIL** |
| 15 | RT-3, TASK 423. Callback documentation matches `WYRD_PUBLIC_URL`. Dual-origin Chromium evidence and the six-combination waiver are accepted. | **PASS** |
| 16 | TASK 408, 417–421, 707–715. Complete revised local-development lane recorded, including installation, interruption, restart, saved configuration and shutdown. | **PASS** |
| 17 | TASK 419–421, 669–681. Shared `spa_manifest.rs` serves build, runtime, launcher and CLI consumers. Both bounded invalid forms are covered. | **PASS** |
| 18 | RT-3. Live Kind execution establishes both roles, native TLS, peer mTLS, HPA scaling and actual SDK reads on the new Oracle. | **PASS** |
| 20 | RT-1/3, TASK 723. Rocky setup, aggregation, PID counting and ordinary filesystem controls are credible. The delivered Docker volume can escape inventory. | **FAIL** |
| 21 | TASK 327, 452–462. `mise.toml:2103` provisions frozen UI dependencies before compiler consumption. Clean-worktree verification is credited. | **PASS** |

## 5. Validated findings

### FIND-003B-02 · EVIDENCE_GAP · CONFIRMED

**Authority** — TASK-003B lines 318–330 and 687–696, prior verdict lines 247–257, approved waiver.

**Location** — `scripts/checks/verify-spa-rebuild.sh:130,144`.

The script compares timestamps using `stat -c %Y.%N`.

Independent execution established that GNU `stat` produces a value such as:

```text
1797878866.'scripts/checks/verify-spa-rebuild.sh'
```

`%Y` supplies whole seconds and `%N` supplies the quoted filename. Neither records fractional modification time.

Regeneration can therefore change the timestamp within the same second while preserving bytes and still pass both comparisons.

`scripts/test_gen_ts_types.py:387–402` measures nanoseconds for the unchanged bundle. It does not establish the required observation on this mutated projection.

**Correction.** Compare `contracts_path.stat().st_mtime_ns` before and after regeneration using the existing Python machinery. Preserve SHA-256, stale refusal, consumer compilation, rebuild and embedded-serving assertions.

Rerun `mise run verify:spa-rebuild` on the committed correction.

The supplied final-commit execution is credited for every other observation. No generator implementation defect was established.

### FIND-003B-09 · EVIDENCE_GAP · CONFIRMED

**Authority** — RT-4 and acceptance line 398.

**Locations** — `account.integration.test.ts:2421–2451`, `AccountPage.tsx:253,259`.

The observer is installed through `page.evaluate` in the source workspace document. The switch uses `location.assign`, replacing that document.

The destination loses the observer. The assertion also excludes login and treats a missing observation record as an empty array.

A destination that briefly renders protected workspace content before redirecting to login can therefore pass.

**Correction.** Reuse the document-start observation pattern at `account.integration.test.ts:1040–1078`. Arm the destination before its scripts execute, retain observations across replacement and verify that observation actually ran through login.

Preserve the existing single-selection lookup and source-tab assertions.

### FIND-003B-10 · EVIDENCE_GAP · CONFIRMED

**Authority** — Specification line 199, TASK-003B line 536 and acceptance line 395.

**Locations** — `account.integration.test.ts:2277–2289`, `AccountPage.tsx:492`, `tests/support/recorder.ts:185–222`.

R2 correctly checks product, selected-session and enumeration reads. The remaining issue is the measurement endpoint.

Newest return uses a same-document TanStack `Link`. Playwright’s [`waitForLoadState`](https://playwright.dev/docs/api/class-page#page-wait-for-load-state) can resolve immediately when the current document has already reached the requested state. Independent inspection of the installed Playwright implementation confirmed this behavior.

A delayed redundant session lookup after cached rendering can escape the assertions.

**Correction.** Use the existing recorder’s `waitForSettled()` after newest return and before checking all three zero counters.

Preserve the independent 51-key oracle, 50+1 pagination, actual cursor and separate 55-row journey.

### FIND-003B-12 · EVIDENCE_GAP · CONFIRMED

**Authority** — TASK-003B lines 352, 525–542 and 729, acceptance lines 342 and 373, prior verdict lines 385–406.

**Location** — `pg_browser_sessions.rs:4045–4105`.

R2 exercises the same authenticated tenant-A cookie across both Origins and verifies the expected refusal and durable execution states.

Those outcomes cannot distinguish an unnecessary session resolution before Origin refusal or duplicate cancellation dispatch.

The displaced assertion requires both observations.

| Trigger | Session resolutions | Cancellation dispatches | Durable outcome |
|---|---:|---:|---|
| Foreign Origin | 0 | 0 | `pending` |
| Same Origin | 1 | 1 | `cancelled` |

**Correction.** Scope existing session-validation capture and cancellation-owner observations to each POST independently. Exclude the subsequent execution-status reads from those measurements.

The typed Card previews, download assertions, refusal variants and four-column generation-scoped membership continuation at `pg_github_pull_requests.rs:3535–3594` are accepted.

### FIND-003B-14 · EVIDENCE_GAP · CONFIRMED

**Authority** — TASK-003B lines 525 and 542, acceptance lines 429–432.

**Locations** — `pg_experiment_ui_e2e.rs:1155–1174,1275,1377–1385,1494–1502`.

The two cross-tenant native-table assertions accept any 400, 403 or 404. An unrelated malformed-query response can satisfy that condition without exercising tenant concealment.

The disclosure helpers inspect Run names and text content but omit seeded analytical values such as `alpha-0000` and `beta-secret-0000`. The denied native query checks its code without establishing the absence of those values.

The existing contract provides a precise reference through `wyrd-spec/src/vala/error.rs:447–458` and foreign-versus-unknown table behavior in `oracle/distributed.rs:6760–6782`.

**Correction.** Require the established foreign-table concealment result, including the applicable `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` classification. Inspect refused native responses for the protected seeded values in both directions and under the denied principal.

Preserve the exact populated-table, empty-table, preview, download and HTTP refusal observations.

No production disclosure was demonstrated.

### FIND-003B-20 · INCORRECT · CONFIRMED

**Authority** — RT-1/3, TASK-003B line 723 and prior verdict lines 524–530.

**Locations** — `scripts/server/startup-common.sh:238–257`, both official Dockerfiles at line 31.

The inventory now scans `/` without a depth limit and propagates scanner failures. Both official image definitions also declare `/var/lib/wyrd` as a Docker volume.

[Docker initializes declared volumes from image contents](https://docs.docker.com/reference/dockerfile/#volume). The [`find -xdev` option](https://man7.org/linux/man-pages/man1/find.1.html) prevents traversal into a different filesystem.

A prohibited addon delivered under `/var/lib/wyrd/storage` can consequently escape inspection when Docker mounts that volume on another device.

**Correction.** Include `/var/lib/wyrd` as an explicit additional inventory root while preserving fail-closed traversal. Exercise an image containing a prohibited nested artifact in that volume.

The following R2 corrections are accepted:

- Rocky runner dependency provisioning.
- Direct `build-rocky-bundle` aggregation.
- Selected-build failure and legitimate skip handling.
- Actual server PID counting and permitted Monty child topology.
- Deep ordinary-root artifact rejection and scanner-error propagation.

No evidence establishes that either current image actually contains a prohibited addon. Rocky runtime execution remains deferred.

### FIND-003B-23 · DRIFT · CONFIRMED — new R2 finding

**Authority** — TASK-003B lines 73 and 669–681, prior remediation requirement at line 404.

**Location** — `pg_browser_sessions.rs:3797–3818`.

R2 introduces another positive password-login workflow and session-cookie parser despite the existing owner in `wyrd-testing/src/human_login.rs:42–81`.

The new parser accepts an empty tenant session-cookie value. Tenant B’s subsequent use at lines 3993–4005 expects 401, so a cleared cookie can satisfy both wrong-workspace refusal assertions.

This finding is material because it weakens the test’s ability to distinguish a valid wrong-workspace credential from an absent usable credential.

**Correction.** Reuse `post_password_login` and `tenant_session_cookie` from `wyrd_testing::human_login`. The compatible caller at `identity_ui_e2e.rs:1096–1121` demonstrates the intended use.

Preserve tenant provisioning, the exact successful-login assertion and raw negative requests. Consolidate this correction with 12.

## 6. Verification and regression assessment

The supplied R2 executions are credited wherever their assertions establish the required behavior.

| Verification | Assessment |
|---|---|
| Final-commit SPA rebuild | Credited except nanosecond timestamp observation |
| Codegen, clean installation, UI, documentation, TypeScript and CI selection | Credited |
| Rust clippy, SPA and launcher tests | Credited |
| Six migrated PostgreSQL journeys | Execution credited, assertion gaps retained under 12, 14 and 23 |
| Chromium Board and identity suites | Execution credited, measurement gaps retained under 09 and 10 |
| Full local-development journey | Credited |
| Debian startup and container journeys | Credited within demonstrated inventory coverage |
| Live Kind journey | Credited under equivalent verification |
| Rocky runtime | Approved CI deferral |

Independent review additionally exercised timestamp formatting, required-job aggregation and scanner failure propagation.

The read-only environment prevented independent build, PostgreSQL, browser, container and Kind suite reruns.

`git diff --check ec66c47ef ef15446be` reports trailing whitespace in the committed prior verdict at lines 89–90. The check passes with review outputs excluded. This creates no additional product finding.

### Lost or weakened assertions

No additional displaced product assertion loss was established beyond the retained evidence gaps. The newly duplicated login fixture weakens credential validity under 23.

The retired Kind metric is no longer asserted. The actual trusted SDK traffic, returned rows, Oracle isolation and scaling observations remain credible for 18.

### Hot-path assessment

| Added or moved wait | R2 result |
|---|---|
| PostgreSQL | None |
| Scribe | None |
| Object storage | None |
| Vault | None |

R2 introduces no identified production hot-path wait. No benchmark is required for this bounded review.

## 7. Convergence assessment

R2 substantially closes the original remediation scope.

| Category | Findings |
|---|---|
| Incomplete verification corrections | 02, 09, 10, 12, 14 |
| Incomplete inventory enforcement | 20 |
| Fix-induced fixture duplication | 23 |
| Newly discovered unrelated original defects | None |
| Expanded product expectations | None |

The dominant remaining problem is assertion sensitivity. The relevant journeys execute successfully but still permit specific violations of their existing acceptance conditions.

No architectural redesign, specification amendment, fresh TASK-003B audit or additional syntax exploration is warranted.

---

# TASK-003B-R3-close-observation-gaps.md

**Specification:** `SPEC-platform-console`, revision 5
**Original task:** `TASK-003B-single-owner-contracts-and-spa-cutover.md`
**Implementation base:** `ef15446be649401dc9320cfa0e31c5d31d22421d`
**Findings:** `FIND-003B-02`, `09`, `10`, `12`, `14`, `20`, `23`

## Outcome

Make the existing verification distinguish each demonstrated failure from the intended successful behavior. Preserve the accepted R2 implementation and evidence.

## Bounded correction sequence

| Step | Findings | Existing owner and required observation |
|---|---|---|
| 1 | 02 | `verify-spa-rebuild.sh` measures actual nanosecond timestamp stability alongside SHA-256 on the mutated projection. |
| 2 | 09, 10 | Account Chromium journeys observe destination content from document start and use recorder settlement before zero-read assertions. |
| 3 | 12, 23 | Shared human-login fixtures establish valid tenant credentials. Cancellation observations distinguish zero/zero from one/one at the actual server owners. |
| 4 | 14 | Experiment native-query refusals establish the intended problem classification and exclude protected seeded values. |
| 5 | 20 | Official image inventory traverses the declared data volume and rejects a prohibited nested artifact there. |
| 6 | All seven | Update the evidence record only for observations established by the corrected candidate. |

The validated findings above supply the exact scenarios, locations and correction boundaries.

## Required verification

Run the affected existing selections through `mise`.

```bash
mise run fmt:check
mise run verify:spa-rebuild
mise run ui:check
mise run test:board:ui
```

Run and record the exact nextest selections and executed counts for:

- `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`
- `pg_experiment_ui_e2e::experiment_ui_journey`

Exercise the corrected inventory against the approved Debian image or an identified equivalent candidate image.

```bash
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup
```

Record the additional declared-volume negative control. Retain the existing duplicate-process, deep-root artifact and scanner-failure controls.

Preserve the approved Rocky CI deferral and all other existing waivers.

## Exclusions

- Do not reopen accepted findings or unrelated TASK-003B behavior.
- Do not change production authorization, tenant concealment or cancellation semantics solely to satisfy evidence gaps.
- Do not introduce another browser recorder, login fixture or inventory workflow.
- Do not expand the parser or AST syntax search.
- Do not introduce new benchmark, migration or deployment requirements.

---

## Final disposition

**FIX_REQUIRED — seven bounded corrections remain.**

| Artifact | Intended path |
|---|---|
| Verdict | `changes/active/platform-console/review/task-003b-03/verdict.md` |
| Validation record | `changes/active/platform-console/review/task-003b-03/findings-validation.md` |
| Remediation | `changes/active/platform-console/review/task-003b-03/TASK-003B-R3-close-observation-gaps.md` |

Returned inline as requested. The read-only workspace prevented writing these files. The candidate remains unchanged.
