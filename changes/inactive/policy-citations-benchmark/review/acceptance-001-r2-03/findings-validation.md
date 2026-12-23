# TASK-001 acceptance validation · revision 2 · third submission

**ACCEPTANCE_READY** for the [TASK-001](../../tasks/TASK-001-policy-acceptance.md) proof under [approved revision 2](../../spec.md). No new finding. The [previous verdict](../acceptance-001-r2-02/verdict.md), [validation](../acceptance-001-r2-02/findings-validation.md) and [domain review](../acceptance-001-r2-02/task-review-domain.md) remain applicable except for the corrected alias case.

## Subject and authority

I reproduced the following Wyrd WORKING_TREE identities using the previous verdict's untracked procedure and the task's shared test command.

| Input | Commit or SHA-256 |
|---|---|
| HEAD | `f7aedde3cfc531952a18438f234c5457324bf602` |
| git diff --binary HEAD | `da2706a93d9322cbfc5fba90ed2d825234142543f9e41f97750765c46485ea66` |
| 40 untracked inputs excluding packet reviews | `bce4b8b0132e09f1dfcf09043a9f66424ae8bc05cda43ea5570c49ce4d3abae4` |
| Shared tests | `e2c7c2d0ded4f1e9cc5b1f188a53cab6d82514f73c01e79590c083e1a3c05078` |

Compared with /tmp/pc-r2-before03 and HEAD for previously clean paths, TASK-001 changed one HTTP test expression and refreshed task evidence. The concurrent citation tests and library test allocator changes do not supply policy fixtures, change declaration handling or alter the assertions. No TASK-001 production change intervened. Root AGENTS, maintainer style, TESTING, the change workflow and architecture/wyrd-design.md:2185–2224 apply. No nested Rust instructions change the scope. The prior CEL specialist's precise counterexample is addressed directly. No new ownership, shared state, persistence or recovery boundary needs another specialist.

## Closure and convergence

**FIND-001-2 closed.** P1's pinned 8218b99765a556b9fbaee8181a935d0bc87f156f policy/mod.rs:507–512 rejects implicit input when the slot has another name. At pg_card_declaration_route.rs:8622–8634 the only declared slot is m and key is a required string. Line 8740 now submits `input.key == 'ok'` instead of `value.key == 'ok'`. A compiler that exposes both m and input would accept this well-typed Boolean comparison. Neither success nor a generic refusal can satisfy the assertion. The malformed alias field remains a separate wire case.

**FIND-001-1 and FIND-001-3 remain closed for proof design.** The comparator, no-write checks and compiler test source are unchanged. The first remediation missed the specific historical alias within the original requirement. This second remediation closes that incomplete fix without expanding scope. No regression or further correction identified.

## Execution and limits

I ran the three exact selections in TASK-001 with WYRD_POSTGRES_COMPOSE_FILE=/tmp/pg-passage-complete.yml for the HTTP run. The fresh complete HTTP run skipped 660, compared with 656 in the supplied log. Both selected the one intended test. The test-first failures show missing policy decoding. They establish neither compiler behavior nor transaction ordering. Earlier reviews preceded production edits and withheld release.

Only scenario 3 qualifies for deferred execution. The unlinked crates/vala/vala-verify/src/policy/acceptance.rs hashes to `fd0d0734b89dbb39319b7e6d7057a88d05bf335f95e7b88cb3ff89bfb8012e23`. At candidate review require all seven exact tests under policy/mod.rs, check the schema.rs observer immediately before recursive descent on a resolved cache miss, and demonstrate failures for lost presence guards, lossy mixed comparisons and absent or duplicate expansions. The depth-one and depth-six maps require each target once and clear thread-local observations between graphs. The isolated observer controls establish no compiler execution.

## Final coverage matrix

PASS assesses proof fitness only.

| Scenario and authority | Source, consumer and observation | Result |
|---|---|---|
| 1 · P1/P2/R8/AP1 | verifier/mod.rs:1198–1239 checks exact whitespace-bearing wire data and requires decoding before path and rule checks for three invalid references. Two selected, 876 skipped. Deferred-slot control passed. Unknown policy at 1210 blocked subsequent assertions. Inspect generated Check closure and tier isolation on the implemented candidate. | PASS |
| 2 · P2/P3/AP1 | Authenticated editor POST through cards/routes.rs:552–583 and service.rs:817–856,2343–2372 reaches decoding before Verifier validation, graph planning and DeclarationWriter. pg_card_declaration_route.rs:8637–8818 accepts the matching control and rejects changed path, rule and leaked detail. All 26 requests returned 400 and passed five tenant-scoped zero counts at 2591–2635. Two malformed cases matched on unknown policy. The other 24 reported the registry code at the final assertion. Inspect synchronous compilation before transaction opening at candidate review because rollback could also leave zero rows. | PASS |
| 2 · P1/P2/P3/AP1 | Lines 8680–8789 retain language, shape, binding, schema, field presence, overload, syntax, result and limit cases. The alias mismatch explicitly reported unknown policy instead of WYRD_SPEC_400_VALIDATION at spec.requirements[0].check.source with policy_unresolved_identifier. The full response must omit the private marker. | PASS |
| 3 · P1/P3/P6/AP1/AP3 handoff | policy/acceptance.rs:19–end passes actual compiler output to the evaluator and compares independent outcomes for nullable references, dynamic keys, guards, operators, macros, maps and checked numeric boundaries. Expansion counts and 65,536/65,537-byte and depth 64/65 pairs cover work and limits. Zero selected, 114 skipped. TASK-002 owns successful registration and runtime integration. TASK-005 owns wider surface and profile verification. | PASS under deferred exception |
