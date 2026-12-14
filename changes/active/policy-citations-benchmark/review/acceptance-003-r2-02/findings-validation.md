# TASK-003 acceptance remediation validation · revision 2

**ACCEPTANCE_FIX_REQUIRED** for two residual evidence gaps. No spec decision or production defect is asserted.

## Subject and scope

I reproduced the Wyrd WORKING_TREE pin at HEAD `f7aedde3cfc531952a18438f234c5457324bf602`. SHA-256 values follow.

| Input | SHA-256 |
|---|---|
| Binary HEAD diff | `21e38b2172ed5906a056e69fe534d13b18aa7d57b0ce0faa0f7981100565ba6e` |
| 39 untracked inputs using the prior verdict method, excluding packet reviews | `99b37629c087c83eeca5f3f0cf8b71ca06ade25be440deff8a621f0a25b123a3` |
| TASK-001 shared test snapshot | `f8099c27e569f341e25e614c266a5ce28d6f4ac8c4497db234c8d6e2e0931fa9` |
| Approved spec | `7642e2ab2fe898d7aa506d6a95ad75e38d9a292e37f3bfd2276f43564d7aa721` |
| Revised TASK-003 | `8aa71181e68199b036aaa5ea371d302c3e678f270293dd6bcbf65475bbdc41b6` |

Compared [prior review](../acceptance-003-r2-01/verdict.md) and its reports, the prior dirty files and task in /tmp/pc-r2-accept-before, HEAD for other tracked paths, and the eight new Cards. The prior tracked diff was `58face3aa1707917e78fa3f576ab17055673c1c30e8a548343b0fad01d37ae39`. Hosted workspace/tests.rs adds only the tests after the prior line 3191. Dependency, architecture and production changes belong to the starting tree. The adjacent CEL proof is outside this review. No bundled TASK-003 production changes or late review identified.

Applied [spec r2](../../spec.md), [task](../../tasks/TASK-003-citation-precision.md), Verifier authority at architecture/wyrd-design.md 2328–2442, tenant and storage boundaries, root and SDK rules, TESTING.md 341–357, maintainer style and connected-proof rules. The [system review](task-review-system.md) including the focused window check and [invariant review](task-review-invariant.md) address the affected runtime boundaries. The prior fixture analysis was rechecked against the new Cards. No additional expertise gap identified.

## Execution and limits

Reran all eight commands verbatim in task order with the isolated repository Postgres compose file /tmp/review2-python.yml. Counts below are selected and passed. Logs are /tmp/closure003-1.log through /tmp/closure003-8.log in order.

1. Spec 4/2. Default and transform round trips plus deferred-slot control passed. Unknown field did not identify the bad level, and waiver decoding failed.
2. Engine 5/2. Mandatory siblings and fanout plus optional classification passed. Three cases stopped on waiver or precision.
3. Agent 8/2. Existing reference-format and correction controls passed. Six precision cases stopped at decoding.
4. Drift 2/1. Existing control passed. The new detail failed to decode.
5. Workspace 3/1. Reservation callback control passed. UTF-8 delta was 0 versus 3,999 bytes and surviving-reader usage 0 versus 88.
6. Workspace-free open 2/0. A refused ID resolved. The surviving reader retained less than 32,768 bytes after the calibrated allocation refusal ran.
7. Citation index 6/3. PDF restart, grouped documents and explicit cost calibration passed. The automatic, CSV and repeated cases stopped on precision.
8. Python 9/1. The real explicit PDF journey passed. Four setup errors and four failures were at Card loading. No passage assertion executed in those eight cases.

This is declaration or detail RED where reached and separate behavioral RED at the ledger. The loader failures do not establish a hosted RED. Passing rows below assess the proof design and applicable controls only. The existing issuance, review, resolution and settlement entry points are executable. The wholly new capability exception cannot defer missing assertions there. No extra historical RED is required. TASK-004 owns resident comparisons and TASK-005 owns integrated language journeys and projections.

## Retained findings

**FIND-003-2 · REVISED · EVIDENCE_GAP · scenario 2, R5–R6, A3.** At pg_citation_index.rs 2785–2815 and 2827–2922 the search ID is for a quotable 1,000-scalar window. The suffix occurs uniquely on the same physical line outside that window. The first reply correctly tests review, but every corrected reply substitutes a valid in-window quote. Python 2242–2284 exhausts an alteration absent from the original or an unresolved ID. Lines 3684 onward reject entire projected rows, including visible values. None distinguishes a final resolver that accepts any authentic substring of the whole line after correctly enforcing the window during repair. Vala blocks/agent.rs 827–855 and 946–1019 currently resolve separately. Hosted evidence.rs 1229–1275 validates the original location and cannot restore the missing window constraint. A final answer could therefore retain evidence outside its issued selection.

Keep the successful CSV repair. Add a budget-ending variant under the same CSV selector that persists with the unique suffix under the long search ID after indexed correction. Require actual final-turn exhaustion, inconclusive settlement, no accepted data, detail or citations, and a canonical rejection at the original line with a safe reason. Keep the valid narrowing control. This tests the existing selection rule at the second site and requires no new product behavior.

**FIND-003-4 · REVISED · EVIDENCE_GAP · scenario 4, R7, A4.** At pg_citation_index.rs 2934–3022, 512 references and 16 KiB process headroom establish pressure. The serialized input already exceeds that headroom. Busy with unchanged index counts can follow an unrelated early refusal or copying every quote before trying to charge. Neither proves admission followed by refusal before the excess output copy. Workspace/tests.rs 3289–3332 offers only citation metadata. A later byte delta cannot detect copying text before reserving it. The new lifetime tests use default registries or sessions without selecting passage policy. Their results cannot distinguish divergent default and passage behavior.

At the existing resolution boundary use admitted compact IDs whose expanded quotes cross the actual output budget with unrelated capacity available. Observe entry, reservation and payload copies or allocations with fitting and over-limit controls. Require refusal before the first excess copy, no residual charge and successful retry. Cover both consumers if distinct. At workspace emission leave room for metadata but insufficient room for displayed bytes and verify no payload copy, publication or residual charge. Bind these owner probes to the actual passage path while preserving the separate default control at workspace/tests.rs 2078–2130. Reuse the calibrated open allocation pattern where applicable. An instruction to add a probe after implementation does not supply this proof.

## Reconciled coverage matrix

| Task and approved requirements | Producer, consumer and distinguishing evidence | Acceptance |
|---|---|---|
| 1 · R1–3, R8, A1 | FIND-003-1 closure CONFIRMED. verifier/mod.rs 1240–1384 exercises both declaration boundaries, independent conflicts, defaults and transforms. Python 3636–3681 compares live and retained claims by ID across whole, root, located, exact and page evidence. blocks_agent.rs 1950 onward alternates precision against agent.rs 425–447. Engine tests 2012–2108 reverse supported siblings and fanout identities through checkpoint recovery. Client verifier.rs 582, Python definitions.rs 1090 and TS definitions.ts 254,2305 currently expose only required citations. | PASS |
| 2–3 · R5–6, R8, A2–3 | FIND-003-5 closure CONFIRMED. Probe at Python 1529–1545 declares checked-in passage-desk, strict, judge, open and precision fixtures under fixtures/cards/artifact_workspaces. The random original remains independent. conftest.py 515–579 selects returned IDs and varies only scripted model answers. | PASS |
| 2 · R2, R5–7, A3 | Python 2190–2284 and 3684 onward exercise search, read, nested tools, exact opening, projection, narrowing, retry and recorded evidence. Agent integration 2030–2360 contrasts local, stale, foreign and unknown IDs, scrubbed repairs and one-shot faults. Engine 2253–2375 checks retained PR extraction and settlement failures. The CSV final-window bypass remains. | FAIL FIND-003-2 |
| 3 · R4, R6, R8, A2 | FIND-003-3 closure CONFIRMED. Python 2130–2240 and 2288–2316 compare strict and enabled direct and queued results with independent readback, model counts, missing input, invalid output, spoof and provider errors. Engine 2141–2245 checks settlement at 0.50 and 0.51 through recovery. Server engines.rs 177–201 isolates drift. | PASS |
| 4 · R7, A4 matched work | pg_citation_index.rs 1104–1144 and 2499–2778 bracket actual hosted engine work with SQL and HTTP calibration, inventory reads, storage completions, extraction, hit, wait and per-turn GET assertions. Explicit cold, warm and oversized controls passed. Hosted tools.rs 542–565,1054–1067 dispatch blocking work. Workspace 1510–1544 and Vala tools.rs 495–515 lock only around synchronous emission. No production waits added here. Recheck Scribe and Vault in production source, outside these counters. | PASS |
| 4 · R7, A4 custody and output | Workspace 3199 onward and tools/pg_tests.rs 1093 onward expose generic lifetime, rollback and retry failures. The pressure and metadata controls leave the admission and copy-order gap above. | FAIL FIND-003-4 |
