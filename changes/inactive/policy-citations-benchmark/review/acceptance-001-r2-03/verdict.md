# TASK-001 · Acceptance remediation review

**ACCEPTANCE_READY** · [Original task and revised proof](../../tasks/TASK-001-policy-acceptance.md) under [approved revision 2](../../spec.md). This verdict assesses the tests before implementation. It makes no production correctness or performance claim.

## Immutable subject

One Wyrd repository at WORKING_TREE. [Architecture](../../../../../architecture/wyrd-design.md#verifier), [testing rules](../../../../../TESTING.md) and [workflow](../../../../spec-driven-development.md) govern. The [previous verdict](../acceptance-001-r2-02/verdict.md) identifies the initial dirty base and first revision. The previous dirty files and tasks were captured separately before this revision. Files clean at that point were compared with HEAD. The previously modified hosted workspace test file gained only appended tests. The server test allocator was moved from test_support.rs to a shared test-only module. Existing Cargo, architecture, sandbox and hosted production changes are outside the acceptance delta.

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

A fresh [ponytail-rev](findings-validation.md) checked prior closure, affected paths, controls, execution and coverage. The [previous domain review](../acceptance-001-r2-02/task-review-domain.md) supplied the specific alias counterexample. The one-expression change left the compiler and declaration owners intact, so no additional discovery was needed. The prior behavior review supplied the unchanged context. The revisions change tests, shared test support and task evidence only. No new production abstraction, authority or persistence boundary warranted further specialist assignments.

## Reconciled proof matrix

| Scenario and authority | Source, consumer and observation | Result |
|---|---|---|
| 1 · P1/P2/R8/AP1 | verifier/mod.rs:1198–1239 checks exact whitespace-bearing wire data and requires decoding before path and rule checks for three invalid references. Two selected, 876 skipped. Deferred-slot control passed. Unknown policy at 1210 blocked subsequent assertions. Inspect generated Check closure and tier isolation on the implemented candidate. | PASS |
| 2 · P2/P3/AP1 | Authenticated editor POST through cards/routes.rs:552–583 and service.rs:817–856,2343–2372 reaches decoding before Verifier validation, graph planning and DeclarationWriter. pg_card_declaration_route.rs:8637–8818 accepts the matching control and rejects changed path, rule and leaked detail. All 26 requests returned 400 and passed five tenant-scoped zero counts at 2591–2635. Two malformed cases matched on unknown policy. The other 24 reported the registry code at the final assertion. Inspect synchronous compilation before transaction opening at candidate review because rollback could also leave zero rows. | PASS |
| 2 · P1/P2/P3/AP1 | Lines 8680–8789 retain language, shape, binding, schema, field presence, overload, syntax, result and limit cases. The alias mismatch explicitly reported unknown policy instead of WYRD_SPEC_400_VALIDATION at spec.requirements[0].check.source with policy_unresolved_identifier. The full response must omit the private marker. | PASS |
| 3 · P1/P3/P6/AP1/AP3 handoff | policy/acceptance.rs:19–end passes actual compiler output to the evaluator and compares independent outcomes for nullable references, dynamic keys, guards, operators, macros, maps and checked numeric boundaries. Expansion counts and 65,536/65,537-byte and depth 64/65 pairs cover work and limits. Zero selected, 114 skipped. TASK-002 owns successful registration and runtime integration. TASK-005 owns wider surface and profile verification. | PASS under deferred exception |

## Execution and test-first history

FIND-001-2 is closed. The revised HTTP request now uses the retired implicit input alias against the bound slot m. The earlier FIND-001-1 and FIND-001-3 proof decisions stand. The second revision closes the remaining admission case with no new finding or change in scope. This releases only TASK-001's approved implementation scope.

Both declaration tests reached the expected missing-policy failure before production work. The deferred-slot control passed. All seven unlinked compiler cases and their mutation controls remain mandatory at candidate review. Zero selection does not demonstrate execution. The ordering of synchronous compilation before the registration transaction also requires candidate inspection.

The [validation record](findings-validation.md) owns finding dispositions and supporting evidence. Acceptance review stops here. No implementation review or benchmark was run.
