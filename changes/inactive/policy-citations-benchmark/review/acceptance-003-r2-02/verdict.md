# TASK-003 · Acceptance remediation review

**ACCEPTANCE_FIX_REQUIRED** · [Original task and revised proof](../../tasks/TASK-003-citation-precision.md) under [approved revision 2](../../spec.md). This verdict assesses the tests before implementation. It makes no production correctness or performance claim.

## Immutable subject

One Wyrd repository at WORKING_TREE. [Architecture](../../../../../architecture/wyrd-design.md#verifier), [testing rules](../../../../../TESTING.md) and [workflow](../../../../spec-driven-development.md) govern. The [previous verdict](../acceptance-003-r2-01/verdict.md) identifies the initial dirty base and first candidate. The previous dirty files and tasks were captured separately before this revision. Files clean at that point were compared with HEAD. The previously modified hosted workspace test file gained only appended tests. Existing Cargo, architecture, sandbox and hosted production changes are outside the acceptance delta.

| SHA-256 unless noted | Identity |
|---|---|
| HEAD commit | `f7aedde3cfc531952a18438f234c5457324bf602` |
| Before test authoring, tracked | `ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9` |
| Previous candidate, tracked | `58face3aa1707917e78fa3f576ab17055673c1c30e8a548343b0fad01d37ae39` |
| Previous candidate, 30 untracked inputs | `bcd2ea9a215932a5ee04757d9da09a36170f7ce60859419024eee67089129acb` |
| Revised git diff --binary HEAD | `21e38b2172ed5906a056e69fe534d13b18aa7d57b0ce0faa0f7981100565ba6e` |
| Revised 39 untracked inputs | `99b37629c087c83eeca5f3f0cf8b71ca06ade25be440deff8a621f0a25b123a3` |
| [Shared test snapshot](../../tasks/TASK-001-policy-acceptance.md#shared-source-and-commands) | `f8099c27e569f341e25e614c266a5ce28d6f4ac8c4497db234c8d6e2e0931fa9` |

Untracked inputs use the previous verdict's sorted raw path, NUL and raw file digest procedure, excluding only this packet's review directory. The pins matched across review.

## Independent assignments

A fresh [ponytail-rev](findings-validation.md) checked prior closure, affected paths, controls, execution and coverage. [Invariant review](task-review-invariant.md) rechecked reference lifetime, reservations and comparative I/O. [System review](task-review-system.md) rechecked repair, failure propagation and settlement. The prior behavior review supplied the unchanged context. The revisions change tests, fixtures and task evidence only. No new production abstraction, authority or persistence boundary warranted further specialist assignments.

## Reconciled proof matrix

| Task and approved requirements | Producer, consumer and distinguishing evidence | Acceptance |
|---|---|---|
| 1 · R1–3, R8, A1 | FIND-003-1 closure CONFIRMED. verifier/mod.rs 1240–1384 exercises both declaration boundaries, independent conflicts, defaults and transforms. Python 3636–3681 compares live and retained claims by ID across whole, root, located, exact and page evidence. blocks_agent.rs 1950 onward alternates precision against agent.rs 425–447. Engine tests 2012–2108 reverse supported siblings and fanout identities through checkpoint recovery. Client verifier.rs 582, Python definitions.rs 1090 and TS definitions.ts 254,2305 currently expose only required citations. | PASS |
| 2–3 · R5–6, R8, A2–3 | FIND-003-5 closure CONFIRMED. Probe at Python 1529–1545 declares checked-in passage-desk, strict, judge, open and precision fixtures under fixtures/cards/artifact_workspaces. The random original remains independent. conftest.py 515–579 selects returned IDs and varies only scripted model answers. | PASS |
| 2 · R2, R5–7, A3 | Python 2190–2284 and 3684 onward exercise search, read, nested tools, exact opening, projection, narrowing, retry and recorded evidence. Agent integration 2030–2360 contrasts local, stale, foreign and unknown IDs, scrubbed repairs and one-shot faults. Engine 2253–2375 checks retained PR extraction and settlement failures. The CSV final-window bypass remains. | FAIL FIND-003-2 |
| 3 · R4, R6, R8, A2 | FIND-003-3 closure CONFIRMED. Python 2130–2240 and 2288–2316 compare strict and enabled direct and queued results with independent readback, model counts, missing input, invalid output, spoof and provider errors. Engine 2141–2245 checks settlement at 0.50 and 0.51 through recovery. Server engines.rs 177–201 isolates drift. | PASS |
| 4 · R7, A4 matched work | pg_citation_index.rs 1104–1144 and 2499–2778 bracket actual hosted engine work with SQL and HTTP calibration, inventory reads, storage completions, extraction, hit, wait and per-turn GET assertions. Explicit cold, warm and oversized controls passed. Hosted tools.rs 542–565,1054–1067 dispatch blocking work. Workspace 1510–1544 and Vala tools.rs 495–515 lock only around synchronous emission. No production waits added here. Recheck Scribe and Vault in production source, outside these counters. | PASS |
| 4 · R7, A4 custody and output | Workspace 3199 onward and tools/pg_tests.rs 1093 onward expose generic lifetime, rollback and retry failures. The pressure and metadata controls leave the admission and copy-order gap above. | FAIL FIND-003-4 |

## Execution and test-first history

FIND-003-1, FIND-003-3 and FIND-003-5 are closed for proof design. FIND-003-2 and FIND-003-4 remain open for final-window enforcement and reservation before copying. No runtime work released. The first review preceded the revised tests. No implementation intervened.

The independent rerun covered eight selections, 30 Rust cases and nine Python cases. Eleven Rust cases and the Python raw PDF control passed. Four Python cases stopped in fixture declaration and four in test declaration. Existing owners exposed missing retained charges, premature release and undelivered IDs. New declaration and detail failures prevent conclusions about later runtime branches. Explicit comparison and restart controls passed. Two additional experiment discovery checks stopped before artifacts.open on a card versus card_ref mismatch. The direct opening control passed. No broad deferral applies to these existing entry points.

The [validation record](findings-validation.md) owns finding dispositions and supporting evidence. Acceptance review stops here. No implementation review or benchmark was run.
