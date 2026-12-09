# Phase 1–2 R2 Gate 3 independent review

**Verdict: FIX_REQUIRED.** Ten prior findings remain open, five findings are new, and FIND-R12-09 is closed at source. Gate 3 remains open. Gate 4 and Phase 3 remain gated by the structural plan.

## Review subject

| Repository | Immutable base | Immutable candidate |
| --- | --- | --- |
| [Wyrd](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex) | `f86cfb400d43ad1cd409df52024b409753d6a48d` | `804ce12016f14cd72c8cf2c4f80ae8c2bea9e368` |
| [Vortex](/home/thorrester/Documents/GitHub/vortex) | `eb6d29917bb39d54629cf4759ab851e9bf5922c3` | `3c00e313d5899f68481240d7953f823089529244` |

The review used both committed ranges and the cumulative affected paths. Pre-existing Wyrd working-tree edits were outside the reviewed subject. Cargo's locked offline metadata resolved `vortex`, `vortex-datafusion`, `vortex-onpair`, `vortex-layout` and `vortex-compressor` to the sibling fork. That establishes the current dependency resolution. The historical binaries need their own provenance.

The governing requirements are [Phase 1–2 remediation revision 2](../../specs/phase1-2-remediation.md), the pinned [structural plan](../../structural-plan.md), and applicable Bifrost, deployment, testing and repository authorities. The [R2 packet and execution record](../phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md) assigns Sections A–G, S1–S11 and Gates 1–4. The [prior re-audit](../codex-phase1-2-reaudit.md) and [prior validation](../phase1-2-root-cause-remediation/findings-validation.md) establish the starting findings. This review covers Gate 3. The 100-file release measurement belongs to Gate 4.

## Independent assignments

| Reviewer | Boundary |
| --- | --- |
| [Primary behavior](task-review-behavior.md) | Requirements, retained closure, fixture and repository behavior, benchmark harness and verification evidence |
| [Memory invariants](memory-invariant.md) | Arrow to Vortex backing ownership, peak accounting, spill and worker settlement |
| [Writer layout and cache](layout-cache-maintainer.md) | Vortex physical layout, cache owners and active readers, cancellation and prepared metadata |
| [Publication and recovery](publication-domain.md) | Bulk sort and custom time, SQL publication, tenant-qualified maintenance and restart recovery |
| [Query invariants](query-invariant.md) | Cut and participant authority, TLS and distributed execution, warm dispatch and terminal ownership |
| [Independent validation](findings-validation.md) | Cross-check source, coverage and proof, reconcile findings against both pinned candidates |

The primary reviewer retained repository conformance. The publication and query specialists covered failure propagation and recovery within their respective boundaries.

## Acceptance matrix

| Packet scope | Status | What the candidate establishes and what remains |
| --- | --- | --- |
| B · S1 | FAIL | Basic slice and Vortex owner retention landed. The Arrow backing identity and multiple pre-allocation boundaries remain incorrect, and the cancellation fixture does not reach an active worker. **FIND-R12-01**. |
| C · S2 | FAIL | V1/V2 reading and logical U32 improvements are present. The shared compressor changes legacy/Scribe acceptance, the writer can emit a non-FastLanes code leaf, and the real-file threshold and SDK parity checks are incomplete. **FIND-R12-06/08/10**. |
| D · S3 | FAIL | The cache types and pinned borrower exist. Cold segment identity and the front-coded dictionary path can bypass the cache, and downstream paths still materialize uncharged compatibility storage. **FIND-R12-02/03**. |
| D · S4 | FAIL | The shared cache test exercises cancellation on an explicitly supplied token. Production read, dictionary and index bindings fail to carry the query-attempt token to the actual waits. **FIND-R12-04**. |
| C/D · S5 | FAIL | The writer and reader now expose some real zoned statistics. Prepared ranges can attach to the wrong row span, legacy availability can be overstated, and the actual file preparation drops its result. **FIND-R12-07/10**. |
| E · S6 | FAIL | The local single-node TLS SDK fixture exercises warm query reuse and row visibility. A refreeze can leave warm template eligibility tied to the old roster. Candidate-bound proof for cut advance, empty revision and the required non-TLS and transition cases is incomplete. **FIND-R12-05**. |
| E · S7 | FAIL | Direct local dispatch and the fence unit test are present. The recorded runs do not establish the simultaneous local/authenticated remote capture and failure/release behavior. **FIND-R12-05**. |
| C/G · S8 | FAIL | The current journeys check physical rows and a custom-time partition/filter. The unsorted disjointness check can reduce to a one-file case. Actual committed SortOrder and exact persisted/query values still need proof. **FIND-R12-10**. |
| G · S9 | FAIL | The short SQL lock-then-deadline structure and grace floor landed. Candidate age and identity, production activation and required process/restart/publication proof remain open. **FIND-R2-01**, **FIND-R2-02**, **FIND-R2-03**. |
| F · S10 | FAIL | Profile recorder selection is repaired. An analytical retained root is a `DistributedExec`, which the single-batch predicate never accepts. The direct helper test misses the live dispatch branch. **FIND-R12-10**. |
| A · S11 | FAIL | Fixture identities were repaired and the retired negative-proof test removed. The earlier fixture mechanism in **FIND-R12-09** is closed in source. Changed-item rustdoc, final gate evidence and the runner regression remain under **FIND-R12-11**, **FIND-R2-04** and **FIND-R2-05**. |

Exact retained findings, locations, classifications and proposed-claim dispositions are in the [independent validation](findings-validation.md). The [R3 remediation](phase1-2-R3-close-gate-3.md) groups the corrections by existing owner and proof boundary.

## Behavioral evidence and process history

- **Gate 1.** The execution record claims clean formatting, linting and 1,619 passing Vala tests. Its Vala total refers to `b8614d67d`. Recorded targeted commands and assertions are useful prior evidence where their source, setup and fork inputs remain applicable. The supplied record does not establish complete S1–S11 execution on the final pair.
- **Gates 2a and 2b.** Gate 2a recorded 43 successful one-file queries and DataFusion verification. Gate 2b recorded 43 successful five-file queries. The saved server profile and symbol sidecar are readable using `capacity profile`. Its `tokio-rt-worker` stack samples show 74.3% inclusive in the Vortex scan step, 73.0% in the front-code decoder, and 51.6% in Pco decompression. Both summaries identify `d7bb7fdd26` with a dirty checkout. The tracked `afc54adb7` harness revision came later. The summaries and supplied record cannot identify the exact dirty delta or bind the binaries to the fork candidate. [Gate 2a summary](../../../../../target/benchmarks/clickbench/20261208t202416619z/summary.md) · [Gate 2b summary](../../../../../target/benchmarks/clickbench/20261208t202803088z/summary.md).
- **TDD.** Preserve the recorded `VIOLATED` result for S6/S7. The other TDD claims are as recorded in the implementation packet. Behavioral closure depends on the actual present assertions and executions. No historical RED rerun is required.
- The review read the original run artifacts and ran the existing CPU-profile reader and locked metadata resolution. It checked both commit diffs for whitespace and kept the reviewed source trees immutable. It did not rerun the functional or ClickBench suites.

## Authority and rollout limit

The maintainer chose delayed age-and-reachability cleanup with a bounded publication lifetime. The pinned [orphan cleanup companion](../../specs/phase1-2-bulk-orphan-cleanup.md) still marks the exact policy and rollout as draft. The committed [Bifrost authority](../../../../../architecture/bifrost-design.md#durability-and-visibility) still describes Forge-only deletion. Before claiming deployment closure, record the approved scope, policy and rollout order in those owners.

The handoff records maintainer direction to edit the publication SQL migration in place. The fresh-schema tests exercise that choice. A database that applied the predecessor migration would encounter a checksum mismatch under existing validation. Record fresh-database scope if that is the approved experiment boundary. If rollout must cover an already-applied database, settle its migration path with the owner before deployment and verify actual upgrade readiness. This review does not silently reclassify an experimental database as a supported production upgrade target.

## Convergence

R2 replaced the rejected source-proof design and landed real owner changes in several areas. Several original failures moved to a downstream boundary that the new tests omit. The next review should check the affected production consumers and candidate-bound evidence against the retained scenarios, with narrow carry-forward of the verified fixture, encoding and local-routing improvements. The harness environment regression and bulk cleanup safety defects arose in R2. The cleanup policy decision and the released migration boundary are authority items, separate from behavioral proof.
