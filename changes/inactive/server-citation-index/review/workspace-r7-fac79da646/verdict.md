# TASK-001-R7 workspace ownership · PASS

All five [prior findings](findings-validation.md) close. No R8 task is needed. This verdict covers the [R7 correction](../workspace-44702e7b20/TASK-001-R7-workspace-ownership.md) to the [R6 assignment](../offline-58760637ef/TASK-001-R6-staged-cleanup.md) within [approved revision 1 REQ-003](../../spec.md) and [TASK-001 scenario 3](../../tasks/TASK-001-server-citation-index.md). The wider citation change and live pilot remain outside this verdict.

## Reviewed source and authority

- Wyrd cumulative base `58760637ef900dd9fa183006d2e34c43cadb6425`, prior and unchanged branch HEAD `44702e7b2046b1ba595e6911b8ca3160293ff1d8`, local snapshot `fac79da6466713fee5e80b199c374bc261594c6b`. The direct diff matches the recorded Cargo and crates SHA-256 `59164a8d7dc6545debb5c12dc0b29ece81b369f3da9bd48900050bcf957464ca`. Tracked files matched the snapshot throughout review.
- Monty cumulative base `e54ecafaad8323d88ded7ca2a73ede62d30cf441`, prior `57ed76db99f3961c099a43568336a35362694250`, candidate `d9ed13dc4e59f07ad36da416629cf844d6b1878f`. Local HEAD and origin/wyrd-production match the candidate and tree `e205c682ff9e84d9f3af28cde4927990cd120225`. All six Wyrd manifest and lock sources use that revision.
- Wyrd design lines 2984–2999, 3049–3077 and 3099–3155, Bifrost design 1658–1672 and 1754–1756, verifier-code-mode REQ-013, REQ-029 and lines 783–788, verification-agent-evidence-context REQ-014, both AGENTS.md files, Wyrd Rust guide 233–241 and repository testing, style and change rules govern this slice.

Fresh ponytail-rev independently traced the changed owners, callers, evidence and prior closure. The [R6 review](../workspace-44702e7b20/verdict.md) supplies behavior, invariant, domain, system and maintainer coverage for unchanged paths. The correction reuses the existing ledger, private create and stop observer. Authorization, dispatch, persistence and recycling are unchanged. The fork delta is documentation only. Those boundaries and the narrow dependency repin leave no additional specialist or separate repository review gap.

## Reconciled REQ-003 scenario 3 coverage

Execution names refer to the R7 task’s recorded selectors and logs under `/tmp/wyrd-r7-44702e7b20/`. Source and assertion details are in [validation](findings-validation.md).

| Boundary | Implementation and evidence | Result |
| --- | --- | --- |
| R6 stage 1 and R7 A · FIND-001-25 | Monty types and pool READMEs, quickstart line 159, os and checkout exports. lintmd, mdocs and testdocs-final include the compiled example. Carry forward the unchanged fork’s 23 classification and pool cases including cancellation and oversized fallback. | PASS |
| Stage 2 and R7 B · FIND-001-21 | Sandbox service, attributed sibling and resume. sandbox_worker observes success, cancellation, Busy and recovery. b-log passed 4 and hosted-pg repeated the worker cases with nested calls, shutdown and deadlines. | PASS |
| Stage 3 and R7 C · FIND-001-22 | StagedWrite preparation through Invocation and Vala. workspace/tests verifies failed creation and recovery. c-log passed 4 and combined repeated the test with existing limits and cleanup cases. | PASS |
| Stage 3 and R7 D · FIND-001-23 | PreparedDownload through both blocking writes and staged cleanup. combined passed 76 with repository Postgres including the two-branch cancellation test, digest rejection and scratch recovery. | PASS |
| Stage 3 and R7 C–D · FIND-001-24 | Placement and stage_into rustdoc checked against publication, transfer and cleanup. Wyrd formatting and affected Clippy passed. | PASS |
| Stage 4 and R7 E · consumers and scope | hosted-pg passed 25 including publication, Artifact, tenant, retry, coalescing and one-versus-fifty citation observations. Rust, Python and TypeScript logs passed 1, 3 and 1 focused journeys. storage-log passed both GCS and Azure misleading-hash cases. Prior unchanged source and assertion locations remain applicable. | PASS |

## Wait audit, convergence and limits

The reply path adds a borrowed footprint calculation and immediate ledger operation before the existing CPU wait. No access guard spans that wait. The download path changes only the error conversion on the existing open. No extra SQL, Bifrost, object-store, Scribe, Vault or public HTTP waits, per-row work, schema, SDK or wire changes arise. The extra object deletion belongs solely to the cache-hit test.

R7 closes the R6 accounting omission, private-create regression, live cancellation proof gap and missing documentation within the existing owners. No new regression or expanded expectation emerged. I checked direct diffs, whitespace, identities and recorded execution evidence without repeating builds, benchmarks or live calls. The Monty doctest linker failure was resolved by selecting the virtual environment’s Python library for the final suite. The site logged unrelated anchor notices. Monty Clippy evidence covers all features, with the earlier telemetry-disabled limitation unchanged. Wyrd remains a local snapshot.
