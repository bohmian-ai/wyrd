---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-policy-citations-benchmark
spec_revision: 2
requirements: [P1, P2, P3, P4, P5, P6, R8, AP1, AP2, AP3, AP4]
depends_on: [TASK-001]
---

# Register and execute the accepted policy

Consume TASK-001’s actual checked program and validation errors. Complete the successful declaration, execution and recovery flow in [P4–P6](../spec.md#policy-checks). Use the [CEL port and original evidence](../design/cel.md), especially the cache and interruption defects in [the review](../design/cel-review.md). The immutable branch is source material, never a second implementation lane.

## Ownership

Bind the accepted payload to the assigned UID and requirement in crates/wyrd/wyrd-server/src/components/cards/service.rs. Use only P4’s migration objects in wyrd-sql/migrations, adapting the current target function in place through a new migration if needed. Keep registration atomic. Under wyrd-sql/src/queries/verification_target.rs load artifacts with VerificationTargets. In wyrd-server/src/verification/cache.rs validate at Target::resolved before caching or admitting the request. Keep shared program charges through final release and invalidate via the existing listener.

Follow components/verification/service.rs execute and enqueue into crates/vala/vala-verify/src/blocks/engine.rs. Execute in Vala over the submitted slot, feeding engine cancellation and work limits into checked operations. No second evaluation cache, runtime source fallback, calls to the Agent or change to recording. Project constructors via crates/shared/wyrd-client/src/authoring/verifier.rs and all three SDKs. Preserve YAML and generated types. TASK-005 consumes the registered version through normal Service bindings.

## Acceptance in order

1. **Apply a payment cap (P1–P4, P6, R8, AP1, AP3).** The separate HTTP case guarded_policy_can_be_registered in pg_card_declaration_route.rs:8647 uses the shared helper at 8659 and expects Created for a guarded rule, the exact size and depth limits. **RED** at line 8690, unknown policy variant returned 400 instead of 201. The subsequent boundary cases have not run. Run the Python selection below. In sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py:2087–2126, `test_transaction_policy_binds_the_submitted_slot` declares a Service graph, reads the registered source, pulls the Service and observes 125/125 pass and 126/125 fail at both requirement and aggregate. Check unchanged provider count. **RED** at declaration, unknown policy variant in the SDK loader. The existing raw PDF journey passed. This used the existing testing extension and real isolated repository PostgreSQL. Rebuild with `mise run py:setup` and `mise run build:server` on the candidate. A loader failure says nothing about successful persistence.
2. **Recover the exact program (P4–P5, AP2).** Port the pinned branch’s crates/wyrd/wyrd-server/tests/integration/pg_policy_checks.rs onto current target and registration owners. Compare successful stored identity with the submitted Card. Inject transaction failure, deadline and cancellation and query both sides for rollback. Exercise cross-tenant refusal, warm invalidation on update/delete, eviction, fresh process and replica. Corrupt each identity field, payload and version including a skipped requirement. Require refusal before a run or queued receipt and observe zero recompilation using successful registration as counter control. Capture one cold target statement and zero warm at one and multiple checks. Require actual matching target rows, a positive lookup control and indexed EXPLAIN on large seeded data. Observe charged resident bytes through eviction with a live reader and release on cancellation. Prepare against TASK-001 program and certificate inputs before TASK-002 implementation. Reuse the SQL integration harness and its tenant connections.
3. **Distinguish a violation from an execution stop (P5–P6, AP3).** Run the admitted program directly and queued. Exercise every row of P6, skips, nullable versus omitted, error recovery, both Boolean operand orders, nested macros and concurrent distinct inputs. Observe work entering a loop before actual queued cancellation and direct deadline. Check terminal state and no fabricated verdict. Count operations through the limits and next operation, including growth and equality. Verify stopping on 10,001 iterations even before OR true. Assert no input conversion, pool hop, IO, model work, secrets or leaked state using active execution traces, allocation controls and exercised code inspection. Prepare using TASK-001 output and existing engine inputs before runtime changes. Pin the cases, failure controls and exact focused selectors here before acceptance review.
4. **Measure the changed path (AP4).** At crates/wyrd/wyrd-capacity/src/bin/capacity/{cases.tsv,verification/workload.rs}, preserve the R3000 SDK workloads and restore the assertion and two concurrent policy workloads at c64 routine and c1 targeted. Inspect measured outcomes for both checks. Discover selectors via `mise run benchmark:l1:verification -- --list-cases`. On the clean integrated candidate use `mise run benchmark:l1:verification` and its documented targeted selection. Require VALID and verbatim tables under benchmarks/AGENTS.md. Compare matching host and workload only. No benchmarks/history directory exists at pin time. Record any unavailable comparator explicitly. No live performance run during planning.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --features test-support --test integration -E 'test(=pg_card_declaration_route::guarded_policy_can_be_registered)'
mise exec -- scripts/postgres/with-test-postgres.sh -- sh -c 'cd sdks/wyrd-sdk-python && .venv/bin/python -m pytest -q --tb=short tests/integration/test_verifier_building_blocks.py::test_transaction_policy_binds_the_submitted_slot tests/integration/test_verifier_building_blocks.py::test_a_raw_pdf_is_searched_read_and_cited_without_extraction'
```

Use [the common pin and Rust checks](TASK-001-policy-acceptance.md#shared-source-and-commands). For projections repeat `mise run py:format:check`, `mise run py:lints`, `mise run py:typecheck`, `mise run ts:format:check`, `mise run ts:lints`, `mise run ts:typecheck`. Include `mise run check:tenant-isolation` and the focused migration checks through the repository PostgreSQL wrapper. No independent benchmark arm for CEL.
