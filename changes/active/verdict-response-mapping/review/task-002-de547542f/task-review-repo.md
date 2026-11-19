# TASK-002 SDK and contract boundary review

Subject: base `ce48f6bbe367dace64c25d3324592ae5d5406636`, candidate
`de547542f040e18b117f7535bc18f763537aa0f9`, reviewed directly with
`git diff ce48f6bbe...de547542f` in the candidate worktree.
Specification: `SPEC-verdict-response-mapping`, approved revision 1.
Task: `tasks/TASK-002-multiple-question-verdicts.md` at the candidate.

## Assigned boundary and authority

This specialist reviewed public SDK and schema projection of flat aggregation,
including shared validation, language model construction, exports, stubs,
canonical mappings, type assertions and declaration/read-back consumers.
Execution and retained-result acceptance remain with the primary reviewer.

Applied root `AGENTS.md`, Python and TypeScript nested `AGENTS.md`,
`agent_docs/{index,rust,errors,maintainer-style,agent-surfaces}.md`, relevant
`TESTING.md` and spec-driven workflow sections, and the Verifier and in-memory
authoring sections of `architecture/wyrd-design.md`. Relevant requirements are
REQ-005, REQ-009, REQ-011 and REQ-013; TASK-002 scenarios 1–3 and 5 supply the
connected projection evidence. Gemini provider delivery is TASK-003, outside
this review. The candidate worktree contains no `.codegraph/`; the session root
index belongs to another branch and was not used as candidate source.

## Coverage and source evidence

- **Canonical shape and flat composition:** `crates/wyrd-spec/src/card/verifier/transform.rs:90–151`
  adds `VerdictTransform::All`, `AllTransform { transforms: Vec<LeafTransform> }`
  and a leaf-only internally tagged enum. Leaves reuse the existing payload
  structs. The schema and serde derive from these owners; nesting has no
  representable Rust member variant. Unknown-field rejection remains enabled.
  `LeafPolicy` provides borrowed shared rule dispatch, avoiding an independent
  aggregate leaf validator.
- **Shared validation and diagnostics:** `transform.rs:515–590` routes canonical
  input through serde then common validation, refuses empty `transforms`, checks
  each member and duplicate selection with indexed paths, and validates resolved
  Prompt question existence/form/Choice coverage using the same leaf rules.
  Existing Python `src/verify/definitions.rs:62–84` and TypeScript native
  `src/authoring.rs:1370–1384` still consume `VerdictTransform::authored`; neither
  adds a language implementation of semantic policy validation.
- **Rust public route:** `wyrd-spec/src/card/verifier/mod.rs:46` and
  `wyrd-client/src/verify/mod.rs:77` export the new declarable types. The Rust
  SDK's existing `src/lib.rs:129` reexports the `verify` module, so callers use
  the normal `wyrd_ai::verify::{AllTransform, LeafTransform, VerdictTransform}`
  path. Existing check authoring continues to accept the shared types.
- **Python optional models and authored stubs:** `_transforms.py:93–120` defines
  the discriminated `LeafTransform` and `AllTransform`, retaining the inherited
  Rust validator and unknown-field refusal. `transforms: list[LeafTransform]`
  refuses a nested aggregate in Pydantic. Runtime `verify/__init__.py` lazily
  exposes both new names, and the `.pyi` imports the same pure-Python definitions
  with matching `__all__`; there is no duplicate PyO3 model family. The
  dictionary-only boundary remains independent of importing these models.
- **TypeScript generated and public types:** generated `card-types.ts`
  discriminates `LeafTransform` as choice/probability/score and makes
  `VerdictTransformAll.transforms` a readonly array of that union. Public
  `definitions.ts:2418` aliases generated types and `index.ts:2543` exposes
  them in `verify`. Existing `Check.agent` forwards canonical input through
  the native shared validator. No separate TS semantic evaluator was added.

## Assertion and execution evidence

Inspected actual assertions, rather than relying on test names:

- `transform.rs::all_policies_hold_unique_flat_leaves` checks round-trip shape,
  empty and duplicate lists, invalid member bounds, nesting rejection and exact
  rule/path diagnostics. `all_policies_check_every_leaf_against_the_prompt`
  checks indexed missing-question and wrong-form diagnostics. The schema test
  asserts the all member reference is `#/$defs/LeafTransform` and that this
  definition has exactly the three leaf alternatives.
- Python `tests/unit/cards/test_verdict_transform_authoring.py` checks empty
  typed construction, nested typed refusal, mapping diagnostics, assembled graph
  compatibility and correction. `tests/unit/test_public_exports.py` blocks
  Pydantic imports in a child interpreter and still attaches a dictionary all
  policy. This specifically exercises absence of the optional dependency.
- TypeScript `tests/types/authoring.test-d.ts:91–112` proves literal aggregate
  acceptance, aggregate membership in the public union/check options and nested
  aggregate rejection. The corresponding unit story checks runtime invalid
  mappings and graph correction through shared native validation.
- Python `test_gateway_jev.py:1010–1035` declares the model directly and its
  mapping equivalently, compares exact Card refs and reads back the canonical
  stored policy. Its authoring-correction journey checks local indexed errors,
  nested Pydantic rejection, authoritative registration of unresolved Agent
  references, zero upstream calls for invalid definitions and successful
  corrected execution. TypeScript `gateway-jev.test.ts:861–869,971–1018`
  exercises the matching canonical read-back/redeclaration and correction path.

The candidate task records GREEN results for these unit/type and SDK journeys,
plus `py:lints`, `py:typecheck`, `ts:typecheck`, `ts:napi:check` and
`codegen:check`. Those records were inspected with the assertions and source;
this specialist did not rerun tests, builds, codegen or broad gates. Nothing in
this source review established a concrete uncertainty requiring another run.

## Findings and conclusion

No proposed blocking finding in the assigned SDK/schema projection boundary.
The leaf-only contract is consistent across all three SDKs, canonical mapping
input and derived schema; existing semantic validation remains authoritative.
This is specialist coverage, not an independent final task verdict.

The task records that TypeScript export work preceded its type assertion and
journeys followed the core implementation. Preserve those TDD deviations in the
final verdict; successful later assertions do not establish historical RED.

Skipped runtime reruns and benchmark/profiling measurements. No performance
claim is made; the current user accepts the packet measurement waiver.
