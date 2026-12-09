# Phase 1–2 R3 Gate 3 independent re-review

**Verdict — FIX_REQUIRED.** Three of the 15 prior findings are closed. Eleven prior findings still require a correction or proof. One additional prior item has an unresolved deployment authority boundary after its runtime default was fixed. The compaction extraction introduces one independently confirmed regression. Gate 3 remains open.

## Reviewed subject

| Repository | Previous candidate or extraction base | Reviewed candidate |
| --- | --- | --- |
| [Wyrd](/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex) | `804ce12016f14cd72c8cf2c4f80ae8c2bea9e368` | `690ca019586fb6e4ac777773912f9c3ac6484b77` |
| [Vortex](/home/thorrester/Documents/GitHub/vortex) | `3c00e313d5899f68481240d7953f823089529244` | `09f0b8eb668fba655523934f09e025731103577a` |
| [Iceberg compaction](/home/thorrester/Documents/GitHub/wyrd-vortex-ws/iceberg-compaction) | `f06b5efd0c9ba6e066eee134db5a2c1eb9b4e196` | `be6db90f44f0f9488c7f987815cf40ee560a4686` |

The Wyrd source at `690ca0195` is identical to `ba189662858c2f6d3e7bdd5ceed3e4777a879bd0`. The final commit updates workflow documents. The review used the cumulative Wyrd base `f86cfb400d43ad1cd409df52024b409753d6a48d` and Vortex base `eb6d29917bb39d54629cf4759ab851e9bf5922c3` for affected predecessor behavior. Existing working-tree design edits were excluded from approved authority. The R3 packet and earlier independent reviews were read from their supplied paths.

Locked offline Cargo metadata resolved Vortex to the sibling path checkout and compaction to Cargo's `be6db90` Git checkout. The local repository that supplies the compaction Git object is `/home/thorrester/Documents/GitHub/iceberg-compaction`. Its working HEAD is `696560602183f9eb12e42d7296a1a932e3dc8bed`, and Cargo resolved the exact pinned commit through `Cargo.lock`.

## Authority and assignments

The governing behavioral scope is [the Phase 1–2 remediation spec revision 2](../../specs/phase1-2-remediation.md), the committed [structural plan](../../structural-plan.md), and applicable [Bifrost architecture](../../../../../architecture/bifrost-design.md) and repository rules. The [R2 execution packet](../phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md) supplies S1–S11 and Gates 1–4. The [R2 verdict](../gate-3-r2-804ce120/verdict.md) and [R3 test-first packet](../gate-3-r2-804ce120/phase1-2-R3-close-gate-3.md) supply the prior findings and required closure scenarios. The maintainer's handoff adds the compaction extraction and the affected hot-path audit fixes to the review scope. Gate 4's 100-file release measurement follows Gate 3 acceptance.

| Independent reviewer | Boundary |
| --- | --- |
| [Primary behavior](task-review-behavior.md) | Prior closure overall, query snapshot and dispatch, SDK journeys, repository conformance |
| [Memory and publication](memory-publication.md) | Arrow and Vortex backing lifetime, spill and settlement, Forge cleanup rollout, publication and recovery |
| [Vortex writer and reader](vortex-boundaries.md) | Current-edition writer, active reader paths, tenant-qualified caches and prepared metadata |
| [Compaction extraction](compaction-extraction.md) | Shared rewrite owner, format adapter, preserved cancellation and publication behavior |
| [Gate evidence](gates-evidence.md) | Gate and exact-selection provenance, TDD evidence, ClickBench wrapper and saved runs |
| [Independent validation](findings-validation.md) | Coverage reconciliation and independent source check of each retained finding |

## Acceptance matrix

| Original scope | Result | Closure and remaining evidence |
| --- | --- | --- |
| B · S1 | FAIL | Arrow backing identity, partition reservation transfer and worker guards changed at their owners. A spill can still retain copied keys and encoder workspace beyond their charges. **FIND-R12-01**. |
| C · S2 | PASS at the writer boundary | Current-edition numeric gating no longer changes Scribe, and real persisted code leaves remain FastLanes U32 even when locally uniform. **FIND-R12-06** and **FIND-R12-08** close. The real-file layout and parity assertions improved. The SDK's physical front-code activation proof remains under S8. |
| D · S3 | FAIL | Cold identity, borrower retention and warm FlatDict reuse are wired. Refused namespace builds can decode before execution admission, and dictionary admission omits parts of the real allocation. **FIND-R12-02**, **FIND-R12-03**. |
| D · S4 | FAIL on evidence | Leader and follower attempt wiring is present. The assigned fixture injects context around the production owners and does not rule out duplicate dictionary work. **FIND-R12-04**. |
| C/D · S5 | FAIL | Mixed flat/dictionary parent geometry and legacy absent fields improved. The normal footer-first path can drop prepared index publication or cache incomplete metadata, and physical truncated bounds can appear exact. **FIND-R12-07**. |
| E · S6/S7 | FAIL on evidence | The last frozen roster now controls template restore and insert. Actual refreeze, TLS and cut-transition journeys passed. The terminal matrix still cannot prove that it released a captured sibling in the same failed attempt. **FIND-R12-05**. |
| C/G · S8 | FAIL on remaining SDK proof | Physical sorted and unsorted journeys assert multiple files, equal-key co-location, disjointness and committed SortOrder. Custom time compares exact values. The front-coded SDK test checks generic dictionary presence rather than physical front-coding on the queried field. **FIND-R12-10**. |
| G · S9 | FAIL with deployment authority unresolved | Default-off planning and worker admission, PostgreSQL clock selection, exact canonical keys, real kill/restart and both SQL lock orderings materially landed. Recovery can use another task's scope/cutoff, and tests leave historical-only protection and original replay unproved. **FIND-R2-02**, **FIND-R2-03**. **FIND-R2-01** still has a distinct deployment authority limit. |
| F · S10 | FAIL on remaining dispatch proof | The live Analytical root selects the bypass for a proved single batch, and its focused and profile tests passed. The alleged multibatch case coalesces and asserts flattened rows only. **FIND-R12-10**. |
| A · S11 and Gates 1/2 | FAIL on conformance and provenance | The earlier fixture correction **FIND-R12-09** stays closed. **FIND-R2-05** closes with the real wrapper fixture. Changed-item Rustdoc and missing exact executed proof or benchmark lineage remain **FIND-R12-11** and **FIND-R2-04**. |
| Iceberg compaction extraction | FAIL | Forge uses the extracted rewrite core for Vortex. The existing Parquet production control remains. Variant preflight now starts before the first attempt cancellation check. **FIND-R3-01**. |
| Hot-path audit changes | Reviewed within affected rows | Observed source and focused assertions for nullable UTF8 validity and Binary dtype, warm prefix-scan removal, retained offsets, refusal identity and pause/drain wakeup. These are real fixes. The original reader memory owner and related evidence remain open under S3–S5. |

## Verification and TDD

`mise run fmt:check` passed. The reviewers reran the argument fixture, confirmed five groups pass, and reproduced the missing environment arguments with the same fixture on R2. Two Redux tests, four Oracle journeys, and one fresh migration check passed through the managed runners. Optional SDK/server reruns stopped during compilation before test selection. Exact commands and run identifiers are in the [primary report](task-review-behavior.md). The review used current locked resolution and read the saved benchmark runs. Independent execution covered the focused checks above. The integrated ClickBench sequences and full Gate 1 suite were not rerun.

Gate 2a's saved [one-file result](../../../../../target/benchmarks/clickbench/20261209t005916776z/summary.md) records 43/43 with DataFusion parity. Gate 2b's [fresh-load log](../../../../../target/benchmarks/clickbench/20261209t005950664z/server-load.log), persisted five-file state and [profiled result](../../../../../target/benchmarks/clickbench/20261209t010014014z/summary.md) provide mutually consistent load evidence and 43/43 query completion. `capacity profile` confirmed the reported active Vortex frames in 16,286 `tokio-rt-worker` samples. The saved benchmark summaries identify Wyrd `690ca01958` and mark it dirty. Current docs-only changes, the supplied handoff and present dependency resolution corroborate the stated source identity. The missing contemporaneous command/build and fork-resolution records leave full lineage unverified. The exact Gate 1 aggregate and focused execution claims have only partial supporting outputs. [Gate evidence audit](gates-evidence.md).

R3 has test commits before several corresponding source changes. The available historical outputs do not establish the required assertion RED and unchanged GREEN for each R3 case. The current wrapper's predecessor failure establishes test sensitivity. It does not establish historical order. Preserve R2's recorded S6/S7 TDD violations. Behavioral findings and runtime proof remain independent of that history.

## Deployment authority and convergence

The maintainer chose delayed, age-and-reachability cleanup with a bounded publication lifetime. The [cleanup companion](../../specs/phase1-2-bulk-orphan-cleanup.md) still marks exact rollout scope and policy draft. Production has a default-off activation control. The in-process pause/drain fixture does not establish a deployment-wide procedure or its owning authority. The maintainer instructed the implementation to edit the existing SQL migration in place. Fresh-schema execution is verified. Acceptance for a database that applied the predecessor migration requires an explicit scope decision and a supported upgrade path. This operational limit is separate from the source defects in the experimentally qualified path.

The remaining work concentrates at shared owner boundaries and a few tests that permit false greens. Several paths now contain the intended mechanism. Follow their outputs through normal admission, planning-first scan, actual streamed terminal and durable recovery before accepting those rows. The compaction cancellation issue was introduced by the extraction. There is one [bounded R4 task](phase1-2-R4-close-gate-3.md) with fixed test entry points and assertions. Gate 3 acceptance is still required before Gate 4 and Phase 3.

All three reviewed candidate trees and the local repository supplying the compaction Git object retained their initial fingerprints outside the review directory. All three committed diffs passed `git diff --check`. The release handoff still calls for promoting the two fork branches before release.
