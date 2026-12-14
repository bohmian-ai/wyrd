# CEL policy checks in the combined Verifier

Status: finalized

## Decision and starting point

The maintainer chose to bring the entire CEL change into this packet. Keep CEL on one trusted typed JSON input beside independent Agent requirements. No reading model outputs, step outputs, nested binding paths or dynamically selected policy code. No new Policy Card, language, host function or policy service.

The work exists on local branch `change/cel-policy-checks`, tip `8218b99765a556b9fbaee8181a935d0bc87f156f`. It is absent at this packet's inspected HEAD `f7aedde3c`. The common base is `abf5d9738b1511b614a70102a92e54a29082bbc5`. The branch has 23 unique commits against 792 on this side. Of 51 changed files outside the old packet, 35 paths also changed on this side. That is overlap, not a conflict count. Port the end state with its tests and fixes into current owners. Do not replay superseded implementations or replace current runtime code wholesale.

Preserve the original approval and evidence by immutable Git identity. Under `changes/active/cel-policy-checks/` at that tip, `spec.md` is approved revision 3 (REQ-001–007, INV-001–004, AC-001–006). `design/notes.md`, `tasks/TASK-001-cel-policy-checks.md` and both review directories explain the implementation and corrective work. The latest evidence is in `review/task-001-r1-2026-12-02/TASK-001-R2-static-soundness-artifact-identity.md`. Read the original with:

```sh
mise exec -- git show 8218b99765a556b9fbaee8181a935d0bc87f156f:changes/active/cel-policy-checks/spec.md
```

Use the approved scope below when reconciling the single combined specification. Do not infer approval for the combined packet or create a second live task sequence.

See the [source review](cel-review.md) for correctness defects, scope gaps and remaining proof. The branch is an implementation candidate, not a finished release.

## Caller journey

The application assembles a proposed payment amount and an authoritative account limit in cents into a schema-bound transaction input. An example policy expression is `transaction.amount_cents > 0 && transaction.amount_cents <= transaction.limit_cents` with `on: inputs.transaction`. The application owns the provenance of the limit. A type check cannot authenticate a model-supplied limit.

A separate Agent requirement judges whether the action qualifies under the current policy exception, citing the pinned document. Both checks see the appropriate original inputs. Neither check provides authority to the other. With `decide: all`, a false CEL expression fails even when the Agent passes, a missing required fact or undecidable Agent result prevents a pass, and only joint success permits release. No new scheduling or automatic short circuit. Use an existing assert for a simple fixed comparison.

## Evaluator decision

The maintainer chose upstream CEL parsing and macro expansion plus a corrected Wyrd evaluator for the versioned typed-JSON feature set. Check supported semantics against [CEL conformance cases](https://github.com/cel-expr/cel-conformance). The caller writes one policy using ordinary CEL syntax. Registration explains unsupported expressions and invalid field access before deployment. Each request runs the accepted rule against the submitted evidence. For example, a payment of 15,000 cents against an independently supplied 12,300-cent limit fails. An evaluation stopped by its work limit is inconclusive. Neither permits release under an all-pass rule.

The original branch commit `1ccb64948` called upstream Program::execute after recursively converting the input (policy.rs:318–356,394–429). Commit `36869e798` introduced the static verifier and durable typed representation. Revision 3 and `a89c67c95` removed eager conversion. The reason to keep the latter architecture is the combination of registration guarantees, execution of the accepted artifact after restart, and interruptible work limits for each evaluated expression and loop.

The pinned [cel 0.16.1 source](https://github.com/cel-rust/cel-rust/tree/0a64e8e33005a12674039a154d73db1a005f7eab/cel/src) supports lazy bindings (context.rs:102–143), comprehension cancellation and an iteration budget (runtime.rs:167–232). The public Program compiles from source (lib.rs:451–507). Value::resolve can run an expression tree (objects.rs:1015), so a tree adapter is possible. It would still need a durable representation, static validation, schema-correct numeric binding and a way to meter evaluated nodes and non-loop collection work. The runtime exposes no general step budget. Counting syntax once cannot bound repeated execution. A timeout around synchronous evaluation cannot enforce that limit either. Do not use two production evaluators or silently fall back to reparsing.

This choice costs maintenance of the supported operations. Keep each accepted overload aligned with the [language definition](https://github.com/cel-expr/cel-spec/blob/master/doc/langdef.md) and test it independently, including lazy access, nested macros and error behavior. Unsupported constructs fail registration. A decisive Boolean operand may resolve ordinary CEL errors under the language rules. Budget exhaustion and interruption always escape Boolean recovery. Distinguish this from claiming support for the entire CEL language. Revisit upstream execution if it can meet these requirements without a second interpreter or a fork.

## Integration boundary

- **Declaration.** Add the original versioned `kind: policy`, `language: cel`, `on`, `source` check to wyrd-spec, keeping it free of CEL dependencies. Bind the slot under its own name. Reject reserved names and invalid bindings. Preserve typed authoring and readback through wyrd-client, Rust, Python including Pydantic schemas and stubs, TypeScript, YAML and the existing HTTP/OpenAPI, CLI and MCP surfaces. Regenerate affected projections.
- **Registration.** Port the branch's vala-verify policy compiler, schema lowering, typed intermediate representation and evaluator, including both remediation rounds. Before persistence validate source limits, acyclic local references, typed objects and maps, nullable shapes, guarded optional reads, sound string indexing across every reachable declared and additional property, operator and macro types, finite work and a Boolean result. Typed named properties need no artificial additionalProperties prohibition. Keep malformed Card and authored validation failures distinct with safe field paths. Preserve the source text. Compilation establishes type and work constraints, never the truth of business rules.
- **Identity and persistence.** Bind the compiled program to language, exact Card UID, requirement ID, slot, source and schema hashes, payload digest, compiler, format and verification-rule versions. Store only compiled control-plane artifacts atomically with registration. Roll back together on failure. Accommodate the current [target cache](../../../../crates/wyrd/wyrd-server/src/verification/cache.rs) and listener. Validate identity before direct execution or queued admission even for skipped checks. Recover after eviction, restart or replica change without recompilation. Missing, corrupt or incompatible artifacts refuse as VerifierUnavailable.
- **Execution.** Evaluate synchronously over borrowed JSON with fresh per-call state and bounded prepared programs. No eager conversion, input copy, thread-pool dispatch, new CPU lane, model call, filesystem, SQL or other IO in evaluation. Preserve cooperative interruption, direct deadline and queued cancellation. True passes and false fails. Omission, arithmetic or indexing errors and local work exhaustion are inconclusive. Explicit schema-valid null is evaluated. Admission errors stay operation failures. Preserve when, decide, direct eligibility, generic diagnostics, no custom policy data, exact retained lineage, redaction and existing asynchronous recording.
- **SQL authority.** Original REQ-003/004 name tenant-scoped `wyrd.verifier_policy_artifacts` and the existing single `wyrd.verification_target` lookup. The branch migration `20261202100000_verifier_policy_artifacts.sql` also defines forced RLS, tenant and operator policies, composite keys, the function `wyrd.notify_verification_target_policy_artifact()` and update/delete trigger `verifier_policy_artifacts_notify_target_change`, and replaces the target function. Explicitly account for these objects and current function shape in the combined spec before integration. Preserve [tenant binding](../../../../architecture/wyrd-security-posture.md#postgres-tenant-binding) and [SQL ownership](../../../../crates/wyrd/wyrd-sql/AGENTS.md). Never edit an applied migration. No evidence values in PostgreSQL. No migration authorized here.

## Remaining proof

The branch records focused compiler, engine, PostgreSQL and capacity tests and earlier SDK journeys. Its live assert/policy L1 run was deferred. These results do not certify the current tree. Preserve negative schema and identity cases, atomic rollback, tenant isolation, corruption refusal, one cold target statement and zero warm statements at one and multiple checks, listener invalidation, real direct and queued SDK journeys and retained exact Card lineage. Confirm the mixed Verifier gives each requirement its own outcome and that a CEL-only execution never invokes a model.

The old capacity files lived under wyrd-testing. Carry forward AC-006's assert and two-concurrent-policy workloads at the current [capacity owner](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/) with its [existing conventions](../../../../benchmarks/README.md). Retain the three R3000 SDK baselines. The benchmark hold applies to this work too. No execution or timing result is implied.
