---
id: TASK-008
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-005, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Preserve output constraints, media and reasoning

[Phase 6](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-002 supplies combination discovery.
Extend the existing Chat checks and Anthropic conversion with Skald wire
owners. Keep native OpenAI behavior and preserve stronger existing
translations. This slice settles option fidelity separately from the
Responses item lifecycle. No prompt-based schema enforcement or new IO.

## Acceptance

1. Discover and request a closed object with required scalar properties
   and string enums on translated Chat for claude-sonnet-4-6. Inspect
   Messages constraints and the stock-client result. Truncated and refused
   schema outputs must remain distinct from success. An unsupported keyword
   must produce an explicit field error and no upstream request, including
   when an otherwise healthy fallback cannot preserve the schema.
2. Exercise JSON mode, strict schema and strict function parameters as
   distinct capabilities on gpt-5.4. Cover native Chat and Responses,
   reusing owner proof where the two operations share behavior.
   For each operation extend stock-client cases for this exact model.
   Check bounded buffered and streamed text, native errors and terminal
   usage against the actual path, unqualified ID and supplier-only auth.
   Exercise refusal and truncation.
   Neither incomplete output nor a refusal counts as valid structured data.
3. On gpt-5.4 verify image input and explicit reasoning effort separately
   reach the native receiver unchanged.
   Verify reported reasoning tokens counted once,
   independent of requested effort. No private reasoning disclosure,
   dropped media, URL fetch or approximate budget conversion.
4. Recheck option combinations in discovery and selection. Preserve
   authorized native passthrough for unknowns. No inferred translation
   from independent flags or automatic weaker route.

5. Execution record. Base `08f60d687f`, tested code revision
   `a04f4b2129b4107fceb8f896f2ad437ae66ee96c`. The later commit changes this file only.
   - **Item 1.**
     `test_openai_client_gets_a_schema_answer_from_a_discovered_anthropic_model`
     selects the address from `/v1/models`, checks the Messages schema and the
     stock client's typed result, and keeps truncated and refused answers apart
     from success. `test_a_schema_no_candidate_can_keep_is_refused_without_dispatch`
     sees the keyword named in `param` and zero deliveries with a healthy
     fallback. `each_target_keeps_or_refuses_every_keyword`,
     `keywords_are_judged_at_every_depth`,
     `references_must_resolve_without_recursion` and
     `a_schema_never_moves_to_a_weaker_candidate` state the rules.
   - **Item 2.** `test_native_output_controls_are_discovered_and_delivered_apart`
     covers JSON mode, strict schema and strict function parameters on Chat and
     Responses. The backend cases for `openai/gpt-5.4` and
     `test_openai_client_creates_and_streams_a_response` cover bounded buffered
     and streamed text, usage, path, unqualified ID and supplier-only auth.
     `test_openai_client_reads_the_supplier_error_unchanged` runs per operation.
     `test_refused_and_truncated_native_answers_are_not_structured_results`
     covers refusal and truncation.
   - **Item 3.**
     `test_an_image_reaches_the_native_model_as_written_and_is_never_fetched`
     uses a receiver that records any fetch.
     `test_reported_reasoning_is_counted_once_whatever_effort_was_asked` checks
     effort upstream, the token limit, both Bifrost rows and that sealed
     reasoning is absent from them. It found a defect present on the base:
     `covered_tokens` added cached, reasoning and audio subsets to the totals
     that include them, so token limits counted 234 tokens instead of 186. It
     now skips `GATEWAY_USAGE_SUBSETS`. Editing `ledger.rs` applied the length
     cap, so `Accounted::new` and `GatewayLedger::admit` were split without
     other behavior changes.
   - **Item 4.** `native_output_controls_are_verified_apart_and_never_refused`
     and `verified_combinations_are_never_refused` recheck each combination.
     Unknown combinations still pass through natively.
   - **Commands, all exit 0.** `mise run dev:test -- wyrd-gateway 'all()'` (128
     passed), `-- wyrd-spec 'test(/^gateway::/)'` (25 passed),
     `-- wyrd-skald-spec 'test(/openai_chat|openai_responses|anthropic/)'` (36
     passed). Under `scripts/postgres/with-test-postgres.sh` after
     `db:migrate:all:inner`: `test_gateway_openai_client.py` (39 passed), the
     other Python gateway files including native clients (19 passed),
     `cargo nextest run --locked -p wyrd-server-gateway --lib` (116 passed),
     `test:gateway:native:inner` (33 passed, 2 skipped) and
     `test:principals:integration:inner`, which covers the served OpenAPI change.
     Clippy with `--all-features --all-targets -- -D warnings` for `wyrd-spec`,
     `wyrd-gateway` and `wyrd-server-gateway`; `fmt:check`,
     `lint:workspace:governance`, `check:deps`, `codegen:check`, `py:lints`,
     `py:typecheck`, `py:format:check`, `docs:check`;
     `git diff --check origin/main HEAD`. The spec lanes ran before the last
     commit, which changed no spec or Skald file; `docs:check` ran at
     `94edd1f37e`, after which no docs changed.
   - **Falsification.** Accepting `minLength`, accepting open objects, skipping
     the recursion check, accepting a keyword Google ignores, and judging only
     the root schema each failed the matching unit test. The reasoning journey
     failed before the `covered_tokens` fix.
   - **Baseline.** No base run was made: every required check passes on the
     tested revision.
   - **Not run.** `test:ingress:journey`: no relay, stream or ingress code changed.
   - **Limits.** The supplier is the local mock; no live call was made.
     Anthropic does not guarantee enum capitalization on `claude-sonnet-4-6`.
     Enums are sent as written and the setup guide says to compare them without
     regard to case. An invalid `pattern` is left to the supplier's own 400.
     Translation to Gemini now also refuses keywords Google ignores.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-gateway for schema, usage
and translation. Use TASK-001 Python OpenAI for Chat and Responses
and native for affected Messages cases. Check generated
wire contracts. Reuse existing valid media, strict and refusal cases
where they exercise these exact semantics. Coordinate OpenAI types,
Anthropic conversion and shared receiver changes with TASK-009.

Apply shared file and Clippy caps, open baseline and evidence rules.
