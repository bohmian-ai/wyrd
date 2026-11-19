# TASK-002 independent findings validation

Reviewed base `ce48f6bbe367dace64c25d3324592ae5d5406636` through candidate
`de547542f040e18b117f7535bc18f763537aa0f9`, under approved
`SPEC-verdict-response-mapping` revision 1 and the original TASK-002. The
candidate specification blob is `accc94e551fead37878cbeaf1776d48c43ddf43d`.

## Independent validation

The fresh `ponytail_rev` read the primary behavior and SDK/schema specialist
reports, checked the assigned requirements independently of their conclusions,
and inspected the actual implementation and assertions across the affected
boundaries. The discovery finding set was empty; validation found no new
material defect or required evidence gap. There are no retained finding IDs,
rejected proposals or remediation task.

Independent checks included:

- `VerdictTransform::All` owns nonempty, unique leaf selection through shared
  validation; `LeafTransform` excludes nesting in Rust/derived schema, generated
  TypeScript and authored Python models. Indexed self-contained and resolved
  Prompt errors retain the existing shared Rust authority.
- Vala collects successful leaf judgments before folding an outcome. An unusable
  selected answer propagates the existing terminal check error even after a
  failed member. Ordinary failed/inconclusive/pass precedence, authored reason
  order, selected-only native capture and empty citations are preserved. The
  shared leaf path retains finite/range checks and existing Score metadata
  validation. Nonfinite coverage is in the existing typed leaf tests; the new
  aggregate validation test covers JSON-representable missing, mistagged,
  undeclared and out-of-range answers in both policy orders.
- Real Rust SDK/server/gateway journeys assert one upstream call per check,
  complete JSON-text shared context, mixed policies and ancillary-answer
  exclusion. Python and TypeScript journeys assert equivalent typed/mapping
  declaration, stored policy and correction of locally resolved and registered
  references. Rust additionally tests authoritative HTTP declaration refusal.
- Existing retained-result consumers receive ordinary `CheckOutput`. SDK reads
  assert full versus hashed breakdown, exact Verifier version and foreign-tenant
  refusal. MCP execution/details asserts the aggregate policy, answer/verdict
  breakdown, generated reasons and Agent/Prompt/route provenance under those
  capture controls. The aggregate provenance is asserted equal to the leaf's
  complete provenance, rather than inferred from an in-process handle.
- Public exports/stubs and optional Python dependency behavior match the shared
  contract; the dictionary-only test explicitly blocks Pydantic import. The
  TypeScript type test rejects nested composition. Reference documentation and
  the shipped safe-answer fixture agree with the implementation and its example
  journey.

The primary and repo assignments cover the affected contract, producer,
execution and consumer boundaries. No additional specialist is required:
this diff introduces no shared mutable state, lifecycle/recovery mechanism,
storage format, authorization or tenant owner. Existing recording and tenancy
paths are exercised at the real SDK/MCP boundary. There is no material
unassigned boundary requiring another review vote.

## Proof, authority and limits

The task's recorded GREEN commands and assertions provide credible connected
execution evidence for the candidate. The primary independently reran the two
exact Vala aggregate tests: 2 passed, 94 skipped, run ID
`b577d5cd-fa0f-41db-9ba4-bfd30b06508b`. This validator did not repeat native
builds, SDK/MCP journeys or broad gates. `git diff --check` for the immutable
range is clean. Later packet-only commits do not alter the runtime under test.

The current maintainer handoff explicitly accepts HTTP/MCP-only proof and the
packet-level measurement waiver recorded in TASK-001. That specific instruction
governs this task review over older CLI/benchmark text. No benchmark or profiling
run is required by this review, and no timing, allocation-volume or throughput
claim is established. Source inspection confirms zero added/moved PostgreSQL,
Scribe, object-storage or Vault waits, no extra model invocation and no full
Prompt/response/graph copy per selected leaf.

Behavioral acceptance is **PASS**. TDD compliance remains **VIOLATED**: Rust
journeys followed the production core and the TypeScript export preceded its
type assertion. The later early-return mutation demonstrates assertion
strength, not historical RED. Neither retrospective RED nor production churn
is a corrective requirement.

The reconciled acceptance matrix and final scope/limits are recorded once in
[verdict.md](verdict.md). Source and candidate HEAD remained unchanged; only
review reports were written.
