# TASK-001 · Acceptance remediation review

**ACCEPTANCE_FIX_REQUIRED** · [Original task and revised proof](../../tasks/TASK-001-policy-acceptance.md) under [approved revision 2](../../spec.md). This verdict assesses the tests before implementation. It makes no production correctness or performance claim.

## Immutable subject

One Wyrd repository at WORKING_TREE. [Architecture](../../../../../architecture/wyrd-design.md#verifier), [testing rules](../../../../../TESTING.md) and [workflow](../../../../spec-driven-development.md) govern. The [previous verdict](../acceptance-001-r2-01/verdict.md) identifies the initial dirty base and first candidate. The previous dirty files and tasks were captured separately before this revision. Files clean at that point were compared with HEAD. The previously modified hosted workspace test file gained only appended tests. Existing Cargo, architecture, sandbox and hosted production changes are outside the acceptance delta.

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

A fresh [ponytail-rev](findings-validation.md) checked prior closure, affected paths, controls, execution and coverage. [Domain review](task-review-domain.md) rechecked typed CEL, compiler probes and diagnostic boundaries. The prior behavior review supplied the unchanged context. The revisions change tests, fixtures and task evidence only. No new production abstraction, authority or persistence boundary warranted further specialist assignments.

## Reconciled proof matrix

| Scenario and authority | Actual trigger, consumer and evidence | Acceptance |
|---|---|---|
| 1 · P1/P2/R8/AP1 | verifier/mod.rs:1198–1239 uses real serde, validation and exact whitespace-bearing check equality. Three invalid references must decode before matching path and rule. Two selected, 876 skipped. Deferred-slot control passed. Unknown policy at :1210 blocked later assertions. Inspect generated Check closure and dependency isolation on the implemented candidate. | PASS |
| 2 · P2/P3/AP1 diagnostics and no writes | Editor POST via :1826 → cards/routes.rs:552–583 → service.rs:817–856,2343–2372. Decoding precedes Verifier validation, graph planning at :1596 and DeclarationWriter. One selected, 656 skipped. Final assertion :8818 saw 24 authored errors misclassified as registry refusals. Both malformed rows matched on unknown policy. All 26 returned 400 with five zero counts each. Controls completed. | PASS |
| 2 · P2/P3/AP1 admission variants | :8680–8789 varies language, malformed shape, source, reserved name, nested, step, unknown and media bindings, missing and unsupported schemas, cycles, union, pattern, positional constraints, optional and incompatible keys, overloads, syntax, result, size and depth. Valid typed counterparts appear in the compiler tests and the TASK-002 public success case. | PASS |
| 2 · P1/P2/AP1 implicit alias | :8740 misses the specific previously supported alias. See FIND-001-2. | FAIL |
| 3 · P1/P3/P6/AP1/AP3 handoff | policy/acceptance.rs:19–end covers nullable local references, guarded and unsafe keys, actual expansion counts, 65,536/65,537 bytes, depth 64/65, operators, lazy and nested macros, invalid overloads, map representations, checked division, signed limits and adjacent integers near 2^53. Zero selected, 114 skipped. Execution and controls deferred as stated above. TASK-002 owns public success and execution. TASK-005 owns integrated projections and profile publication. | PASS under deferred exception |

## Execution and test-first history

FIND-001-1 and FIND-001-3 are closed for proof design. FIND-001-2 remains open for the implicit input alias. No runtime work released. The validator reran all three selections. The declaration boundary failed as expected. Transaction ordering requires source inspection at candidate review. The seven unlinked CEL cases must execute with their failure controls when the compiler is ported. Zero selected provides no execution evidence. The first review preceded these test-only revisions and no implementation intervened.

The [validation record](findings-validation.md) owns finding dispositions and supporting evidence. Acceptance review stops here. No implementation review or benchmark was run.
