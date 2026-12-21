# VORTEX-MERGE-04 — Independent remediation review

## 1. Verdict

**FAIL — FIX_REQUIRED**

17 of 18 findings pass. The final candidate identity matches, and the affected verification lanes passed. However, `FIND-VMERGE-15` introduces a new mutex acquisition on the Scribe append path, directly violating the owning architecture contract.

## 2. Independently verified candidate identity

All values were independently checked at the start and end of this review.

| Property | Verified value | Result |
|---|---|---|
| Branch | `spike/platform-console` | PASS |
| HEAD | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` | PASS |
| MERGE_HEAD | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` | PASS |
| Diff HEAD SHA-256 | `773f77bf32f3b25eac2811abda700cf5151210f121d8876e3d1ffe2ce3201dd5` | PASS |
| Diff Vortex SHA-256 | `8124b19804203bff0d4679f8848cb0c68d0ff589e693204c23365df5163b0ec2` | PASS |
| Cargo.toml SHA-256 | `3a8009394eb86673b7eee6552b833091f6865a310daa81172452173aca51518f` | PASS |
| Cargo.lock SHA-256 | `d867cef33a28e1b7719fa93edec04182cc13a61fac78472b47a5de992e67770a` | PASS |
| Migration blob | `5a45bcca620575043a02c4ddbce99be3f69b94a3` | PASS |
| Unmerged paths | 0 | PASS |
| Untracked source files | 0 | PASS |
| Candidate stability | Identical start and end | PASS |

Only the three permitted prior review directories contain untracked records.

## 3. Per-finding validation

| Finding | Verdict | Independent determination |
|---|---|---|
| FIND-VMERGE-01 | PASS | Carried from Round 3. |
| FIND-VMERGE-02 | PASS | Carried from Round 3. |
| FIND-VMERGE-03 | PASS | Carried from Round 3. |
| FIND-VMERGE-04 | PASS | Final-hash deterministic, dependency, metadata, UI and Clippy gates verified. |
| FIND-VMERGE-05 | PASS | Carried from Round 3. |
| FIND-VMERGE-06 | PASS | Carried from Round 3. |
| FIND-VMERGE-07 | PASS | Carried from Round 3. |
| FIND-VMERGE-08 | PASS | Carried from Round 3. |
| FIND-VMERGE-09 | PASS | Carried from Round 3. |
| FIND-VMERGE-10 | PASS | Feature-enabled ingest suite passed 450/450 on the final hash. |
| FIND-VMERGE-11 | PASS | Carried from Round 3. |
| FIND-VMERGE-12 | PASS | Real durable usage recovery, two restarts, exact totals, publication count and unchanged delivery-fence count verified. |
| FIND-VMERGE-13 | PASS | Exact refusal equality, strict sampled relief ceiling, pod-wide admission ceiling and usage readback verified. |
| FIND-VMERGE-14 | PASS | Carried from Round 3. |
| FIND-VMERGE-15 | **FAIL** | Accounting correction and retry journeys pass. New append-path mutex violates the architecture contract. |
| FIND-VMERGE-16 | PASS | Carried from Round 3. |
| FIND-VMERGE-17 | PASS | Carried from Round 3. |
| FIND-VMERGE-18 | PASS | Carried from Round 3. |

### Verification evidence — 04 and 10

Inspected `r4-final-verification.log` and its companion `run-r4-final.sh`. The script uses `set -eo pipefail`, including for commands whose successful execution produces no visible output.

| Gate | Result |
|---|---|
| `fmt:check`, `lint:bifrost:file-lines` | PASS |
| `check:workspace-hack`, `check:deps`, `check:tenant-isolation` | PASS |
| `codegen:check`, `check:ci-selection`, `ui:build:spa` | PASS |
| Locked fetch and metadata | PASS |
| `lints:bifrost`, scoped and default-feature Clippy | PASS |
| Storage usage units | 15/15 |
| Ingest `--features test-support --lib` | 450/450 |
| Q23 OracleQueryScanStats | 1/1 |
| Auth authority | 12/12 |
| Tightened real-server journeys | 3/3 |

`mise.toml:537` enables Oracle test support, which enables ingest test support through `bifrost-oracle/Cargo.toml:29`. The two earlier default-feature failures both pass in the final run. The instrumentation condition at `memtable/live_read.rs:1508` supports the supplied explanation.

### Recovery and pressure — 12 and 13

- **12:** `usage.rs:2248` exercises real publication during an accounting outage, verifies zero initial usage, then checks exact logical bytes and 8,000 rows across both restarts. The second restart compares delivery fences before new HTTP traffic. The complementary double-crash recovery test also passed.
- **13:** `key_flush.rs:268–289,590–658` measures combined writable and immutable ownership, removes the previous allowance, includes audit in the resumed pod-wide ceiling, and verifies exact accepted rows through the real Usage client. Relief measurements are sampled at retry boundaries.

### Blocking finding — 15

**Authority:** [architecture/bifrost-design.md:1370–1371](architecture/bifrost-design.md#ingress-accounting) explicitly prohibits adding a lock to the append path.

The Round 4 implementation introduces the following call chain.

| Location | Behavior |
|---|---|
| `scribe/shards/commit_loop.rs:860–880` | Inserts the committed slice with its recorded estimate. |
| `scribe/memtable.rs:397–400` | Calls `push_estimated_ingress_bytes` during insertion. |
| `scribe/memory.rs:215,220–224` | Acquires a new `std::sync::Mutex<Vec<u64>>` for every inserted slice. |

The mutex is new relative to both merge parents. Its acquisition occurs while the memtable bucket is already exclusively accessible.

The accounting correction itself is sound in the reviewed paths. Preprocessing captures the original estimate before shredding, persistence reconciles against that estimate, and the retained generation's atomic claim prevents repeated reconciliation. Both injected failure paths and exact UTC day/month comparisons passed.

**Required remediation:** Store the ordered estimates directly on the mutable `MemtableBucket`, transfer them into `FrozenMemtable` during freeze, and share the immutable estimates across retries. Preserve the existing one-shot reconciliation claim. This removes the additional append lock and persistence-time vector clone while retaining the accounting correction.

The retry journey's rustdoc should also name the actual direct object-write fault instead of `fail_next_sql_commit`.

## 4. Final disposition

**Merge sign-off withheld pending FIND-VMERGE-15 remediation.**

Revalidate the affected lanes against the corrected frozen hash under the accepted maintainer directive. No repeat clean-room build, broad integration sweep, or benchmark is requested.

Both ancestry checks remain deferred until maintainer sign-off and creation of the merge commit.

This review was strictly read-only. No files were modified, no builds or tests were executed, and no prior review records were opened or changed.
