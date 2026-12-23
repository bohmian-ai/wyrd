# VORTEX-MERGE-01 — Independent findings validation

**Reviewer** `ponytail-rev`  
**Candidate** `WORKING_TREE` on `spike/platform-console`  
**Date** 2026-12-20  
**Disposition** `SPEC_REVISION_REQUIRED` with independently actionable remediation

## 1. Subject and validation method

The repository is `/home/thorrester/orca/workspaces/wyrd/platform-con`.

| Identity | Verified value |
|---|---|
| Console A, `HEAD` | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming Vortex, `MERGE_HEAD` | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| SHA-256 of `git diff HEAD` | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| SHA-256 of `git diff MERGE_HEAD` | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |
| Unmerged paths | None |

All three supplied untracked source checksums matched. Both cumulative diff checksums remained unchanged at the end of validation.

I compared the working tree with both parent objects, following moved implementations back into A's `crates/vala/vala-bifrost-redux` where necessary. I inspected committed sibling dependency objects, the active plan, console revision 5, publication approval, architecture owners, repository rules, existing acceptance records and all four discovery reports.

This was a read-only review. No candidate source, index, database or dependency checkout was modified. I did not execute tests, rebuild the workspace or apply migrations.

For the provenance below, **A** means console `HEAD`, **V** means incoming `MERGE_HEAD`, and **W** means the reviewed working tree. An inherited defect is retained only where the current integration changes or must preserve the affected contract. Future console delivery obligations do not automatically become merge remediation.

## 2. Complete proposal disposition

| Proposal | Decision | Retained finding | Independent conclusion |
|---|---|---|---|
| BEH-01 | REVISED | FIND-VMERGE-01 | A genuinely requires the newer Arrow API. W preserves A's revision but violates the explicit incoming revision. The conflict requires a bounded maintainer decision. |
| BEH-02 | CONFIRMED | FIND-VMERGE-02 | Eight registry resolutions occur in neither parent. No required constraint change was established for this unrelated dependency closure. |
| BEH-03 | REVISED | FIND-VMERGE-03 | Three required files are untracked. The 119 unstaged tracked paths are part of the pinned review subject, so their unstaged status alone is not a source defect. |
| BEH-04 | REVISED | FIND-VMERGE-04 | Isolated locked resolution, production build and metadata comparison remain open. Final ancestry requires the later authorized merge commit. |
| BEH-05 | CONFIRMED | FIND-VMERGE-05 | W replaces eleven frozen incoming baselines with modified file contents. The gate explicitly prohibits that operation. |
| BEH-06 | REVISED | FIND-VMERGE-06 | W correctly disables automatic cleanup. Its new default-case journey overrides the very field it claims to test. |
| BEH-07 | CONFIRMED | FIND-VMERGE-07 | The added SQL test and inherited Forge tests do not establish the complete §2.5 deployment and catalog-writer obligations. |
| BEH-08 | REVISED | FIND-VMERGE-08 | W takes V's timeout expectation and drops A's successful plain-EXPLAIN assertion. Both parents already contain planning footer access. A new production wait is unproven. |
| BEH-09 | CONFIRMED | FIND-VMERGE-09 | W retains V's weaker folding assertions and loses two deterministic assertions present in A. |
| BEH-10 | REVISED | FIND-VMERGE-10 | The reported 510/513 result lacks failing-case and cause correspondence. The three named console cases are plausible candidates only. |
| BEH-11 | CONFIRMED | FIND-VMERGE-10 | The reported server selection excludes required cold/warm controls and does not establish the complete console regression selections. |
| BEH-12 | CONFIRMED | FIND-VMERGE-11 | W drops existing A rustdoc during movement and introduces a malformed Scribe constructor description. |
| INV-01 | REVISED | FIND-VMERGE-12 | A already contains the direct-publication retirement problem. W carries it through changed recovery and usage owners. Recovery is an explicit integration boundary. |
| INV-02 | CONFIRMED | FIND-VMERGE-13 | Neither parent exempts usage deliveries from full-budget refusal. W introduces the exception and changes the test to require it. |
| INV-03 | CONFIRMED | FIND-VMERGE-14 | V contains the specialized early return. W adds a standard output counter and Oracle consumption without settling that branch. |
| INV-04 | REVISED | FIND-VMERGE-15 | The full preparation traversal exists in A and is absent from V. W ports it into the extracted ingestion owner despite the governing append-traversal restriction. |
| INV-05 | REJECTED | — | The hourly representation and loss of intra-hour detail already exist in A. The exact delivery-time correction is explicitly assigned to TASK-009. This merge has not newly removed that information. |
| INV-06 | CONFIRMED | FIND-VMERGE-10 | Runtime, cost, recovery and statement-capture execution evidence must match the integrated source and dependency identity. |
| INV-07 | REVISED | FIND-VMERGE-01 | Same dependency contradiction as BEH-01. Restoring the incoming revision alone breaks A's experiment client. |
| DOM-01 | CONFIRMED | FIND-VMERGE-07 | Removing functions and a ledger row from a current database does not demonstrate an actual A upgrade. The pre-existing idempotence case can silently skip. |
| DOM-02 | CONFIRMED | FIND-VMERGE-07 | The proposed stale version is newer than the only seeded version. Initial persisted pointers are not independently observed. |
| DOM-03 | CONFIRMED | FIND-VMERGE-07 | The added sleep cannot prove pre-expiry contention. The inherited Forge observation also lacks a positive pre-expiry clock assertion. |
| AUTH-01 | CONFIRMED | FIND-VMERGE-16 | V already bypasses revalidation for settled frames. W imports that behavior and regresses A's separately released stream protection. |
| AUTH-02 | CONFIRMED | FIND-VMERGE-17 | Both stale-snapshot substitutions come from V. A has neither fallback. W imports them into the merged authority owner. |
| AUTH-03 | REVISED | FIND-VMERGE-18 | Subject-only admission predates the merge in both parents. W retains it across the changed dispatch and authority fast paths, which must preserve current delegated authority. |
| AUTH-04 | CONFIRMED | FIND-VMERGE-10 | Earlier TASK-002 evidence cannot establish the changed authorization, tenant-routing and denial behavior on W. |

**Reconciliation:** 26 proposals reviewed, 25 retained or revised into 18 distinct findings, one rejected.

## 3. Retained findings

### FIND-VMERGE-01 — Conflicting Arrow dependency requirements

**Classification** `VIOLATION` with a required contract decision  
**Sources** BEH-01, INV-07  
**Authority** HANDOFF Step 1, build plan §§2.4 and 11  
**Provenance** W combines V's local Git URL with A's newer revision.

A's `Cargo.toml:369` selects `f45d930c50c2513d5a2245cea46b826230536240`. V's `Cargo.toml:366` selects `9924758fdc4d94e7bf12d4de99f01d623a28fcba`. W's `Cargo.toml:377` and twenty Arrow-family lock entries select the former.

A and W have byte-identical `crates/shared/wyrd-client/src/experiments/table.rs`. The module is included by `experiments/mod.rs`. Its import at line 11 and `cast_batch` at line 238 require `ConversionOptions` and `cast_with_conversion_options`.

The committed Arrow source at `9924758fdc4d` lacks those exports. The later object's `arrow-cast/src/cast/mod.rs:648,708` provides them. The earlier revision cannot compile this unchanged client.

The exact incoming pin and the unchanged console conversion implementation consequently cannot both be delivered as written. The local-source approval does not independently authorize a different revision.

**Correction boundary.** Obtain a bounded amendment approving the later Arrow object, or an explicit decision to preserve the earlier object with an equivalent conversion implementation. I recommend approving the later committed object because it preserves A's existing conversion owner and avoids duplicating Arrow's casting policy. Require the conversion regression, relevant upload journeys and complete dependency verification under the chosen revision. An ordinary permissive cast is insufficient.

### FIND-VMERGE-02 — Unrelated registry dependency changes

**Classification** `INCORRECT`  
**Source** BEH-02  
**Authority** Build plan §2.4 step 4  
**Provenance** W-only resolution changes.

The parent and candidate lockfiles contain the following versions.

| Package | A | V | W |
|---|---|---|---|
| arrayvec | 0.7.8 | 0.7.8 | 0.7.9 |
| kurbo | 0.13.1 | absent | 0.13.2 |
| moxcms | 0.8.1 | absent | 0.8.2 |
| pic-scale | 0.7.15 | absent | 0.7.17 |
| pxfm | 0.1.30 | absent | 0.2.2 |
| smallvec | 1.15.2 | 1.15.2 | 1.16.7 |
| zune-core | 0.5.4 | absent | 0.5.5 |
| zune-jpeg | 0.5.15 | absent | 0.5.17 |

Locations are `Cargo.lock:304,5585,6216,7255,7664,9233,13865,13871`.

These changes introduce unrelated resolution differences into the integrated baseline. No evidence establishes a necessary incompatible constraint for them.

**Correction boundary.** Restore compatible parent resolutions through Cargo. For any unavoidable difference, identify the exact dependency constraint and resulting minimum closure. Regenerate the existing Hakari projection and compare the resolved inventory.

### FIND-VMERGE-03 — Required extracted source is outside the tracked deliverable

**Classification** `MISSING`  
**Source** BEH-03  
**Authority** Build plan §§2.1, 2.4  
**Provenance** New W module paths, absent from both parents at those paths.

| Untracked source | Consumer |
|---|---|
| `crates/vala/bifrost-oracle/src/oracle/live/tests.rs` | `oracle/live.rs:1349` |
| `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` | `oracle/profile.rs:876` |
| `crates/vala/bifrost-storage/src/tables/expiration_tests.rs` | `tables/mod.rs:1418` |

An index-only export omits the production profile module and two test modules. The working tree itself contains them, and their hashes are part of this review. The 119 unstaged tracked paths do not invalidate that working-tree identity.

**Correction boundary.** Include all three files in the tracked candidate before final isolated verification and eventual commit. Compare the intended integration inventory with the tested source. Do not commit during remediation without authorization.

### FIND-VMERGE-04 — Isolated dependency and production-build proof is missing

**Classification** `EVIDENCE_GAP`  
**Source** BEH-04  
**Authority** Build plan §2.4 step 4 and §10.2  
**Provenance** Integrated candidate obligation.

The six sibling repositories contain the relevant committed objects. The nested `iceberg-compaction` manifest uses the four expected local Iceberg declarations. Object availability does not establish that a clean candidate resolves and builds successfully.

No matching isolated locked fetch, fresh-target server build or full Cargo metadata comparison was supplied. `changes/active/platform-console/results/build-timings/` contains no corresponding candidate record.

**Correction boundary.** Verify the complete corrected source materialization in an isolated checkout using the repository's target configuration. Record the locked fetch, §10.2 production build, resolved URLs, full revisions, relevant feature selections and deterministic build checks.

Both parent commits are currently present in the open merge. Their ancestor checks belong to the authorized integrated commit and are excluded from this pre-commit defect.

### FIND-VMERGE-05 — Eleven frozen file-size exemptions were rewritten

**Classification** `VIOLATION`  
**Source** BEH-05  
**Authority** AGENTS testing rules, build plan §2.4 step 5, `mise.toml:885–898,1019–1026`  
**Provenance** W changes V's explicit frozen baselines. A did not govern these extracted paths with that same list.

The incoming file contents match their frozen SHA-256 values. W changes both their contents and exemptions.

| Owner | V lines | W lines |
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

The gate freezes exact path, line count and digest. Its failure message requires changed oversized files to meet the 2,500-line limit and lose their exemptions. Updating the digest defeats that check even when a file shrinks.

**Correction boundary.** Restore the incoming baseline for genuinely unchanged files. For modified owners, preserve the integrated behavior while satisfying the existing ceiling and retiring the applicable exemption. A different governance rule requires a separate explicit decision.

### FIND-VMERGE-06 — The disabled-default journey overrides the configuration under test

**Classification** `EVIDENCE_GAP`  
**Source** BEH-06  
**Authority** HANDOFF Step 1, build plan §2.5, OC-3  
**Provenance** W introduces the disabled-default configuration and paired journey. V exercised automatic cleanup under its default.

`bifrost-forge/src/forge/compact.rs:171,207` defines the flag and sets it false. `forge/gc.rs:652` gates scheduling. Current production wiring satisfies the requested disabled state.

`bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:1847–1858` explicitly supplies `enable_bulk_orphan_gc` for both cases. Consequently the assertions at `2022–2040` would continue passing if production changed its default to true.

**Correction boundary.** Leave the flag untouched in the default case. Preserve the opt-in control, actual scheduler trigger, aged-object observation and protection of young and referenced objects.

### FIND-VMERGE-07 — Publication deployment and catalog-writer proof is incomplete

**Classification** `EVIDENCE_GAP`  
**Sources** BEH-07, DOM-01, DOM-02, DOM-03  
**Authority** Build plan §2.5, OC-3  
**Provenance** V supplies the approved migration and publication mechanism. W adds the incomplete upgrade and fence test. Both parents contain the earlier skippable idempotence test.

The migration blob is exactly `5a45bcca620575043a02c4ddbce99be3f69b94a3`. It is the only added migration relative to A. The SQL implements maintenance-first locking, a subsequent PostgreSQL-time decision, current-version comparison and pointer fencing. `vala-sql/src/queries/olap_catalog.rs:238–261` issues the two statements on one tenant transaction.

The following proof gaps remain.

1. **Deployment histories.** `vala-sql/tests/integration/pg_migration.rs:21–23` can return when configuration is absent. Lines `239–273` remove functions and a ledger entry from an already migrated database. No demonstrated empty installation or actual A-to-W upgrade accompanies the candidate.
2. **Production writer.** The new test calls `publish_snapshot` directly. `bifrost-storage/src/catalog/bifrost_catalog.rs:1064–1110` additionally writes staged metadata, derives the published location, obtains the tenant connection and handles the outcome. The required end-to-end observations through that writer remain incomplete.
3. **Stale definition.** `pg_migration.rs:375–387,429–448` seeds version 1 and supplies version 2. A writer carrying an obsolete version after a newer definition becomes current is not exercised. Initial persisted pointers for both tenants are also unobserved.
4. **Deadline and ordering.** `pg_migration.rs:471–526` sleeps 300 ms against a 150 ms deadline without observing entry into the wait. The inherited Forge case at `orphan_cleanup.rs:2771–2797` observes a blocked backend and subsequent expiry but accepts an already-expired first clock observation. Neither establishes the full required ordering under contention.

**Correction boundary.** Preserve the approved migration verbatim. Use repository PostgreSQL and the existing writer and fixture owners. Demonstrate both deployment histories, independently read both tenants' pointers, exercise real obsolete-version and stale-location conflicts, observe pre-expiry contention and post-wait expiry, and establish the maintenance-before-table order.

### FIND-VMERGE-08 — Plain EXPLAIN acceptance changed without reconciling parent behavior

**Classification** `EVIDENCE_GAP`  
**Source** BEH-08  
**Authority** Build plan §11, `architecture/bifrost-design.md:1945–1954`, AGENTS testing rules  
**Provenance** W adopts V's all-statements timeout expectation while retaining A's contrary test documentation.

A's `wyrd-testing/tests/bifrost/oracle/published.rs:392–401` explicitly requires successful plain explanation with storage stalled. W removes that branch and requires a timeout through the common path at `392–409`. V already used that timeout expectation.

Both A's former `oracle/exec.rs:2346,2505` and W's `oracle/exec/provider.rs:582–631,741` contain planning-time footer access. The architecture distinguishes planning from execution. It does not expressly guarantee that every cold planning operation is free of metadata reads.

The source therefore establishes loss of an A assertion and contradictory documentation. It does not establish that the merge first introduced the footer wait or that A's assertion passed on the pinned starting revision.

**Correction boundary.** Establish the actual A and integrated behavior with the same cold fixture and real storage-stall observation. Preserve A's supported successful behavior where established. If the A assertion was already inconsistent with the governed planning mechanism, record that evidence and align the journey documentation and assertions with the governing contract. Keep SELECT and ANALYZE cancellation and deadline coverage.

### FIND-VMERGE-09 — Deterministic Oracle profile assertions were lost

**Classification** `REGRESSION`  
**Source** BEH-09  
**Authority** Build plan §§2.4 and 11, AGENTS testing rules  
**Provenance** W retains V's profile folding test unchanged and omits A's stronger checks.

A's former `oracle/profile.rs:780–811` sets five microseconds and one retry, then requires exactly 5,000 nanoseconds and one selection retry. W's `oracle/profile/tests.rs:17–55` uses elapsed time and checks only the duration variant. The production retry event still exists at `oracle/profile.rs:1464`.

The executed empty-filter and operator-compute assertions remain. A broken unit conversion or missing retry emission can escape the current test.

**Correction boundary.** Restore deterministic duration and retry observations in the existing folding test while preserving V's executed-operator assertions.

### FIND-VMERGE-10 — Integrated runtime and regression evidence is insufficient

**Classification** `EVIDENCE_GAP`  
**Sources** BEH-10, BEH-11, INV-06, AUTH-04  
**Authority** HANDOFF Step 1 and known exceptions, build plan §§2.4 and 11, accepted TASK-001–003 selections  
**Provenance** Evidence obligation specific to the combined candidate.

The reported 510/513 journeys, 23/23 fast cost cases, server counts and browser totals are incomplete acceptance evidence. The matching test names, exact selectors, features, dependency identity, failed assertions and aggregate exits were not available for independent reconciliation.

`mise.toml:558` selects the Bifrost server modules but excludes `pg_verification_routes` and `pg_principal_roles`. Their probes at `pg_verification_routes.rs:1890–1956` and `pg_principal_roles.rs:3563–3647` distinguish a real cold lookup from prohibited warm statements.

A already contains `console_ambiguous_publication`, `console_capacity_is_not_history` and `console_storage_lifetime`. Their existence does not establish the identity or cause of the three reported failures. `acceptance.md:253,322` separately records unresolved recovery observations. W also changes outbox settlement and retry expectations.

The Board exceptions require the two exact historical cases, unchanged causes, real fixtures, complete teardown and a visible nonzero aggregate exit. Earlier TASK-002 and TASK-003 results address different source identities.

**Correction boundary.** Supply candidate-bound execution evidence for the prescribed Bifrost gates and affected console, transport, identity, security, lifecycle, recovery, usage and browser selections. Reconcile actual assertions and selected cases against both parents, including changed gateway retry counts, denial reasons, pruning observations and MCP dispatch. Identify every failure precisely. No additional benchmark or repeated compilation timing is required.

### FIND-VMERGE-11 — Required documentation was lost during extraction

**Classification** `VIOLATION`  
**Source** BEH-12  
**Authority** AGENTS Code rules, `agent_docs/rust.md`  
**Provenance** W moves documented A helpers into new locations and removes their documentation. W also combines incomplete constructor descriptions.

A's former `oracle/profile.rs` documents the graph traversal, coverage, subtree sizing and bounded formatting helpers. W's `oracle/profile/document.rs:299,308,364,391,397,405,482,492,531` omits corresponding documentation.

A's `oracle/mod.rs:4886–4891` includes the error contract for `restrict_service_population`. W's `oracle/plan_and_helpers.rs:1197–1204` drops it. W's `bifrost-ingest/src/scribe/mod.rs:1216–1222` joins two unrelated documentation fragments.

**Correction boundary.** Restore the applicable existing descriptions and error conditions at their current owners. Complete the changed constructor description and check materially changed Rust items for the same mandatory rule.

### FIND-VMERGE-12 — Direct-publication recovery can discard pending usage

**Classification** `INCORRECT`  
**Source** INV-01  
**Authority** Build plan §§2.4 and 11, `architecture/bifrost-design.md:1373–1382`  
**Provenance** A already combines the direct-claim reconciliation path with deferred usage acknowledgement. V has direct-claim reconciliation without A's usage implementation. W combines those owners again.

A generation above the direct-publication threshold receives usage facts in `bifrost-ingest/src/scribe/staging_runtime.rs:1004–1057`. Normal publication persists the manifest, commits the file list and awaits usage acknowledgement before committing the claim in `claim_publication.rs:440–565`.

After interruption between publication and usage acknowledgement, `persistence.rs:1794–1801,1837–1885` reconciles committed publication. `file_list_writer.rs:524` discards the usage argument. `hot_stage.rs:1287–1299,1333–1351` folds the reconciled direct facts into replay manifests and removes the claim record. The recovery path does not retain an independently retriable usage obligation.

The same relevant branches exist in A's `persistence.rs:1834`, `file_list_writer.rs:511` and `hot_stage.rs:1331–1337`. The merge did not originate this loss. It remains material because the integration explicitly ports the durability and accounting owners and must verify recovery.

**Correction boundary.** Preserve recoverable usage custody until deterministic acknowledgement while maintaining publication reconciliation and WAL suppression. Reuse the claim and emitter lifecycle. Do not add a PostgreSQL accounting queue or a foreground durability wait.

### FIND-VMERGE-13 — Internal usage writes bypass the memtable ceiling

**Classification** `VIOLATION`  
**Source** INV-02  
**Authority** `architecture/bifrost-design.md:960–967,1013`, build plan §§2.4 and 11  
**Provenance** W-only exception.

A's `scribe/ingress.rs:1067` and V's corresponding function at `1072` apply the full-budget refusal without a usage-table exception. W's `bifrost-ingest/src/scribe/ingress.rs:1104–1135` returns success for `UsageHourlyTable` before checking full-budget refusal. Its unit test at `1621–1622` explicitly expects that behavior.

When active and immutable bytes already meet the configured ceiling, an accounting delivery can be admitted while other writes receive retryable pressure. The global governor still applies. The established violation concerns the configured memtable ceiling.

**Correction boundary.** Preserve accounting progress within the authorized memory limit. Reuse the pressure and retirement owners and verify that accounting can progress without allowing unrestricted admission at the ceiling. Any additional memory allowance requires explicit authority.

### FIND-VMERGE-14 — Q23 gathering fails to settle the standard TopK output counter

**Classification** `INCORRECT`  
**Source** INV-03  
**Authority** `architecture/bifrost-design.md:2464–2469`, build plan §11  
**Provenance** V contains the specialized early return without the new standard counter. W introduces the counter and Oracle fold.

`bifrost-execution/src/fused/top_k_scan/execution.rs:64,80–81` registers and increments `output_rows`. `resolve_q23_payload_plan` at `1664–1696` permits supported predicated, single-sort deferred-payload queries. The branch at `1961–1974` returns directly through `execute_q23_late_mat_gather`, which finishes at `1905`. It bypasses the generic settlement at `2022`.

`bifrost-oracle/src/oracle/exec.rs:150–158,497–501` consumes that metric. A successful specialized query can therefore return rows while reporting zero emitted rows.

**Correction boundary.** Settle successful output once for every applicable emission path. Preserve zero and cancellation semantics and the independent optional diagnostics. Compare against actual collected batches and the Oracle fold.

### FIND-VMERGE-15 — Canonical usage traversal remains on append preparation

**Classification** `VIOLATION`  
**Source** INV-04  
**Authority** `architecture/bifrost-design.md:1360–1389`, build plan §2.4 step 2 and §11  
**Provenance** A contains the same preparation traversal. V lacks this metering implementation. W ports it into the changed ingestion owner.

A's `scribe/preprocess.rs:740` and W's `bifrost-ingest/src/scribe/preprocess.rs:631–650` invoke `meter_rows` over materialized slices. `bifrost-storage/src/usage.rs:263–352` examines values, allocates per-row sizes and can reconstruct Variant JSON. The operation precedes durable completion in `scribe/ingress.rs:787–789`.

The governing design assigns canonical metering to frozen-generation persistence and excludes an added append traversal. It separately requires real-time in-memory budget increments on first durable commit. Both requirements apply to the ported ingestion and budget owners.

**Correction boundary.** Remove the separate full-value metering pass from append preparation while preserving correct first-commit budget accounting and canonical persistence summaries. Reuse existing value processing and frozen-generation metering where applicable. Do not weaken budget accuracy or change the durability boundary to remove the traversal.

### FIND-VMERGE-16 — Settled streams bypass subsequent authority checks

**Classification** `REGRESSION`  
**Source** AUTH-01  
**Authority** `architecture/bifrost-design.md:2694–2701`, `architecture/wyrd-security-posture.md:1041–1058`, build plan §11  
**Provenance** V already contains the settled-stream bypass and corresponding success assertion. A revalidates separately released frames. W adopts V's behavior.

`wyrd-server/src/query/service.rs:422–452` drains ready frames and returns an iterator when complete. This branch skips `wrap_revalidated_stream`. The gRPC adapter in `grpc/query.rs:32–49,125–145` consumes frames through separate polls.

The test at `service.rs:1162–1170` deliberately removes authority after response construction and then accepts all three frames. The multi-batch control requires refusal. Producer readiness consequently changes the authorization guarantee.

**Correction boundary.** Apply the existing current-authority check to each independently released protected output. Preserve efficient memory-only checks and genuinely single-release HTTP behavior. Verify revocation, unchanged authority and cancellation through the real consumer boundary.

### FIND-VMERGE-17 — Authority reacquisition can substitute an invalidated snapshot

**Classification** `INCORRECT`  
**Source** AUTH-02  
**Authority** `architecture/wyrd-security-posture.md:1035–1058`, build plan §11  
**Provenance** V contains both substitutions at `authority.rs:634,977`. A lacks them. W retains them at `803,1457`.

`wyrd-auth/src/authority.rs:744–755` returns a snapshot, epoch and confirmation instant only for a usable cache entry. `verify_current` and `StreamAuthority::revalidate` nevertheless substitute the preceding acquisition with epoch zero and a new local timestamp if that lookup returns no usable entry.

A locally observed invalidation can therefore be disregarded for the current decision. Disabling the next fast check does not establish freshness for the current output.

**Correction boundary.** Acquire a coherent usable snapshot, epoch and actual confirmation instant through the existing cache owner. Retry through shared reload when appropriate and return unavailable when current authority cannot be established. Preserve warm memory-only operation.

### FIND-VMERGE-18 — Stream admission can lose the original delegated authority baseline

**Classification** `INCORRECT`  
**Source** AUTH-03  
**Authority** `architecture/wyrd-security-posture.md:810–823,1041–1073`, `architecture/bifrost-design.md:2694–2701`, build plan §11  
**Provenance** A and V both use subject-only checks when admitting streams. W retains this limitation in changed authority and query-service paths.

`wyrd-auth/src/authority.rs:362–392` constructs effective authority using the subject, credential and every delegation participant. The comparison at `819–824` checks only the subject's underlying grants. `wyrd-server/src/query/service.rs:315–317,414–452,465–519` obtains the stream baseline after dispatch.

When an actor's relevant grant changes during dispatch and the subject remains unchanged, the refreshed snapshot can become the admitted baseline without establishing equivalence to the authority that opened the query. `unchanged_for` at `authority.rs:399–416` already contains the broader participant and credential comparison.

This is inherited behavior, independently material to the changed stream authorization path.

**Correction boundary.** Preserve the original authorization context through dispatch and use the shared authority owner to establish continuing validity before release. Cover actor-only changes, credential restrictions, unchanged access and unrelated-account updates.

## 4. Rejected proposal

### INV-05 — Original acceptance instants

**Decision** `REJECTED` for this merge task.

A's original `usage.rs:175,290,326` already aggregates on hour and source. The same key and truncation appear in W's `bifrost-storage/src/usage.rs`. The server's `components/usage/projector.rs` and `service.rs` preserve the existing representation and consumption. V did not provide a competing higher-precision implementation that the merge removed.

Console revision 5 BILL-1 requires original acceptance time. `tasks/TASK-009-usage-capacity.md` explicitly assigns the corresponding delivery and pricing-boundary work. The supported-use discrepancy is real at the wider product level, but the discovery proposal did not establish loss of an A guarantee or an additional change to that representation required by Step 1.

No remediation is created from this proposal.

## 5. Coverage conclusion

All four selected reports are present. The primary report covers repository rules, dependency integration and assertion transfer. The invariant report covers the extracted engine, resource ownership, recovery and waits. The SQL report covers the publication and tenant capability boundary. The authorization report covers identity, delegation, execution-read consumers and stream continuity.

The combined reports identify the required material boundaries for this scoped merge. Their principal limitations are execution evidence and several unresolved parent-assertion comparisons. FIND-VMERGE-07 and FIND-VMERGE-10 retain those gaps. I found no additional independently validated blocker requiring a new finding ID.

The candidate cannot pass. The Arrow approval conflict requires a maintainer decision. The remaining retained findings have bounded correction or verification work within settled authority.
