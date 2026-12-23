# TASK-001 offline review

**FIX_REQUIRED** for SPEC-server-citation-index revision 1. Both Astra reports require corrections. The maintainer deferred the live pilot. No live result or full task signoff is claimed.

## Subject and responsibilities

The common base is `7583880a48539519a6f202cf4afb644251ed9981`. The reviewed candidate is `fb90e870f5c5acffb8007dcb7acf2431b991798a` (tree `3693fef9ef094649201da874e60d50aa72eee1ea`), an unreferenced review snapshot over `2c78f06048ca1c23bcc8470542df0ad9add6198e`. It includes the uncommitted implementation, tests, generated documentation and [task evidence](../../tasks/TASK-001-server-citation-index.md). The snapshot excludes the unrelated local harness and review reports. The branch and normal index were unchanged. The snapshot is local and may eventually be pruned.

Two separate read-only gpt-6.3-astra remediation reviewers inspected the same source. The [server review](server-proof.md) compared against `88fdba0788db4558fd1945ce97cf1b6d2daf96d5` and handled lifecycle, accounting, concurrency, storage, waits, isolation, gate corrections and authority. The [SDK review](sdk-proof.md) compared against `2c78f0604` and covered all client surfaces, projections, docs and the offline benchmark. The reports contain the detailed line references, prior dispositions and review limits. Separate [validators](findings-validation.md) checked each report against source. These assignments cover the affected boundaries without a third discovery pass.

The [approved spec](../../spec.md), Wyrd design sections on Artifact uploads, evidence and tools, and verifier-artifact-workspaces revision 4 govern this review. The server wait audit identifies one cache GET on memory miss and a create-only PUT on a cold build under the approved storage exception. Source acquisition and authorization retain their own budgets. No new PostgreSQL, Bifrost, Vault or public API wait was identified.

## Execution

The focused offline selectors in the task passed, including 4 Rust, 11 Python and 3 TypeScript integration journeys, 2 CLI tests, 18 Python and 10 TypeScript authoring tests, 14 offline benchmark tests, 31 hosted workspace and inspection tests, 26 storage cases and both Experiment gate journeys. Earlier task evidence records 117 focused tests. Reviewers inspected that evidence without rerunning it. The initial Rust zero-selection run was discarded. The final Rust journey rerun executed the renamed PDF test.

Rust, Python and TypeScript formatting and lints, type and stub checks, N-API, codegen, dependencies, tenant isolation, docs, diff and scope checks passed. The docs drift check regenerated against a temporary index containing the candidate’s generated files. Floci covered GCS multipart and misleading hashes. GCS conditional overwrite refusal remains cloud-only. No paid or live tests ran.

## Reconciled results

| Scenarios | Requirements | Result |
| --- | --- | --- |
| 1. Raw documents through validation | 001, 002 | Passed across the tested surfaces, including nested calls and refusals. |
| 2. Restart and persistent reuse | 001, 004 | Ordinary restart passed. Large sparse CSVs can trigger fresh extraction after publication (FIND-001-10). |
| 3. Build safety and read budget | 001–004 | Consumer allocations and repeated reads across aliased slots remain open (FIND-001-1 and FIND-001-11). |
| 4. Canonical fidelity and confinement | 005 | Tested coordinates, quote validation and selection passed. The persistent size issue still affects reuse. |
| 5. Thin clients and server ownership | 006, 007 | Passed for loader, SDKs, CLI and parser ownership. |
| 6. Authority and docs | 008 | Passed. |
| 7. Offline comparison | 009, 010 | Corpus and mock mounts passed. Prompt comparison misses additional instruction text (FIND-001-12). Live proof deferred. |

The original reports numbered their findings independently. Server FIND-001-2 through -9 and SDK FIND-001-1 through -6 are closed. Server FIND-001-1 remains open at the projection stage. SERVER-NEW-1, SERVER-NEW-2 and SDK-NEW-1 map to FIND-001-10, -11 and -12 respectively. The three new cases extend coverage of existing requirements. No contract change is needed. See the [remediation task](TASK-001-R1-offline.md).
