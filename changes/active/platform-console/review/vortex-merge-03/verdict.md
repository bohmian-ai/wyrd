# VORTEX-MERGE-03 — Independent remediation review

**Verdict: FAIL — FIX_REQUIRED**

**13 findings closed. Five remain open.** Round 3 corrects both previously identified production defects, but regression coverage and final-candidate verification evidence remain incomplete.

The maintainer’s affected-lanes directive is accepted. No repeat clean-room build, full integration lane, full journey lane, or benchmark is requested.

## 1. Independently verified candidate identity

All identity checks matched at the beginning and end of this review.

| Property | Verified result |
|---|---|
| Branch | `spike/platform-console` |
| Candidate | Uncommitted merge working tree |
| HEAD | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| MERGE_HEAD | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| `git diff HEAD` SHA-256 | `297047824e149380dc28468293b7f1ecdb813b96dc74245c13f0519af7404649` |
| `git diff 4eb345e78` SHA-256 | `8ccca014af7ca2fecc847bd9cb46bf4ee72a7b16991ff5f1f30a05c85ed017e7` |
| Migration Git blob | `5a45bcca620575043a02c4ddbce99be3f69b94a3` |
| `Cargo.toml` SHA-256 | `3a8009394eb86673b7eee6552b833091f6865a310daa81172452173aca51518f` |
| `Cargo.lock` SHA-256 | `d867cef33a28e1b7719fa93edec04182cc13a61fac78472b47a5de992e67770a` |
| Unmerged paths | **0** |
| Untracked source files | **0** |
| Other untracked files | Eight existing review documents |
| Candidate changed during review | **No** |

## 2. Per-finding validation

`FAIL — GAP` identifies insufficient verification. It does not establish a production defect.

| Finding | Verdict | Independent assessment |
|---|---|---|
| FIND-VMERGE-01 | **PASS** | Inspected explicit-schema Python conversions, rejected lossy conversions and landed-value assertions. Exact journey passed in `r3-targeted-pg-and-python.log:155–167`. |
| FIND-VMERGE-02 | **PASS — carried** | Registry dependency resolution. No Round 3 regression identified. |
| FIND-VMERGE-03 | **PASS — carried** | Source completeness. Independently reconfirmed zero untracked source files. |
| FIND-VMERGE-04 | **FAIL — GAP** | Python testing graph includes `wyrd-testing` at `r3-all-feature-trees.txt:978–1083`. Manifest and lockfile match. Final locked fetch, metadata and most deterministic gates are established. Final-hash Bifrost lint and scoped clippy evidence is missing. |
| FIND-VMERGE-05 | **PASS — carried** | File-size enforcement retained. Final deterministic log confirms the 2,500-line ceiling. |
| FIND-VMERGE-06 | **PASS — carried** | Forge default and opt-in behavior retained. Focused journey passed again. |
| FIND-VMERGE-07 | **PASS** | Fresh production migration records 49/49 successful entries, both approved function signatures and the complete inventory. Independently recomputed migration SHA-384 matches the database entry. Idempotence passed. History 2 retained. |
| FIND-VMERGE-08 | **PASS** | Untouched Console A runtime log identifies the correct parent and demonstrates plain `EXPLAIN` timing out under the footer stall, exit 100. Prior candidate journey passed at `verify-bifrost-rust.log:4611`. Revised expectation is justified. |
| FIND-VMERGE-09 | **PASS — carried** | Profiling and metric assertion restoration retained. |
| FIND-VMERGE-10 | **FAIL — GAP** | Direct verification cold positive control and warm-zero assertions passed. Affected PostgreSQL, Python, Oracle and Auth selections passed. Final default-feature ingest execution remains 446/448, with two passing reruns under different features. Final lint provenance also remains incomplete. |
| FIND-VMERGE-11 | **PASS** | `orphan_cleanup.rs:1829–1842` accurately describes default preservation, explicit reclamation and panic conditions. Focused test passed. |
| FIND-VMERGE-12 | **FAIL — GAP** | Production recovery now retains committed manifests through staging restoration. Interrupted startup is exercised successfully. The emitter persists a PostgreSQL fence while accumulating accounting amounts in process-local atomics. Durable accounting contribution remains unproved. |
| FIND-VMERGE-13 | **FAIL — GAP** | Combined writable and immutable ownership is observed, refusal and exact accounting are exercised, and the journey passes. The relief assertion explicitly permits overshoot above the configured ceiling. |
| FIND-VMERGE-14 | **PASS** | Specialized Q23 branch is confirmed. Real `OracleQueryScanStats::from_plan` and `finalize()` are compared against independently collected batch lengths for offset and empty results. Final focused execution passed. |
| FIND-VMERGE-15 | **FAIL — GAP** | Shared generation reconciliation guard and persistence CPU placement correct the production defects. All 15 storage tests passed. The new regression test executes two successful preparations without inducing a persistence failure and retry. |
| FIND-VMERGE-16 | **PASS — carried** | Independent stream-delivery authority revalidation retained. |
| FIND-VMERGE-17 | **PASS** | `confirmed_at(tenant)` reads the actual cache entry. The outage test compares stored confirmation before and after failure. Held-read supersession, outage and all 11 authority unit tests passed. |
| FIND-VMERGE-18 | **PASS — carried** | Admission ordering and participant comparison retained. |

## 3. Remaining blockers

### FIND-VMERGE-04 and 10 — Final-candidate verification

The supplied logs establish three different candidate identities.

| Evidence | Recorded HEAD diff SHA-256 prefix | Result |
|---|---|---|
| `r3-fast-clippy-and-unit.log:4,144–155` | `04161789ce91` | Scoped clippy passed |
| `r3-q23-and-trees.log:3–5,38–40` | `93a3211e16b4` | `lints:bifrost` passed |
| `r3-final-affected-lanes.log:4–5,19–272` | `297047824e14` | Remaining deterministic checks passed |

The final deterministic log omits both clippy selections. Identical dependency manifests establish the approved clean-room reuse condition, but cannot establish that the final Rust source passed linting.

The ingest results also require accurate qualification.

| Execution | Result |
|---|---:|
| `r3-final-bifrost-ingest-and-units.log:547–550` | 446/448, failed |
| `r3-final-affected-green.log:1–10` | 2/2 with `test-support`, passed |

The feature difference has a concrete explanation. `scribe/memtable/live_read.rs:1508` disables measurement unless benchmarking or `test-support` is enabled. Both failing assertions depend on that measurement.

The focused reruns establish the instrumented behavior. They do not establish a green default-feature suite.

**Required correction**

- Capture `lints:bifrost` and scoped clippy against the final candidate identity.
- Resolve the two default-feature measurement failures or establish the authoritative feature-enabled invocation for those tests and accurately retain the default-feature failure result.

No full-lane rerun is required.

### FIND-VMERGE-12 — Durable accounting contribution

The production custody sequence is corrected.

`inspection.rs:430–439` now performs publication reconciliation, staging restoration and committed-manifest cleanup in the required order. The second startup demonstrates that reconciliation survives interruption before restoration.

The remaining gap is in `staging_runtime/pg_tests.rs:445–490,895–914`.

`ControlledUsageEmitter` records a real PostgreSQL batch fence, then increments `durable_rows` and `durable_bytes` using `AtomicU64`. Those counters survive the simulated restarts because the fixture retains the emitter.

A broken implementation that committed the fence without producing any durable Bifrost accounting rows could satisfy these assertions.

**Required correction:** Exercise actual accounting delivery and read back the resulting durable usage contribution after restart. Assert one contribution with the expected rows and bytes alongside the existing file-list and fence assertions.

### FIND-VMERGE-13 — Memory ceiling assertion

`key_flush.rs:552–607` now measures both ownership classes, but introduces this allowance.

```rust
let relief_ceiling = pre_relief_total + target / 4;
```

The preceding full-pressure assertion accepts `full >= budget`. Consequently, a sampled peak exceeding the configured budget by up to another quarter of the hot target can pass.

`architecture/bifrost-design.md:960–965,1013` defines the budget as a ceiling covering writable and frozen ownership. The supplied evidence establishes no exemption for this additional allowance.

**Required correction:** Assert the architectural ceiling throughout the measured pressure lifecycle. If crossing admission has an approved bounded allowance, derive and assert that specific bound from its owner. Preserve the real usage and acknowledged-row assertions.

### FIND-VMERGE-15 — Failed persistence and retry proof

The production correction is sound on inspection.

- `memory.rs:209–224` places the atomic reconciliation claim on shared generation ownership.
- `staging_runtime.rs` claims reconciliation after establishing the applicable live origin, summary and observer.
- `persistence/worker.rs:843–864` submits direct preparation to the persistence CPU lane.
- `execution_lanes/workers.rs` performs canonical direct metering there.

The remaining assertion gap is at `staging_runtime/tests.rs:1432–1503`. Both iterations call `direct_claim` or `encode_member` successfully against the same borrowed frozen generation.

This proves repeated preparation is idempotent. It would miss a regression that replaced the retained generation charge during actual failure recovery.

**Required correction:** Induce a failure after reconciliation at the persistence boundary, retain and retry the generation through its production owner, then verify both UTC counters equal the canonical amount for staged and direct paths.

The fifteenth storage test is independently confirmed at `r3-final-affected-lanes.log:290–293`.

## 4. Retained baseline and historical exceptions

The maintainer-approved baseline remains applicable.

| Baseline | Retained result |
|---|---:|
| Isolated clean-room build | 1,204 compiled units |
| Rust aggregate | 3,675/3,683 |
| Fast cost contracts | 48/48 |
| Account browser | 10/10 |
| Board browser | 30/32 |
| Browser aggregate exit | 100 |

The five confirmed Console A historical exceptions remain visible and excluded from new remediation.

1. `console_capacity_is_not_history`
2. `console_storage_lifetime`
3. `storage_reconciler_replaces_disappeared_origins_and_only_finalizes_completed_hours`
4. Rust deep-link sign-in failure caused by origin refusal.
5. Verify seeded first-page failure caused by unexpected raw SQL traffic.

## 5. Final disposition

**Hold maintainer sign-off pending the five bounded findings above.**

Round 3 introduces no identified unauthorized foreground PostgreSQL, Scribe, object-storage or Vault wait. Direct canonical metering now belongs to the background persistence CPU lane. Recovery cleanup remains a startup operation.

Both ancestry checks remain deferred until maintainer authorization and creation of the merge commit.

This review was strictly read-only. No files were modified, no tests or benchmarks were executed, and no commit or push was performed.
