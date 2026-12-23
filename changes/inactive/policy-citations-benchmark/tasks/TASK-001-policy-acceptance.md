---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-policy-citations-benchmark
spec_revision: 2
requirements: [P1, P2, P3, P6, R8, AP1, AP3]
depends_on: []
---

# Accept typed policy declarations and compile sound CEL

A Verifier author can submit a typed policy for static checking. Deliver the accepted program, certificate inputs and language-independent validation interface to TASK-002. A compiler result alone must never expose a runnable Card without its program. TASK-001 ends at the internal checked program and rejection path. Only TASK-002 enables successful public registration with atomic persistence. See [CEL integration](../design/cel.md#integration-boundary) and [review](../design/cel-review.md). Use the pinned branch end state in [P1–P3](../spec.md#policy-checks), including both fixes, without importing its stale server or parallel lifecycle.

## Implementation boundary

Extend Check and VerifierSpec in crates/wyrd-spec/src/card/verifier/{mod,validate}.rs. Keep the declaration structural. Bring the compiler, typed representation and checked operations into crates/vala/vala-verify/src/policy from the pinned branch. Reuse upstream parsing and macro lowering. The runtime alone cannot enforce the accepted per-expression budget. Keep checked operand types, field presence and work limits in the accepted program. Language dispatch supplies spelling and versions once. At wyrd-server/src/components/cards/service.rs under crates/wyrd, connect validation to the declaration graph before registration writes. Coordinate the successful commit path with TASK-002. Update exhaustive consumers and generated schemas together. No second public endpoint.

## Acceptance in order

1. **Declare a rule (P1–P2, R8, AP1).** In crates/wyrd-spec/src/card/verifier/mod.rs:1198–1239 compare the serialized whole-slot check including whitespace. Require the malformed bindings to decode before failing validation at the expected field. Check the generated closed Check schema and tier dependencies for language isolation. The deferred-slot control passed. Policy decoding failed at 1210 with unknown variant policy.
2. **Refuse an unsafe declaration (P2–P3, AP1).** In crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs:8637–8818 the authenticated editor varies the check, language, source, binding and schema. Assert HTTP 400, invalid Card versus validation code, exact safe path and category for authored errors, no source marker anywhere in the response and zero writes for every request. The comparator accepts a matching diagnostic and rejects changed path, rule and leaked detail. Accumulate mismatches so a generic refusal cannot conceal later cases. At candidate review trace declare_card through plan_declaration_graph into the registration transaction. Require synchronous Vala compilation to finish before opening it. A rollback alone cannot establish that ordering. The alias case at 8740 binds m and rejects `input.key` as policy_unresolved_identifier, covering the retired implicit variable. All 26 requests reached the assertion at 8818. All returned 400 with five zero counts each. Two malformed cases matched the registry code. The other 24 returned WYRD_REGISTRY_400_INVALID_CARD_SPEC for unknown policy instead of WYRD_SPEC_400_VALIDATION. All comparator controls passed. TASK-002 owns successful guarded registration and the inclusive limits.
3. **Trust the compiled result (P3, P6, AP1, AP3 handoff).** In crates/vala/vala-verify/src/policy/acceptance.rs:19–37 execute the actual checked payload against independent outcomes. Lines 42–108 pair nullable local references and guarded reads with unsafe and dynamic cases. Lines 110–175 count real expansions of shared schema targets and check 65,536/65,537 bytes and depth 64/65. Lines 181–end compare lazy and nested macros, operators, invalid overloads, borrowed and constructed maps, checked division of 3 and 3.0, signed bounds and adjacent integers above 2^53. See cel-expr/cel-conformance 979ab7aeacf446a72e2efa722e93de74e54628d2 macros.textproto. TASK-002 consumes the program through the server. TASK-005 owns profile publication and comparison.

**Deferred execution for scenario 3 only.** Test source SHA-256 `fd0d0734b89dbb39319b7e6d7057a88d05bf335f95e7b88cb3ff89bfb8012e23`. The selector found zero of seven because the compiler and evaluator are absent here. During the port include the test module under cfg(test) in policy/mod.rs. In schema.rs call `super::acceptance::expanding_reference(ref_str)` under cfg(test) immediately before descending into each resolved local target on a cache miss. The isolated observer accepted one event per target and rejected missing and duplicate events. At candidate review require all seven cases to run, then demonstrate failure with a lost presence guard, lossy mixed comparison and missing or duplicate expansion observations. The isolated check grants no compiler coverage.

## Shared source and commands

All tasks start at HEAD `f7aedde3cfc531952a18438f234c5457324bf602` with dirty production and architecture diff SHA-256 `ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9` before test authoring. See [first review](../review/acceptance-001-r2-01/verdict.md) for the four original test paths and prior candidate. This revision targets the [remaining alias case](../review/acceptance-001-r2-02/findings-validation.md). The last command hashes the sorted test file contents for both tasks including new fixtures and the previously dirty hosted workspace tests. Only the added tests in that file belong to this revision. Test snapshot SHA-256 `e2c7c2d0ded4f1e9cc5b1f188a53cab6d82514f73c01e79590c083e1a3c05078`.

```sh
CARGO_TARGET_DIR="$PWD/target/spec-acceptance" mise exec -- cargo nextest run --locked -p wyrd-spec --lib --no-fail-fast -E 'test(=card::verifier::tests::policy_binds_a_whole_typed_slot) or test(=card::verifier::tests::only_json_and_media_slots_can_be_deferred)'
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -E 'test(=pg_card_declaration_route::policy_registration_checks_the_declared_schema_before_writing)'
CARGO_TARGET_DIR="$PWD/target/spec-acceptance" mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=policy::acceptance::guarded_reads) or test(=policy::acceptance::dynamic_keys) or test(=policy::acceptance::repeated_references) or test(=policy::acceptance::source_and_depth_limits) or test(=policy::acceptance::operators_and_macros) or test(=policy::acceptance::map_equality) or test(=policy::acceptance::checked_numbers)'
mise exec -- sh -c '{ git diff --name-only HEAD | grep -E "(tests/|/test_support.rs|/tests.rs|/pg_tests.rs|/verification/engines.rs|/card/verifier/mod.rs)" | grep -v "/sandbox_worker.rs$"; git ls-files -o --exclude-standard | grep -v "^changes/"; } | LC_ALL=C sort | xargs sha256sum | sha256sum'
```

Append GREEN results, tested revision and limitations to each scenario. Prepare dependent tests against the named predecessor outputs before corresponding runtime edits. Require independent acceptance review first. Skipped cases and historical runs cannot establish readiness.

Across Rust changes use `mise run fmt`, `mise run lints`, `mise run check:deps`, and `mise run codegen:check` for affected contracts. Keep full journey lanes for change review.
