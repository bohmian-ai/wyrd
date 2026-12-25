---
id: TASK-009
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-001, TASK-004, TASK-005, TASK-006]
---

# Select and bind scoped executors in Vala

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Replace [the hosted switches](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L550)
and [lazy binding](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L435)
with one dispatcher per execution in 001's lifecycle. Use 004's block
contracts, operators and evidence and 005's Drift result. Dispatch code,
extraction, Agent, Drift and publication operations for both modes.
Keep native judgments in evaluation.

Move [AgentExecutor](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L195),
Skald bindings, media and the conversion shared with [code checks](../../../../crates/wyrd/wyrd-server-verification/src/hosted/sandbox.rs#L1391)
into `vala-verify-agent`. Construct only on first use. Skald drives turns
and compaction. The host supplies `WyrdGatewayCaller`, authorized handles
and current session access. It keeps enforcement and all resource pools.

## Acceptance

1. **REQ-001, REQ-006, REQ-007** At the real Vala binding observe resource use with in-memory
   resources. A native check creates no Agent. Model-only work obtains
   no Python worker. A missing required tool refuses before model spend.
   Use the [existing tool refusal](../../../../crates/vala/vala-verify/tests/integration/blocks_agent.rs#L1050)
   and held-media cases in the Agent integration binary. Add only missing
   operation counts at the real binding.

   Evidence, `625cfd22b` plus the staged 002-008 and this working tree:
   `blocks_acquire_only_the_operation_they_need` passed in
   `vala-verify::dispatch` over the real graph. A native check asked for
   nothing, two Agent checks built one Agent and ran no Python, and a
   missing required tool made no model call. The moved tool-refusal and both
   held-media cases passed in the Agent integration binary.
2. **REQ-006, REQ-009, REQ-010** Run the moved schema and transformation library cases.
   Code and Agent use one prepared conversion for a valid verdict and
   malformed response. Keep the media charge through use. Compile both
   callers and affected fixtures. Group the oversized Skald test file
   by behavior under the Agent owner within the new-path limit. Use
   006's evaluator for the [real graph and in-memory trace source](../../../../crates/vala/vala-verify/tests/integration/blocks_agent.rs#L1244-L1249)
   in the moved cases. Keep lifecycle out of the adapter's test graph.
   Only the Agent adapter imports Skald directly among the verification
   crates. The server no longer constructs the Agent. The adapter builds
   without lifecycle or history.

   Evidence, same tree: `dev:test` passed 19 of 19 in `vala-verify-agent`.
   Its integration binary passed 34 of 40. The other 6, all
   `citations::precision_*`, fail decoding `citation_precision`, which
   `AgentCheck` in `wyrd-spec` does not declare; this slice does not
   implement it. The shared text Prompt and two media Prompts now name
   `gpt-4o` rather than `gpt-test`, which image accounting refuses; no
   assertion changed. `a_code_answer_is_an_output_or_a_verdict_by_its_block`
   gives code and Agent checks the same valid and malformed answers over one
   `PreparedSchemas`. The normal tree of `vala-verify-agent` has no
   lifecycle, history, server or `wyrd-sql` package.
3. **REQ-001, REQ-006, REQ-007, REQ-010** Run focused dispatch cases with scoped resources. Check
   code action versus check output, pinned evidence versus PR source,
   and refusal before acquisition for an absent source. A human approval
   cannot run an executor. Verify cancellation stops new calls and
   concurrent scopes cannot share a workspace or receipts. Inspect that
   the host switch is gone and real calls retain their authority.
   Use [integrated authority proof](README.md#integrated-review) for the
   live integrations. Run affected host journeys here if their enforcement
   or resource behavior changes.

   Evidence, same tree: the 7 `vala-verify::dispatch` cases passed, covering
   each item above over in-memory scopes. `Blocks` and its switches are gone
   from `hosted/blocks.rs`, and the server implements `ExecutionScope`. The
   affected server and `wyrd-testing` targets compile. No host journey was
   run, so live authority stays with integrated review.

## Enclosing future sizes

REQ-007 diagnostic: `size_of_val` on unpolled futures, or `size_of` their
type, in `dev:test` (test profile, macOS arm64), using temporary probes since
removed. The first five are over the in-memory test scope.

| Future | Bytes |
|---|---:|
| `Dispatcher` as `ActionExecutor::execute`, boxed | 1952 |
| `Dispatcher` as `CheckExecutor::execute`, boxed | 2080 |
| `Dispatcher::code_check` | 768 |
| `Dispatcher::pull_request` | 40 |
| `Publisher::publish` | 376 |
| `ExecutionBinding::run_code` | 6248 |
| `ExecutionBinding::extract` | 6176 |
| `ExecutionBinding::extract_pull_request` | 7648 |

The boxed dispatcher future over `ExecutionBinding` was not measured. It
holds the host operations inline in one allocation per block, where code and
extraction previously took a second box.
