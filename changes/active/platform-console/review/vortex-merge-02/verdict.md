# VORTEX-MERGE-02 — Independent remediation review

**Verdict: FAIL — FIX_REQUIRED**

## Reviewed Candidate Identity

| Property | Independently verified result |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Candidate | Uncommitted merge working tree |
| HEAD | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| MERGE_HEAD | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| `git diff HEAD` SHA-256 | `a28ef090e5fa250e40566fd6af2c3ebf3dec8c7578e3c4ba4efb61def42454ff` |
| `git diff 4eb345e78` SHA-256 | `836e0234128769790a7c08f2ffbae9dab1855eb55b2f9c3ff861bd9775b0df38` |
| Approved migration Git blob | `5a45bcca620575043a02c4ddbce99be3f69b94a3` |
| Unmerged paths | **0** |
| Untracked source files | **0** |
| Other untracked files | Seven existing `vortex-merge-01` review documents |

Both diff checksums were recomputed at the beginning and end of the review. The candidate remained unchanged.

## Summary

**Seven findings closed. Eleven remain open.**

The remediation substantially improves dependency resolution, source completeness, repository enforcement, Forge defaults, profiling and stream authorization.

Two independently confirmed implementation defects prevent acceptance:

- **FIND-VMERGE-12** — Interrupted startup reconciliation can lose durable accounting custody.
- **FIND-VMERGE-15** — Persistence retries can apply the same ingress budget correction more than once.

Eight additional findings have insufficient execution or assertion evidence. One changed-item documentation contract remains incorrect.

The maintainer-approved Astra decision is accepted. This review does not reopen the estimate-then-reconcile architecture or require a new specification decision.

### Review basis

The review applied the original [remediation contract](changes/active/platform-console/review/vortex-merge-01/VORTEX-MERGE-R1-remediation.md), [prior verdict](changes/active/platform-console/review/vortex-merge-01/verdict.md), platform-console specification revision 5, build-cycle plan, applicable architecture and supplied raw artifacts.

Independent reviewers covered dependency provenance, repository enforcement, SQL publication, ingestion and recovery, query execution and authorization. Separate focused reviewers confirmed the two implementation defects.

## Per-Finding Validation Table

`FAIL — GAP` denotes insufficient proof. It does not establish a production defect.

| Finding | Status | Evidence verified | Notes |
|---|---|---|---|
| FIND-VMERGE-01 | **FAIL — GAP** | Amended §2.4 Arrow revision, manifest, lockfile and metadata agree. Safe-cast test passed in `final-targeted-verify.log:115`. | The explicit-schema Python upload journey exercising successful and rejected conversions is absent. The recorded Rust upload journeys bypass that conversion path. |
| FIND-VMERGE-02 | **PASS** | Compared registry package identities against both parents. All eight requested versions match Console A. | No unrelated registry resolution outside the parent union was identified. |
| FIND-VMERGE-03 | **PASS** | All three previously missing modules are tracked. Untracked inventory contains only prior review documents. | Complete source inventory established. |
| FIND-VMERGE-04 | **FAIL — GAP** | Locked metadata agrees with the six approved Git repositories. Timing report records zero fresh units and 1,204 compiled units. Build JSON ends successfully. | Python testing feature graph is missing. The isolated build and complete deterministic gate results lack sufficient final-candidate provenance. |
| FIND-VMERGE-05 | **PASS** | Compared incoming file-size enforcement with candidate `mise.toml`. Eleven obsolete exemptions removed. `final-batch-verify.log:3–10` confirms scoped checks. | Original 2,500-line ceiling retained. One unchanged frozen exemption remains. |
| FIND-VMERGE-06 | **PASS** | `orphan_cleanup.rs:1847–1863,2013–2045`, production scheduling guard and `final-pg-verify.log:105`. | Untouched disabled default and explicit enabled control exercise reclamation and preservation. |
| FIND-VMERGE-07 | **FAIL — GAP** | Migration blob matches. History 2 establishes 48→49 migrations. Production publication, tenant isolation and locking tests passed. | History 1 SQL verification returns **zero rows for both probes** in `history1-and-history2-migrations.log:20–27`. |
| FIND-VMERGE-08 | **FAIL — GAP** | Candidate deadline journey passed at `verify-bifrost-rust.log:4611`. Inspected both parent planning paths and transferred assertions. | Both EXPLAIN comparison artifacts contain source excerpts. Neither establishes Console A’s runtime behavior under the required stall. |
| FIND-VMERGE-09 | **PASS** | Restored duration recording, exact `Nanoseconds(5_000)`, retry `Count(1)`, zero filter rows and operator timing. `final-targeted-verify.log:169`. | Original assertion sensitivity restored. |
| FIND-VMERGE-10 | **FAIL — GAP** | Rust aggregate, fast contracts, focused reruns, MCP, client, PostgreSQL and browser results inspected. | Final integrated Rust aggregate and required direct-verification cold/warm execution evidence remain incomplete. |
| FIND-VMERGE-11 | **FAIL — INCORRECT** | Named profile, Scribe and service-population documentation restored. Formatting and scoped clippy passed. | `orphan_cleanup.rs:1829–1838` still states that default configuration reclaims aged bulk objects, contradicting the corrected test. |
| FIND-VMERGE-12 | **FAIL — INCORRECT** | Traced publication reconciliation, manifest cleanup, claim restoration, replay classification and the passing recovery fixture at `final-batch-verify-2.log:57`. | Interrupted recovery can lose the original pending obligation. The controlled emitter test also fails to establish durable duplicate suppression. |
| FIND-VMERGE-13 | **FAIL — GAP** | General usage-table exemption removed. Real pressure journey passed at `final-batch-verify-2.log:77`. | The independent memory observation excludes immutable ownership and samples recovered writable bytes only. |
| FIND-VMERGE-14 | **FAIL — GAP** | Specialized Q23 settlement implemented. Offset and zero-result test passed at `final-targeted-verify.log:161`. | The test manually sums standard metrics without observing Oracle’s actual resulting local execution measurement. |
| FIND-VMERGE-15 | **FAIL — INCORRECT** | Approved architecture clarification, O(columns) estimation and UTC-day reconciliation implemented. | Retries can repeat signed corrections. Direct metering executes before persistence CPU submission. The claimed fifteenth storage test lacks recorded execution. |
| FIND-VMERGE-16 | **PASS** | `query/service.rs:458–469,503–538,593–629`, native gRPC revocation test and `final-batch-verify.log:73–80`. | Independently consumed frames revalidate authority. Atomic HTTP delivery and pending-stream controls remain covered. |
| FIND-VMERGE-17 | **FAIL — GAP** | Coherent snapshot, epoch and confirmation acquisition implemented. Authority unit tests and real PostgreSQL outage test passed. | Failed-refresh assertion checks an earlier copied timestamp. The held-read supersession test has no recorded execution. |
| FIND-VMERGE-18 | **PASS** | `query/service.rs:309–365,1476–1734`, shared participant comparison and `final-batch-verify.log:75`. | Admission precedes dispatch. Actor and credential changes refuse delivery. Unchanged delegation and unrelated updates succeed. |

## Remaining Risks / Blockers

### 1. FIND-VMERGE-12 — Preserve accounting custody through interrupted recovery

**Classification — INCORRECT**

The following supported failure sequence remains possible.

1. Direct publication commits its file-list entry.
2. The process stops before accounting acknowledgement and durable pending marking.
3. Startup recognizes the committed publication.
4. Startup removes its publication manifest and retains the reconciled identity in memory.
5. A second process interruption occurs before claim restoration persists `usage_pending`.
6. The subsequent restart classifies the original direct claim as unpublished.

The relevant ownership sequence is visible in:

- `scribe/persistence/worker.rs:159–169,242–250`
- `scribe/inspection.rs:430–436`
- `scribe/hot_stage.rs:1369–1374,1427–1429,1466–1498`
- `file_list_writer.rs:524`

The publication replay itself does not discharge the usage obligation.

**Required correction:** Preserve the durable publication identity until recovery has durably transferred accounting custody or completed retirement.

The current recovery test uses `ControlledUsageEmitter`, which increments its delivery count on every successful invocation. Its final duplicate-suppression assertion checks delivery identities and file counts without observing the resulting durable accounting contribution.

Extend the existing recovery proof to cover both interruptions and verify one published data contribution and one real accounting contribution after subsequent restarts.

### 2. FIND-VMERGE-15 — Make reconciliation idempotent across persistence retries

**Classification — INCORRECT**

The approved provisional estimate remains appropriate. Its correction currently occurs before fallible persistence operations.

| Operation | Source |
|---|---|
| Record first-commit estimate | `scribe/ingress.rs:801–814` |
| Reconcile staged generation | `scribe/staging_runtime.rs:491` |
| Reconcile direct generation | `scribe/staging_runtime.rs:1161` |
| Fallible registration and publication | `scribe/persistence/worker.rs:802–848,922–932` |
| Retain failed generation for retry | `scribe/shards/owner.rs:1616–1626,1709,1913–1921` |
| Apply unsigned counter adjustment | `tenant_policy/ingress_budget.rs:285–298` |

For an initial estimate `E` and canonical amount `C`, one successful reconciliation produces `C`. A failed attempt followed by another reconciliation can produce `E + 2(C − E)`.

This affects both daily and monthly budget accounting when the estimate differs from the canonical amount.

Direct canonical metering also executes synchronously in `staging_runtime.rs:1150–1161`, before the CPU submission at `persistence/worker.rs:819–822`. This conflicts with the approved persistence CPU ownership in `architecture/bifrost-design.md:1389–1392`.

**Required correction:** Apply the signed adjustment once per original live generation across retries. Move direct canonical metering onto the persistence CPU lane.

Verify a nonzero estimate delta through a failed persistence attempt and successful retry, checking both UTC counters. Execute and retain the result of `reconcile_live_generation_ingress_does_not_mask_offsetting_multi_day_deltas`.

The supplied `final-targeted-verify.log:144–146` records **14/14**, while the evidence summary claims 15/15.

### 3. FIND-VMERGE-01 and 04 — Complete dependency and build proof

The Arrow revision decision itself is reconciled.

The remaining evidence requirements are:

- Execute `test_a_trial_publishes_outputs_and_links_cards` in `sdks/wyrd-sdk-python/tests/integration/test_experiment_tracking.py`, particularly lines 556–663.
- Capture the Python SDK graph with its `testing` feature enabled. `all-feature-trees.txt:2082–2151` currently omits the required `wyrd-testing` dependency.
- Establish source correspondence between the corrected candidate and the isolated production build, locked fetch and deterministic checks, including workspace-hack and code generation.

The existing successful isolated build is credible evidence of compilation. The supplied artifacts do not establish complete final-source correspondence.

### 4. FIND-VMERGE-07 — Correct the fresh-database verification

The History 1 log explicitly records:

```text
version | description | success | sha384_hex
(0 rows)

fn_sig
(0 rows)
```

The passing migration idempotence test does not independently assert the publication entry and functions.

Repeat the empty-database migration and query the same migrated database. Retain the successful migration entry, complete migration inventory and both approved function signatures.

History 2 and production writer evidence can be retained. No migration modification is required.

### 5. FIND-VMERGE-08 — Establish Console A’s actual EXPLAIN behavior

Console A already contains planning-time `open_cached_vortex_file` access in `oracle/exec.rs:2346–2398,2505`.

The supplied explanation that Console A used a Parquet-only planning path is therefore insufficient.

Execute Console A’s original `footer_read_stall_ends_at_query_deadline` under equivalent publication, cache and stall conditions. Record whether plain EXPLAIN succeeds or reaches the deadline.

If Console A succeeds, preserve that supported behavior. If its original assertion fails, retain the execution evidence and governing interpretation for the revised expectation.

### 6. FIND-VMERGE-10 — Complete integrated regression evidence

The captured aggregate establishes the following results.

| Verification | Recorded result |
|---|---:|
| Bifrost Rust unit | 233/235 |
| Bifrost Oracle integration | 2,671/2,673 |
| SQL integration | 104/104 |
| Server integration | 157/158 |
| Bifrost journeys | 510/513 |
| **Rust aggregate** | **3,675/3,683 · 1/5 lanes passed** |
| Fast cost contracts | **48/48 · 23 selectors** |
| Account browser | **10/10** |
| Board browser | **30/32** |
| Browser aggregate exit | **100** |

The five nonhistorical Rust failures have credible focused passing reruns. The complete Rust aggregate remains unverified after those corrections.

The required `pg_verification_routes::direct_execution_judges_inline_without_enqueueing` case is absent from the supplied execution logs. Its assertions at `pg_verification_routes.rs:1929–1956` establish the cold positive control and warm-zero statement budget.

**Required correction:** Capture the corrected candidate’s complete Rust aggregate and missing focused selections, preserving actual exit status. Equivalent execution evidence is acceptable where it establishes identical selectors, prerequisites and failure propagation.

#### Confirmed historical Console A exceptions

The three usage failures correspond to `acceptance.md:321`, case 006-1.

| Failure | Actual observation |
|---|---|
| `console_capacity_is_not_history` | `360000000000` charged before creation, expected zero |
| `console_storage_lifetime` | Zero returned for a positive lifetime |
| `storage_reconciler_replaces_disappeared_origins_and_only_finalizes_completed_hours` | `108000000000` charged against the preceding hour, expected zero |

The two browser failures also match their documented pre-003B causes.

| Failure | Verified cause |
|---|---|
| Rust deep link boots an interactive sign-in page without the Node host | `WYRD_AUTH_403_ORIGIN_REFUSED` after password submission |
| Verify loads the seeded first page through three tenant searches | Unexpected legacy raw SQL query traffic |

These five historical failures do not independently require merge remediation. Their nonzero aggregate results must remain visible.

### 7. FIND-VMERGE-11, 13, 14 and 17 — Repair bounded assertion and documentation gaps

| Finding | Smallest required correction |
|---|---|
| **11** | Correct `orphan_cleanup.rs:1829–1838` description and panic conditions to describe disabled-by-default bulk cleanup and explicit opt-in. |
| **13** | Measure combined writable and immutable ownership at full pressure, during relief and after resumed admission. Reject overshoot. Preserve existing real accounting assertions. |
| **14** | Pass the specialized Q23 result through actual Oracle metric registration and finalization at `oracle/exec.rs:408–433,497–501`. Compare local `physical_rows_scanned` against independently collected output lengths. |
| **17** | Compare the authority owner’s actual confirmation timestamp before and after failed refresh. Execute the existing `authority::pg_tests::gateway_cache_authority_superseded` held-read case. |

The current FIND-17 assertion at `pg_principal_roles.rs:4419` checks elapsed time on a previously copied `Instant`. A broken refresh that manufactured a newer cache confirmation could still satisfy it.

## Wait Ownership & Regression Check

| Path | Wait or operation | Assessment |
|---|---|---|
| Direct verification | Target cache acquisition, permission acquisition and clock handling | Existing sanctioned operations. Required warm-zero execution proof remains open under FIND-10. |
| Gateway admission | Credential, tenant policy and snapshot acquisition | Existing shared cache ownership. No additional per-call PostgreSQL wait identified. |
| Gateway capture | Existing object lookup, conditional write and read-back | Carried from Console A. |
| Scribe append | WAL synchronization and PostgreSQL batch fence | Existing durability boundary under `architecture/bifrost-design.md`. |
| Ingress estimation | Column metadata inspection and in-memory budget increment | Approved Astra decision. No additional foreground SQL, Scribe, object-storage or Vault wait identified. |
| Ingress reconciliation | Canonical metering and signed counter correction | Background ownership intended. Retry correctness and direct CPU placement remain defective under FIND-15. |
| Scribe explicit flush | Shard drain and committed retirement | Explicit flush boundary retained. |
| Usage delivery | Emitter acknowledgement before claim retirement | Sanctioned background operation. Interrupted recovery remains defective under FIND-12. |
| Oracle cut and definitions | Shared cold cache read-through | Existing sanctioned cache acquisition. |
| Oracle planning | Cold file-footer object access | Present in both parents. Plain EXPLAIN compatibility remains unverified under FIND-08. |
| Query authority | Admission moved before dispatch, with current-authority revalidation on independent delivery | Permitted shared acquisition under `wyrd-security-posture.md:1035–1058`. Warm frame checks remain in memory. |
| Bulk publication | Object metadata operations and tenant-bound publication transaction | Approved §2.5 and OC-3 boundary. Fresh deployment proof remains open. |
| Audit and verification evidence | Process outbox staging | Existing eventual-consistency boundary retained. |
| Forge maintenance | Background catalog, object and maintenance operations | Automatic bulk orphan cleanup remains disabled. |
| Vault | No additional request-path operation identified | No new wait established. |

No new unauthorized foreground external wait was identified. The source audit cannot substitute for the missing warm-budget execution evidence.

## Final Disposition

**Do not accept the merge candidate yet.**

The next remediation round should remain bounded to the eleven open findings.

- **Implementation corrections:** 12, 15.
- **Documentation correction:** 11.
- **Verification and assertion corrections:** 01, 04, 07, 08, 10, 13, 14, 17.

Retain the seven closed findings and verified historical exceptions. Neither a new migration nor reconsideration of the approved Arrow and Astra decisions is required.

Both ancestry checks remain deferred until an authorized merge commit exists.

This review was read-only. No source files, prior review records or evidence artifacts were modified. No tests, benchmarks, commits or pushes were performed. The review document is delivered inline as requested.
