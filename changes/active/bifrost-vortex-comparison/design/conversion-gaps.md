# Remaining Vortex conversion gaps

Status: implementation proposal complete; maintainer agreement pending

## Purpose and scope

Identify the implementation decisions still unresolved by the broad
[Vortex research](vortex-research.md), then investigate them against the
actual Bifrost owners. This is design research, not implementation authority.
No production edits, dependency changes, builds, tests, or benchmarks are
authorized by this investigation.

The agreed candidate covers Scribe -> publication/Iceberg promotion -> Oracle.
Compaction, full-text search, existing-file migration, rollout and time
estimates are excluded. Nothing has shipped. Preserve the proposed two-task
split: implement/verify the candidate, then benchmark/report it.

Reference Wyrd revision: `9acfd46d4536729ba9e87e8e2a534f61431152a6`.
Reference Vortex source: `fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915`.
Record any newer source or fork revision explicitly rather than mixing claims.

## Identified gaps

| Gap | What is known | What the investigation must determine |
|---|---|---|
| Dependency and adapter compatibility | Wyrd uses DataFusion 55.1 rebased onto Arrow 60; upstream Vortex adapters do not directly establish compatibility. | Which Vortex revision/edition to use, exact API mismatches against our checked-out forks, smallest adapter/fork patches, and whether any shared dependency change is genuinely necessary. |
| File identity and native metadata | Vortex HEAD supports keyed metadata segments; Bifrost verifies tenant, exact schema fingerprint and Iceberg field IDs from files. | A concrete native representation and pre-decode validation path for all required identities, including nested field IDs and retained table schema matching. Establish API availability at the chosen revision. |
| Bounded staged and final encoding | Current Scribe sorting, staged artifacts, external merge, streaming upload and claim custody are Parquet-specific in several places. | Exact Vortex writer/read APIs and the smallest owner changes to preserve sorting, encoded artifact bounds, checksums, cancellation, staged merge and recovery without extra request waits or ad hoc runtimes. |
| Variant and physical pruning | Vortex supports canonical Variant but has export limitations; Bifrost learns layouts and uses actual Parquet leaves for residual/pruning evidence. | Exact Bifrost type/operator coverage, representation-specific failures, replacements for learned shredding/residual statistics and declared Bloom/layout policies. Identify semantic parity separately from physical optimization equivalence. |
| Iceberg metadata and promotion | Bifrost reconstructs exact DataFile evidence from Parquet footer metadata; upstream Vortex integration is unfinished. | Concrete FileFormat, manifest read/write, writer-derived DataFile metrics, schema/partition/sort IDs, v3 row lineage and snapshot-scan changes in our Iceberg fork. Show how promotion re-derives trusted file evidence without pretending Vortex is Parquet. |
| Oracle execution and resource ownership | Current scans enforce tenant proof and combine footer/range caching, nested planning, scan sizing and distributed source resolution. | Select the actual native scan API/path, map process cache and content identities, preserve output streaming and cancellation, and integrate CPU, memory and node-wide object-store limits. Determine whether the distributed codec needs changes. |
| Recovery and authority transition | Existing WAL/claims/publication fences and promotion handoff should remain the durable owners. | Every local artifact reader/manifest/checksum assumption requiring changes, failure/restart paths affected, and the minimal proof that hot-published -> Iceberg authority preserves exact rows. Report any truly necessary persisted/control-plane contract change; do not assume a migration is needed. |
| Experiment verification and accounting | Existing benchmark cases and reporters provide the intended comparison; several inspect .parquet objects explicitly. | Exact owner tests/journeys and fixture shapes for the first integration proof and complete path; format-neutral accounting/setup changes needed in the same harness, including promotion and compaction exclusion. Distinguish static conclusions from executable proof still required. |

## Output required

The completed [conversion analysis](conversion-analysis.md), especially
sections 9–13, now specifies one recommended implementation preserving current
semantics and pruning policies. It defines file-bound identity, independently
readable Variant/List children, versioned persisted Bloom filters, shared
Variant operator semantics, fallible resource ownership, and the connected
patch/proof plan. These are proposals for agreement; compilation, runtime
correctness and performance remain untested.

The [dependency upgrade analysis](dependency-upgrade-analysis.md) subsequently
recommends DataFusion 56.0.0, Arrow/Parquet 60.2.0 and Vortex 0.95.0, retaining
required fork behavior and adding the upgraded Parquet control. It supersedes
the earlier current-graph backport recommendation.

Write a focused implementation analysis in `conversion-analysis.md`, with a
gap-by-gap disposition: resolved from source, proposed decision needing
maintainer agreement, or unresolved with the exact missing evidence. For
each owner, name the concrete existing symbol/API to extend, what it must
produce and consume, affected callers and failure behavior. Include suggested
type/flow sketches only where they settle an important ambiguity; do not
create a generic format framework, formal spec, or task packet.

Recommend the smallest complete connected implementation, identify the first
code change and its correctness proof, and explain where the two tasks can
start without inventing material decisions. Cite immutable upstream sources
and local owner locations. Do not claim static API inspection proves build,
runtime, performance or platform compatibility.
