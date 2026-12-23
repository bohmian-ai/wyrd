# TASK-003 · Acceptance remediation review

**ACCEPTANCE_FIX_REQUIRED** · [Original task and revised proof](../../tasks/TASK-003-citation-precision.md) under [approved revision 2](../../spec.md). This verdict assesses the tests before implementation. It makes no production correctness or performance claim.

## Immutable subject

One Wyrd repository at WORKING_TREE. [Architecture](../../../../../architecture/wyrd-design.md#verifier), [testing rules](../../../../../TESTING.md) and [workflow](../../../../spec-driven-development.md) govern. The [previous verdict](../acceptance-003-r2-02/verdict.md) identifies the initial dirty base and first revision. The previous dirty files and tasks were captured separately before this revision. Files clean at that point were compared with HEAD. The previously modified hosted workspace test file gained only appended tests. The server test allocator was moved from test_support.rs to a shared test-only module. Existing Cargo, architecture, sandbox and hosted production changes are outside the acceptance delta.

| SHA-256 unless noted | Identity |
|---|---|
| HEAD commit | `f7aedde3cfc531952a18438f234c5457324bf602` |
| Before test authoring, tracked | `ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9` |
| Previous candidate, tracked | `21e38b2172ed5906a056e69fe534d13b18aa7d57b0ce0faa0f7981100565ba6e` |
| Previous candidate, 39 untracked inputs | `99b37629c087c83eeca5f3f0cf8b71ca06ade25be440deff8a621f0a25b123a3` |
| Revised git diff --binary HEAD | `da2706a93d9322cbfc5fba90ed2d825234142543f9e41f97750765c46485ea66` |
| Revised 40 untracked inputs | `bce4b8b0132e09f1dfcf09043a9f66424ae8bc05cda43ea5570c49ce4d3abae4` |
| [Shared test snapshot](../../tasks/TASK-001-policy-acceptance.md#shared-source-and-commands) | `e2c7c2d0ded4f1e9cc5b1f188a53cab6d82514f73c01e79590c083e1a3c05078` |

Untracked inputs use the previous verdict's sorted raw path, NUL and raw file digest procedure, excluding only this packet's review directory. The pins matched across review.

## Independent assignments

A fresh [ponytail-rev](findings-validation.md) checked prior closure, affected paths, controls, execution and coverage. [Invariant review](task-review-invariant.md) checked reservation order, lifetime and the new allocation observations. [System review](task-review-system.md) checked repair exhaustion and final selection against recorded evidence. The prior behavior review supplied the unchanged context. The revisions change tests, shared test support and task evidence only. No new production abstraction, authority or persistence boundary warranted further specialist assignments.

## Reconciled proof matrix

| Scenario and authority | Source, distinguishing assertions and closure | Acceptance |
|---|---|---|
| 1 · R1–3, R8, A1 | FIND-003-1 closure carried forward. verifier/mod.rs 1240–1384 checks declaration sites, defaults, invalid combinations and transforms. Python test_verifier_building_blocks.py 3636–3681 compares immediate and saved claims by ID. Engine tests 2012–2108 reverse supported siblings and fanout through recovery. blocks_agent.rs 1950 onward alternates schema precision. TASK-005 retains connected projection checks. | PASS |
| 2–3 · R5–6, R8, A2–3 | FIND-003-5 closure carried forward. Python 1529–1545 and conftest.py 515–579 use checked-in workspace Cards, independently generated originals and tool-issued IDs. | PASS |
| 2 · R2, R5–7, A3 | FIND-003-2 closure CONFIRMED. pg_citation_index.rs 2785–3037 keeps the original search ID and unique line-3 suffix outside its window. Source accepts and records it. Passage either narrows successfully or repeats the suffix through request eight, checking indexed repairs, saved outcome, inconclusive judgment, one canonical scrubbed rejection and absent accepted fields. Skald loop_runtime.rs 733–754 skips final review, so an original-only resolver at Vala agent.rs 609–618,827–855 would fail. Python 2190–2284 and 3684 onward, blocks_agent.rs 2030–2360 and engine tests 2253–2375 preserve nested, opening, projection, retry, PR and error coverage. | PASS |
| 3 · R4, R6, R8, A2 | FIND-003-3 closure carried forward. Python 2130–2240,2288–2316 covers strict and enabled direct and queued outcomes, errors, spoofing and independent reads. Engine tests 2141–2245 verify thresholds and recovered detail. Server engines.rs 177–201 isolates drift. | PASS |
| 4 · R7, A4 matched work | pg_citation_index.rs 1104–1144,2499–2778 retains calibrated cold, warm and oversized comparisons. Explicit and restart controls passed. Hosted tools.rs 542–565,1054–1067 offload blocking work. Workspace issue and registry emission have synchronous lock scopes. No added production waits. Inspect Scribe and Vault separately at candidate review. | PASS |
| 4 · R7, A4 repeated selection | pg_citation_index.rs 3040–3274 tests compact answers below 16 KiB with 64 KiB available. One long and 128 short selections fit. 128 × 997 bytes exceeds capacity. Three turns bypass review and five permit it. The observer reads the ledger before allocation, detects the deliberately early copy, and requires fitting signals under 2 MiB, no excess or unreserved copy on refusal, no further index work and return to baseline. Recheck thread and allocation shape against implemented consumers. | PASS |
| 4 · R7, A4 issuance and lifetime | pg_citation_index.rs 3146–3240,3277–end compares actual source and passage delivery and settlement in both hosted paths. The owner fixtures measure refusal, rollback and surviving readers without distinguishing the requested policy. | FAIL FIND-003-4 |

## Execution and test-first history

FIND-003-2 is closed. The previously accepted FIND-003-1, FIND-003-3 and FIND-003-5 decisions stand. FIND-003-4 remains open only for passage-specific issuance, refusal and cancellation. No runtime work released.

The validator reran selections 5–7. Eight of 17 passed, five exposed current owner behavior and four stopped on unsupported passage declarations. The new source control accepted the original CSV suffix. The allocation calibration, compact source replies and existing default lifetime control passed. No implementation intervened between reviews. No blanket deferral applies.

## Convergence

This second remediation resolved the final-window case and the repeated-output observation. The remaining issue is incomplete setup for an existing obligation. No new requirement or regression was identified. Preserve the controls and drive the measured workspace and workspace-free sessions with the real passage policy through refusal, cancellation and last-reader release.

The [validation record](findings-validation.md) owns finding dispositions and supporting evidence. Acceptance review stops here. No implementation review or benchmark was run.
