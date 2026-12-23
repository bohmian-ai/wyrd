# VORTEX-MERGE-R1 — Restore integration contracts and supply candidate proof

**Original assignment** [HANDOFF Step 1](../../HANDOFF.md)  
**Specification** [SPEC-platform-console revision 5](../../spec.md)  
**Plan** [Rust build-cycle plan §§2.1–2.5 and 11](../../design/rust-build-cycle-plan.md)  
**Review** [VORTEX-MERGE-01 verdict](verdict.md)  
**Findings** `FIND-VMERGE-01` through `FIND-VMERGE-18`

## 1. Outcome

Produce a reproducible integration of the approved Vortex history that preserves console conversion behavior, authorization, bounded ingestion, recoverable accounting and executable assertion coverage.

A maintainer must be able to establish which committed dependencies were used, whether both deployment histories work, whether each relevant caller retains its guarantees, and whether the integrated regression selections actually ran.

## 2. Immutable starting subject

| Field | Value |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| A | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Vortex | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| Reviewed `git diff HEAD` SHA-256 | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| Reviewed `git diff MERGE_HEAD` SHA-256 | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |

The exact supplementary source hashes and sibling revisions are in [verdict.md](verdict.md). Preserve the original review and establish a separately identifiable corrected candidate.

## 3. Dependency decision and reproducibility

### FIND-VMERGE-01 — Resolve the Arrow revision before dependency acceptance

The current client imports `ConversionOptions` and `cast_with_conversion_options` in `crates/shared/wyrd-client/src/experiments/table.rs`. Arrow `9924758fdc4d94e7bf12d4de99f01d623a28fcba` lacks both exports.

Obtain the maintainer's bounded decision on §2.4 before changing the dependency contract.

The recommended amendment authorizes `f45d930c50c2513d5a2245cea46b826230536240` for the existing local Arrow repository while preserving the other five incoming revisions. If the maintainer instead requires the original incoming Arrow object, establish how the existing safe conversion contract will be preserved before implementing that alternative.

Retain the six local Git URLs and the nested Iceberg revision. Remote publication and branch-head dependencies remain excluded.

**Closure observations**

- The approved decision names the full chosen revision.
- Root declarations, lock entries and resolved metadata agree.
- `a_cast_follows_the_arrow_cpp_safe_cast` and the affected experiment-table upload journeys retain successful safe conversions and rejection of invalid conversions.
- The integrated client and affected Bifrost owners compile against that exact object.

### FIND-VMERGE-02 — Restore unrelated dependency resolutions

Use Cargo's resolution machinery to preserve the compatible parent versions of `arrayvec`, `kurbo`, `moxcms`, `pic-scale`, `pxfm`, `smallvec`, `zune-core` and `zune-jpeg`.

The reviewed version comparison appears in FIND-VMERGE-02. If any prior version is incompatible, record the precise dependency requirement responsible and limit the change to its necessary closure.

**Closure observations**

- Compare package name, version and source against both parents.
- Explain any remaining newly resolved dependency with its actual constraint.
- Regenerate the existing workspace-hack projection through its owner.

### FIND-VMERGE-03 — Include the complete source inventory

Include the following files in the tracked integration candidate.

- `crates/vala/bifrost-oracle/src/oracle/live/tests.rs`
- `crates/vala/bifrost-oracle/src/oracle/profile/document.rs`
- `crates/vala/bifrost-storage/src/tables/expiration_tests.rs`

Preserve all intended tracked resolutions. Avoid unrelated user changes. The original 119 unstaged tracked paths require inventory reconciliation, not automatic staging of unrelated work.

**Closure observations**

- An isolated source materialization contains every declared production and test module.
- The source inventory matches the corrected candidate identity.
- No required source file depends on an untracked local copy.

### FIND-VMERGE-04 — Establish isolated locked resolution

After the dependency decision and source inventory are settled, run the §2.4 deterministic checks and §10.2 production build in an isolated checkout on the approved machine with a fresh target under repository configuration.

```bash
mise run check:workspace-hack
mise run check:deps
mise run check:tenant-isolation
mise run codegen:check

mise exec -- cargo fetch --locked
mise exec -- cargo build \
  --locked \
  -p wyrd-server \
  --bin wyrd-server \
  --timings \
  --message-format=json
```

Compare the complete Git source URLs and revisions in locked Cargo metadata and the lockfile. Inspect the relevant testing, server, client, production, Python-testing and TypeScript-testing feature selections using the plan's existing Cargo graph procedure.

**Closure observations**

- The production server builds from the complete corrected source without pre-existing target artifacts.
- All six resolved repositories and their nested dependency references match the approved decision.
- The deterministic checks and relevant feature comparisons identify the same corrected source.

Do not introduce repeated compilation measurements or override `CARGO_TARGET_DIR`.

After the maintainer authorizes the actual merge commit, perform the two final ancestry checks against that revision.

```bash
mise exec -- git merge-base --is-ancestor \
  f9eac4dfec681a92c44c141a2ddaf6ea19a9e577 <integrated-revision>

mise exec -- git merge-base --is-ancestor \
  4eb345e781d51cf0c6b5f3f1aa1940d62846309e <integrated-revision>
```

The placeholders designate the eventual authorized revision. These checks are deferred until it exists.

## 4. Repository gates and transferred assertions

### FIND-VMERGE-05 — Restore the incoming file-size enforcement

`mise.toml` freezes oversized source by exact path, line count and SHA-256. The reviewed candidate replaced eleven entries after changing their source.

Reconcile the eleven owners listed in FIND-VMERGE-05 against the original incoming gate. Retain original exemptions only for byte-identical files. For modified owners, use the existing module responsibilities to satisfy the 2,500-line ceiling and remove the obsolete exemptions.

Preserve the extracted owner boundaries, existing callers, durable state ownership, test selection and assertions. Do not introduce compatibility crates, new exemptions or a relaxed gate.

**Closure observations**

```bash
mise run lint:bifrost:file-lines
mise run lints:bifrost
```

The original enforcement accepts the corrected source. Comparing the gate with V shows no replacement exemption for modified oversized content.

### FIND-VMERGE-08 — Reconcile the plain EXPLAIN assertion

Use `wyrd-testing/tests/bifrost/oracle/published.rs::footer_read_stall_ends_at_query_deadline` and the existing storage-stall fixture.

Establish A's actual behavior under the same query, publication state, cache state and stall. Trace the planning-time file access through the current Oracle provider.

**Closure observations**

- A and the corrected candidate have explicit, comparable observations for plain EXPLAIN.
- A supported successful explanation remains successful under the same condition.
- If A's original assertion was already inconsistent with planning behavior, record the observed failure and governing interpretation before replacing the expectation.
- The corrected test documentation states the observed planning and execution boundaries accurately.
- SELECT and EXPLAIN ANALYZE still exercise real stalled reads, deadlines, cancellation and cleanup.
- The wait audit accounts for any change to cold metadata access.

Do not infer that plain EXPLAIN executes the underlying SELECT merely because planning touches file metadata.

### FIND-VMERGE-09 — Restore exact profile observations

Extend the existing enabled folding test in `bifrost-oracle/src/oracle/profile/tests.rs`.

Use the deterministic five-microsecond duration and one selection retry from A. Preserve the executed empty filter and incoming operator timing observations.

**Closure observations**

- `Oracle.cut_read` equals `Nanoseconds(5_000)`.
- `Oracle.selection_retries` equals `Count(1)`.
- `FilterExec.output_rows` remains zero.
- Operator compute timing remains observable.
- The test fails when conversion units change or the retry event disappears.

### FIND-VMERGE-11 — Restore changed-item rustdoc

Transfer the applicable original documentation into `oracle/profile/document.rs`, including graph traversal, coverage, bounded output and metric helpers.

Restore the `# Errors` contract on `restrict_service_population` in `oracle/plan_and_helpers.rs`. Repair the combined Scribe constructor description in `scribe/mod.rs`. Apply the same mandatory rule to materially changed items in the correction.

**Closure observations**

- The changed owner descriptions explain their responsibilities and actual invariants.
- Fallible operations describe their error conditions.
- Formatting and scoped lint checks pass without suppressions.

## 5. Snapshot publication and disabled cleanup

### FIND-VMERGE-06 — Exercise the actual disabled default

Retain `ForgeConfig::default().enable_bulk_orphan_gc == false` and the existing production scheduling guard.

In `bifrost-oracle/tests/integration/forge/orphan_cleanup.rs`, construct the default case without assigning `enable_bulk_orphan_gc`. Keep the separate opt-in control.

**Closure observations**

- A real normal Forge schedule preserves the aged unreferenced bulk object under the untouched flag default.
- The explicit enabled control exercises reclamation.
- The young and referenced objects survive both relevant cases.
- Changing the production default to true would fail the default case.

### FIND-VMERGE-07 — Complete §2.5 proof through the production catalog writer

Preserve the exact approved migration.

`crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql`

Git blob `5a45bcca620575043a02c4ddbce99be3f69b94a3`.

The existing OC-3 record remains the publication authority. No additional migration or SQL modification is authorized.

Use repository PostgreSQL, the existing migrator, the tenant capability, `BifrostCatalog::publish_pinned_snapshot` and `olap_catalog::publish_snapshot`.

#### Deployment histories

1. Establish an empty database and apply the corrected candidate migrator.
2. Establish a separate database by applying the actual A migrator, including its later migration versions.
3. Apply the candidate migrator to that A database.
4. Verify both approved functions, the publication migration entry and preservation of the previously applied migrations.
5. Make missing database prerequisites fail explicitly in required execution.

The reconstructed migration fixture may remain useful for its narrower observation. It cannot replace either required deployment history.

#### Publication behavior

Use two tenants sharing a logical table name with distinguishable persisted locations. Independently read both locations before the first mutation and after each operation.

| Case | Required observation |
|---|---|
| Valid publication | The production writer advances the intended tenant's pointer once. The other tenant remains unchanged |
| Obsolete definition | Pin an existing version, make a newer definition current, preserve a matching expected location and publish using the old pin. Observe `Conflict` and unchanged pointers |
| Stale pointer | Use the current version and an obsolete expected location. Observe `Conflict` and unchanged pointers |
| Deadline crossed while blocked | Hold maintenance authority, observe the publishing backend blocked while PostgreSQL still reports a valid deadline, observe expiry before release and require `Expired` with unchanged pointers |
| Lock ordering | Establish that maintenance acquisition precedes the catalog-table lock under contention |

Reuse the existing Forge lock-observation fixture and PostgreSQL clock. A fixed sleep alone cannot establish contention. A request-layer stale-version refusal cannot establish the publication-time fence.

Record the actual command, selected cases, database histories, results and corrected source identity.

## 6. Ingestion, recovery and Oracle execution

### FIND-VMERGE-12 — Preserve direct-claim accounting across interruption

The existing direct-claim path records usage facts but startup reconciliation can remove the publication manifest and direct claim before the emitter has acknowledged accounting.

Correct the shared recovery and retirement ownership in `bifrost-ingest/src/scribe/{staging_runtime,claim_publication,persistence,hot_stage}.rs`, reusing the existing deterministic usage emitter and delivery identity.

Preserve the following ordering and failure behavior.

- Published data remains visible exactly once.
- Reconciliation suppresses replay of already published data.
- Pending accounting survives startup before the emitter is bound.
- The usage obligation retires only after its required acknowledgement.
- Repeated recovery uses the original deterministic identity.
- Emitter unavailability preserves recoverable custody without adding an ordinary append wait.

**Closure observations**

Exercise a production-eligible direct generation above the existing threshold. Interrupt after the fenced file-list commit and before accounting acknowledgement. Restart using the same durable volume and PostgreSQL state.

Observe one original data contribution and one accounting contribution. Restart again and verify both remain unchanged. Exercise the interruption after accounting acknowledgement but before claim retirement as a separate duplicate-suppression case.

The existing `hot_stage` WAL-floor test alone does not establish accounting recovery. Retain the corresponding staged-member behavior and the existing usage journeys.

### FIND-VMERGE-13 — Keep pressure relief within the configured ceiling

Correct the full-budget admission and accounting-progress interaction at the existing Scribe memory and retirement owners.

`ingress.rs::refuse_at_memtable_budget` must preserve the configured active-plus-immutable boundary. The correction must also prevent pressure relief from depending on an accounting write that cannot make progress.

Reuse bounded memory ownership, pressure sealing and durable custody. Avoid a general usage-table exemption. Do not silently introduce memory beyond the declared ceiling.

**Closure observations**

- With active and immutable ownership at the configured boundary, ordinary writes receive retryable pressure.
- Accounting work makes progress through the real delivery and retirement lifecycle.
- Independently observed memory ownership remains within the authorized limit.
- Accepted contributions are counted once.
- Ordinary admission resumes after capacity is released.
- The existing unit test no longer requires an unrestricted exemption.

A different memory allowance requires a separate approved decision.

### FIND-VMERGE-14 — Settle specialized TopK output exactly once

Correct the output metric at the shared successful completion boundary in `bifrost-execution/src/fused/top_k_scan.rs` and `top_k_scan/execution.rs`.

Preserve the optional diagnostic counters and the standard counter consumed by `bifrost-oracle/src/oracle/exec.rs`.

**Closure observations**

Exercise a supported predicated single-sort deferred-payload query that actually selects the specialized Q23 branch. Include a nonzero offset and nonempty winners.

Compare the standard counter and Oracle's resulting local observation against independently collected output batch lengths. Retain generic gathering, direct emission, zero-result and cancellation controls. Demonstrate the standard metric when optional diagnostics are disabled.

The correction must neither double-count a successful result nor report successful emission for cancellation.

### FIND-VMERGE-15 — Remove the separate append-time canonical traversal

`bifrost-ingest/src/scribe/preprocess.rs` currently performs `meter_rows` before durable completion. The storage meter can traverse and reconstruct values, including Variant data.

Reconcile the ingestion and persistence owners with `architecture/bifrost-design.md:1360–1389`.

Preserve exact first-durable-commit budget increments, independent identical submissions and replay suppression. Reuse the processing already required for accepted values and the existing persistence-side canonical meter. Do not add a new foreground SQL operation, Scribe round trip, WAL field or blocking task.

**Closure observations**

- Ordinary and Variant values produce the required canonical totals.
- A replay does not increment ingress twice.
- An independent identical submission is counted independently.
- The first durable commit updates the real-time budget correctly.
- Source inspection and a focused observation establish that append preparation does not perform the additional full-value accounting traversal.

This correction does not authorize a new billing representation or the later TASK-009 product work.

## 7. Current authority across query dispatch and delivery

The following three findings share the existing `AuthorityCache`, `TenantAuthority` and `StreamAuthority` owners. Correct them coherently. Preserve tenant isolation, credential ceilings, subject and actor restrictions, audit behavior and the warm memory-only path.

### FIND-VMERGE-16 — Revalidate independently released stream output

Correct `wyrd-server/src/query/service.rs` and its consumers so ready-frame buffering does not remove the existing current-authority guarantee.

Keep the efficient memory check on the normal path. Preserve a genuinely atomic HTTP response where the applicable authority is current at release.

**Closure observations**

- A ready single-batch stream ceases protected delivery when authority is withdrawn between separately consumed outputs.
- Pending and multi-batch streams retain their existing refusal behavior.
- Unchanged callers successfully consume the expected frames.
- The native gRPC consumer exercises the actual release boundary.
- Cancellation and resource cleanup remain effective.

Replace the current post-revocation success expectation in the settled-stream test with the governed protection.

### FIND-VMERGE-17 — Preserve coherent authority acquisition

Correct `wyrd-auth/src/authority.rs::verify_current` and `StreamAuthority::revalidate` through their shared cache owner.

Return usable authority together with its real epoch and database confirmation instant. If invalidation overtakes acquisition, reacquire through the shared reload or refuse when usable authority cannot be established.

**Closure observations**

- A known newer revision observed during acquisition cannot authorize output from the superseded snapshot.
- Unknown invalidation is handled without substituting an uncertified snapshot.
- Unavailable reload fails closed where the governing freshness rule requires it.
- A valid replacement remains usable.
- Warm stream checks do not acquire PostgreSQL state per frame.
- Failed refresh does not manufacture a newer confirmation time.

### FIND-VMERGE-18 — Bind stream admission to the authority that authorized dispatch

Preserve the original effective authorization context across query dispatch. Reuse the existing participant and credential comparison in `TenantAuthority::unchanged_for` or its equivalent at the shared owner.

Do not reconstruct authorization policy independently in each transport.

**Closure observations**

- Hold dispatch after valid delegated admission, change only the actor's relevant authority, establish the changed snapshot and resume dispatch. Protected output is refused.
- A changed applicable credential restriction is respected.
- Unchanged delegated authority succeeds.
- An unrelated account update does not unnecessarily terminate the query.
- The checks preserve the existing signed ceilings and do not introduce warm permission SQL.

## 8. Integrated execution evidence

### FIND-VMERGE-10 — Establish the corrected candidate's actual regression results

Run the mandatory merge lanes after the corrections and dependency resolution are complete.

```bash
mise run verify:bifrost:rust
mise run verify:bifrost:cost-contracts:fast
mise run test:board:ui
```

Use the existing repository-owned focused lanes and exact nextest selections for the additional affected scenarios. Follow `TESTING.md`, the accepted TASK-001–003 selectors and `acceptance.md`. Preserve the full acceptance lanes for integrated change review.

### Required observations

| Boundary | Candidate-bound evidence |
|---|---|
| Bifrost Rust gate | Complete selected cases, features, prerequisites, pass/fail names and aggregate exit |
| Fast cost contracts | All 23 mandatory fail-on-empty selectors under the prescribed profile |
| Usage | Identify every reported failure by exact test and failing assertion. Establish correspondence with A or resolve the regression |
| Recovery | Direct and staged publication, WAL retirement, emitter outage, restart, shutdown and pressure recovery |
| Query | Real execution, profile folding, specialized and ordinary TopK, cold planning, cancellation, distributed behavior and pruning observations |
| Mutation and maintenance | Publication writer, expiry, compaction, tenant isolation, role lifecycle and the untouched disabled default |
| Ingress and identity | Accepted TASK-001–003 selections, configured origin, real ingress, authentication providers, browser sessions and credential invalidation |
| Stream continuity | HTTP and native gRPC, disconnect, delegated and revoked access, ready and pending output |
| Authorization | Card and execution separation, scoped approval, retained access, publication downloads, tenant mounts, bulk routing and cross-tenant refusal |
| MCP and SDK | Discovery and read dispatch, analytics, usage, retained profiles, execution scope, later-attempt binding and the affected SDK denial journeys |
| Read budgets | Real cold lookup controls and warm-zero observations in `pg_verification_routes` and `pg_principal_roles`, plus affected fixed-cost and EXPLAIN cases |
| Browser | Complete Account and Board suites with real prerequisites, teardown, named failures, causes and aggregate exit |
| Wait ownership | Updated source inventory of any added or moved PostgreSQL, Scribe, object-storage or Vault waits and their existing governing allowances |

Reconcile the changed gateway retry count with actual resumed execution and recorded root attribution. Verify the revised denial assertions against their production permission checks. Establish that any accepted pruning alternative observes actual excluded work.

The only expressly identified browser exceptions before TASK-003B are the following cases, with their documented original causes.

- `Rust deep link boots an interactive sign-in page without the Node host`
- `Verify loads the seeded first page through three tenant searches`

Matching aggregate totals alone do not establish those exceptions. Preserve the visible nonzero aggregate when they remain.

For the reported three Bifrost failures, distinguish existing acceptance-record failures from new failures using the actual test names, assertions and causes. Do not infer identity from the introduction history of the console tests.

### Evidence record

For each required execution, retain the exact command, relevant features, actual selected tests, result, failure diagnostics where applicable and tested source/dependency identity. Check that required fixtures cannot silently skip and that the observations would fail for the prohibited behavior.

Reuse valid matching execution evidence where available. Do not substitute component totals for a required aggregate without establishing equivalent selectors, prerequisites and exit propagation.

## 9. Completion and exclusions

The corrected candidate is ready for independent remediation review when the dependency decision is explicit, each retained implementation defect has an owner-level correction, the required assertions are present, and the integrated verification record identifies the corrected candidate.

Preserve the following boundaries.

- No remote fork publication.
- No unapproved dependency revision.
- No additional SQL migration or modification of the approved publication migration.
- Automatic bulk orphan cleanup remains disabled.
- No widened gate, suppressed mandatory check or weakened assertion.
- No repeated compilation timing harness or unrequested benchmark.
- No TASK-003B cutover or later product implementation.
- No commit or push without maintainer authorization.

Return the corrected immutable identity and evidence against the original findings. Preserve the original reviewed candidate and review records for comparison. Independent remediation review determines closure.
