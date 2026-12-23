# TASK-003 repository and public-surface review

Subject: base `9ab076082308055da7bba61f51460350adfdb175` to candidate
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`, using the direct three-dot diff.
Approved contract: `SPEC-verification-agent-evidence-context` revision 6;
original task: `tasks/TASK-003-experiment-tracking-core.md`.

Scope: public contracts and adapters, Rust exports, mechanically affected
Python/TypeScript authoring projections, schemas/generated outputs, docs,
Rust shape/rustdoc and test-registration rules. This report supplements the
primary requirement matrix; it does not replace it.

## Boundary coverage

- `wyrd-spec::experiment` owns typed requests/results and validation; the client
  reexports those shapes. `wyrd-ai` reexports `Experiments` and `experiments`.
  `StartRun` is a consuming validated builder. `Experiments` and `Tracking` retain
  their actual dependencies rather than creating zero-sized utility owners.
- HTTP `/v1/experiments/runs` routes are mounted through the composed
  `OpenApiRouter`. Typed extractor failures go through the existing canonical
  HTTP rejection mappers. All eight operations call `Tracking`.
- MCP's four read descriptors are unconditional; four write descriptors depend
  on coarse cards-write admission. Dispatch still calls `Tracking`, including
  directly named tools; catalog visibility does not replace authorization.
  Tool inputs/results use the same spec shapes. No tracking flush is exposed.
- CLI's eight verbs use `wyrd_client::Experiments` and the existing ambient
  credential/transport owner, typed JSON decoding, and JSON output. The real
  CLI journey exercises start/resume/record/end/get/list/metrics/artifacts,
  retry refusal, reader/writer separation, complete readback and filtered search.
- The HTTP journey asserts actual malformed-input and permission codes,
  idempotent recording, eventual complete readback and filtered search. MCP's
  real transport journey additionally checks read/write catalog visibility.
  These are connected consumers of the new tracking workflow, not mock stores.
- Experiment membership/summary fields disappear consistently from Rust spec,
  shared authoring macros, Python wrappers/authored stubs, N-API authoring,
  TypeScript wrappers and generated Card types. `MetricEntry` has no remaining
  consumer in source/docs/SDK/fixtures. Unknown authored Experiment fields are
  refused instead of dropped. The architecture Experiment section expressly
  makes membership and summaries derived tracking data. Python/TS ergonomic
  recording remains TASK-004 and is not assessed as missing here.
- Error catalog, MCP reference, CLI reference, and machine-readable docs add the
  shipped tracking surface. No governing requirement specifically demands a
  tracking guide in TASK-003. Absence of a guide is not a finding. Existing guide
  example rules do not independently create a new guide requirement.
- Changed primary Rust items have intent-oriented rustdoc and fallible methods
  describe errors. Stateful workflows remain with concrete owners. No additional
  dependency or compatibility surface was introduced by these adapters.

Authority read: root/nested docs, Python and TypeScript AGENTS; task-review
skill; `agent_docs/{rust,maintainer-style,agent-surfaces}.md`; task and assigned
spec sections; architecture Experiment section; relevant TESTING rules and
existing served OpenAPI suite.

## Proposed findings for independent validation

### REPO-1 — INCORRECT: published refusals omit the actual closed-shape HTTP failure

Authority: TASK-003 includes errors/schemas/docs for shipped HTTP/MCP/CLI;
`agent_docs/agent-surfaces.md` requires stable typed contracts and served
OpenAPI verification. `docs/src/content/docs/api/openapi.md` states that each
operation declares the Wyrd errors it can return.

Location: `crates/wyrd/wyrd-server/src/components/experiments/routes.rs:46-53`
(start responses; the same omission applies to search/record/end and query
extractor operations). Producer: `http/error.rs:115-120`.
Executable assertion: `wyrd-testing/tests/bifrost/server/experiment_tracking.rs:82-87`.

Starting state/trigger: an authenticated HTTP caller sends a valid start request
with an unknown field, such as `flush: true`, or a body outside the closed shape.
Expected: canonical validation refusal, accurately declared by that operation's
served schema/error contract. Actual: `body_rejection` returns HTTP 400,
`WYRD_SPEC_400_VALIDATION`, and the journey explicitly asserts this; the new
operation documents 422 experiment validation but no 400 response/code.
An agent/client generated from OpenAPI cannot identify this expected refusal
from the advertised operation contract. This is a source-proven documentation
contract mismatch, not a claim that rejection behavior is incorrect.

Minimum correction: retain the canonical shared mapper, declare the actual 400
problem/code for tracking operations whose extractor can produce it, and add a
focused served-document assertion connecting an actual tracking refusal to its
operation response. Run its exact test under the repository Postgres wrapper;
`agent_docs/agent-surfaces.md` also calls for `test:principals:integration` proof.
Task evidence C1-C9 contains no served OpenAPI execution and the unchanged
`pg_openapi_contract.rs` contains no tracking-specific contract assertion.
Do not change runtime rejection semantics to match the current incomplete docs.

Related bounded content corrections while correcting this same refusal
projection: MCP `experiments.rs:212-214` describes a different-status terminal
end as '409 run closed', while `Tracking::end` at `service.rs:1042-1050` returns
`WYRD_EXPERIMENT_409_STATUS_CONFLICT`. CLI reference line 47 says every end on a
terminal Run is RUN_CLOSED, conflicting with line 50 and same-status idempotency.
Shared client `Experiments::end` rustdoc similarly names RUN_CLOSED for the
status conflict. Correct those facts and regenerate the machine-readable docs;
no new guide or runtime behavior is necessary.

### REPO-2 — VIOLATION: new CLI registration repeats a forbidden path attribute

Authority: `TESTING.md`, Layout, explicitly says 'No `#[path]` attributes. A
subdirectory resolves modules natively.'

Location: `crates/wyrd/wyrd-cli/tests/cli.rs:7` adds
`#[path = "experiment_journey.rs"]` to `mod experiment_journey;`.
Starting state/trigger: the CLI integration target registers its new tracking
journey. Expected: native module registration; actual: a new forbidden path
attribute, copied from surrounding older registrations. The existing package
has `autotests=false`, so I do not claim duplicate test execution here. This is
an explicit structural repository-rule violation, not a demonstrated behavioral
failure or a reason to restructure the CLI test tree.

Minimum correction: delete the single redundant attribute; Rust's native module
resolution selects this same sibling file. Keep the existing target and journey.
Verify the exact CLI journey still selects/runs. No unrelated registration
cleanup or new target is needed.

## Evidence limits and process

This specialist inspected the immutable diff, source, callers and assertions;
no Cargo command or runtime mutation was executed. Existing recorded command
results are implementation evidence, not newly reproduced results. Format,
codegen, SDK lint/typecheck and docs-check claims are recorded in the task;
raw execution logs are not attached there. The validator must judge their
strength alongside any independently reproduced commands.

TDD remains VIOLATED for the task's disclosed scenarios; later mutation proof
does not repair historical test order. This report requests no historical RED
or production churn. The exact drain-attempt count is outside this specialist's
scope and assigned to lifecycle review.
