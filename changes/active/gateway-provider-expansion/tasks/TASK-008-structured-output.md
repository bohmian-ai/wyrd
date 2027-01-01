---
id: TASK-008
kind: implementation
status: complete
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

6. Remediation Round 1. Tested code revision
   `079e082e758516cdd0e1bafd73173f9fefc0c17b`. The later commit changes this file only. Where it
   differs from item 5, this record applies.
   - **F1.** Translation to Gemini refuses `oneOf`, `anyOf` beside a `type`, and
     any `format` except `date-time`, `date` and `time`: Google documents that it
     loosens or ignores each. An `anyOf` without a `type` still translates.
     `each_target_keeps_or_refuses_every_keyword` states the rules;
     `a_schema_never_moves_to_a_weaker_candidate` and
     `test_a_schema_no_candidate_can_keep_is_refused_without_dispatch` show no
     Anthropic-to-Gemini fallback and zero deliveries for `oneOf`, `anyOf`
     beside a `type` and `minLength`.
   - **F2.** `test_refused_and_truncated_native_answers_are_not_structured_results`
     sends the schema on every Responses request, streamed ones included.
     Truncated JSON never parses into a `Report`, and `status` and
     `incomplete_details` reach the caller. The client does parse an incomplete
     answer whose JSON is whole, so the test pins its `incomplete` status, and
     the setup guide says to check the status first. A typed stream raises
     instead of returning a final response.
   - **F3.** Usage is unknown when a subset exceeds its total, an OpenAI total is
     not input plus output, or a Google total is below its parts. A higher Google
     total stays known because it also counts tool-use prompts.
     `contradictory_usage_is_unknown` and
     `impossible_provider_counts_are_unknown_everywhere` cover normalization.
     `covered_tokens_count_subsets_once_and_keep_unknown_usage_unknown` covers
     the ledger, and
     `test_contradictory_usage_is_unknown_and_keeps_its_reservation` covers
     settlement and Bifrost for Chat and Responses.
   - **F4.** The `JsonSchema` descriptions in `capabilities.rs` and
     `deployment.rs` no longer promise enum capitalization, matching the guide.
   - **Commands, all exit 0.** `mise run py:setup`; `dev:test` on `wyrd-gateway`
     (129 passed), `wyrd-spec` `gateway::` (25 passed) and `wyrd-skald-spec`
     `test(/openai_chat|openai_responses|anthropic|google/)` (47 passed). Under
     repository Postgres: `test_gateway_openai_client.py` (40 passed), the other
     Python gateway files including native clients (19 passed),
     `wyrd-server-gateway --lib` (117 passed), `test:gateway:native:inner` (33
     passed, 2 skipped) and `test:principals:integration:inner`. Clippy
     `-D warnings` on `wyrd-spec`, `wyrd-gateway` and `wyrd-server-gateway`;
     `codegen:check`, `check:deps`, `fmt:check`, `lint:workspace:governance`,
     `py:lints`, `py:typecheck`, `py:format:check`, `docs:check`;
     `git diff --check origin/main HEAD`.
   - **Falsification.** Undoing each Gemini rule, the subset check, either total
     check or the ledger's subset rule failed the matching unit test.
   - **Limits.** The supplier is the local mock. An OpenAI-compatible supplier
     that leaves reasoning out of its completion count but adds it to the total
     now has unknown usage.

7. Remediation Round 2. Tested code revision
   `bff75cc40a62bb90e60d0a7bfe5d44d6dfda5360`, with `origin/main` `83719c25a0` (TASK-007) merged.
   The later commit changes this file only. Where it differs from items 5 and 6,
   this record applies.
   - **Merge.** Both sides of each conflict are kept. In the overlapping files,
     the only main lines that differ are ones this task already changed.
   - **F3, Google.** `GoogleUsageMetadata` in Skald now keeps whether
     `totalTokenCount` was reported and reads `toolUsePromptTokenCount`. Google
     defines the total as prompt, candidates, tool-use prompt and thoughts
     together, so any other reported total, zero included, leaves usage unknown.
     This replaces item 6's rule that a higher total stays known. Tool-use
     prompts count as input. An unreported total contradicts nothing.
     `google_totals_must_account_for_every_part` covers normalization and the
     usage a translated caller reads.
     `test_google_usage_is_counted_whole_or_keeps_its_reservation` covers ledger
     settlement and Bifrost: a valid answer settles at 11 tokens, and a zero
     total, an unexplained higher total, a total without its tool-use prompt and
     more cached than prompt tokens each keep the full reservation.
   - **Skald refactor.** The struct's fixture is in the crate root, so governance
     applies the complexity limits to all of `skald-spec`. Six long tests were
     split with every assertion kept, `authoring.rs` tests moved to
     `authoring/tests.rs`, and the base64 size check moved to `media.rs`. This is
     a separate commit without behavior changes.
   - **Commands, all exit 0.** `mise run py:setup`; `dev:test` on
     `wyrd-skald-spec` (131 passed), `wyrd-gateway` (138 passed) and `wyrd-spec`
     `gateway::` (25 passed); `cargo nextest run --locked` on
     `wyrd-skald-runtime`, `wyrd-skald-providers` and `wyrd-skald-prompt` (118
     passed). Under repository Postgres: `test_gateway_openai_client.py` (55
     passed), the other Python gateway files (21 passed),
     `wyrd-server-gateway --lib` (118 passed), `test:gateway:native:inner` (33
     passed, 2 skipped) and `test:principals:integration:inner`. Clippy
     `--all-features --all-targets -- -D warnings` on `wyrd-skald-spec`,
     `wyrd-skald-prompt`, `wyrd-skald-runtime`, `wyrd-spec`, `wyrd-gateway` and
     `wyrd-server-gateway`; `lint:workspace:governance` at base `83719c25a0`,
     `fmt:check`, `codegen:check`, `check:deps`, `py:lints`, `py:typecheck`,
     `py:format:check`, `docs:check`; `git diff --check origin/main HEAD`.
   - **Falsification.** Accepting a zero total, accepting a higher total,
     dropping tool-use prompts and allowing more cached than prompt tokens each
     failed `google_totals_must_account_for_every_part`.
   - **Limits.** The supplier is the local mock. The Python
     `GoogleUsageMetadata.total_token_count` still reads zero when Google omits
     the total.

8. Remediation Round 3. Tested code revision
   `5c3009a17bddde1e3798db5cbde7d17572d2a737`, on base `83719c25a0`. The later commit
   changes this file only. Where it differs from earlier items, this record
   applies.
   - **Cause.** Usage was decoded loosely, guessed across schemas and read a
     second time by pointer before it was judged. Each operation now decodes only
     its own schema into one validated `TokenCounts`, which accounting and a
     translated caller's usage are both built from. The pointer tables and the
     per-provider usage builders are deleted. The ledger is unchanged.
   - **Google.** An explicit `null` total fails to decode. Usage needs at least
     one reported count other than the cached one; absent parts beside it read
     as zero.
   - **OpenAI.** `Wire` gained `OpenAiEmbeddings` and `OpenAiMedia`, so the
     dispatched operation picks the schema and there is no fallback. Images and
     Audio keep the Responses form. More accepted or rejected prediction tokens
     than completion tokens is a contradiction. Arrays are refused, nested
     details included.
   - **Answers.** Anthropic, Google and Jev typed answers arrive as text through
     the clients' raw route, and usage is judged before the rest is decoded, so
     malformed usage costs only the usage. This added
     `JevClient::send_raw_text`, which the other clients already had.
   - **Streams.** Only count members are kept. A report that is malformed or
     counts nothing replaces earlier counts, and a later valid one is read
     again. OpenAI's `null` before its final usage reports nothing. The
     translated usage chunk is sent only when accounting has usage.
   - **Tests.** `a_total_is_absent_only_when_google_left_it_out`,
     `google_totals_must_account_for_every_part`,
     `contradictory_usage_is_unknown`, `foreign_details_never_supply_a_count`,
     `impossible_provider_counts_are_unknown_everywhere`,
     `a_typed_answer_survives_malformed_usage`, `merged_usage_keeps_only_counts`,
     `malformed_usage_replaces_earlier_counts` and
     `a_streamed_usage_chunk_needs_accepted_usage`. Both Python reservation
     journeys now assert the exact reservation, the body's compact length plus
     its output limit, and null call and attempt usage in Bifrost. They add
     `totalTokenCount: null` and a Chat report with a null completion count; the
     valid Google answer still settles at 11 tokens.
   - **Commands, all exit 0.** `mise run py:setup`; `dev:test` on
     `wyrd-skald-spec` (132 passed), `wyrd-gateway` (142 passed) and `wyrd-spec`
     (849 passed); `cargo nextest run --locked` on `wyrd-skald-providers`,
     `wyrd-skald-runtime` and `wyrd-skald-prompt` (118 passed). Under repository
     Postgres: every Python gateway file, `test_gateway_openai_client.py`
     included (76 passed), `wyrd-server-gateway --lib` (118 passed) and
     `test:gateway:native:inner` (33 passed, 2 skipped).
     `mise run test:ingress:journey`. Clippy `--all-features --all-targets
     -- -D warnings` on `wyrd-skald-spec`, `wyrd-skald-providers`, `wyrd-spec`,
     `wyrd-gateway` and `wyrd-server-gateway`; `lint:workspace:governance` at
     base `83719c25a0`, `fmt:check`, `codegen:check`, `check:deps`, `py:lints`,
     `py:typecheck`, `py:format:check`, `docs:check`;
     `git diff --check origin/main HEAD`.
   - **Falsification.** Fourteen mutations, one for each rule above, each failed
     a matching unit test.
   - **Limits.** The supplier is the local mock. A supplier that sends `null` for
     a detail count, such as `cached_tokens`, has unknown usage. Gemini
     Decisions' own `total_tokens` is still not compared with its parts.

9. Remediation Round 4. Tested code revision
   `24d449dd920ebad45f3b80a54f623f711a10d32e`, with `origin/main` `25287f079e` (TASK-003) merged
   without conflicts. The later commit changes this file only. Where it differs
   from earlier items, this record applies.
   - **Decisions.** `GoogleDecisionsUsage::total_tokens` now keeps whether Google
     sent it, and `TokenCounts` judges it. An omitted total is accepted; `null`,
     zero or any other total than input plus output leaves usage unknown. This
     closes the limit item 8 records.
     `decisions_totals_must_account_for_every_part` covers it.
   - **Streams.** Each Google or OpenAI usage report replaces the one before, so
     no malformed count or other spelling survives into a later valid report.
     Only Anthropic, which splits usage over `message_start` and
     `message_delta`, overlays reports.
     `a_later_usage_report_replaces_earlier_ones` covers recovery in both
     spellings, `each_protocol_reports_usage_its_own_way` covers OpenAI and
     Anthropic, and `merged_usage_keeps_only_counts` was adapted.
   - **Rustdoc.** `JevClient::send_raw_text` documents cancellation, what Jev may
     already have received or billed, retries and the runtime it needs.
   - **Commands, all exit 0.** `dev:test` on `wyrd-gateway` (144 passed),
     `wyrd-spec` (851 passed), `wyrd-skald-providers` (70 passed) and
     `wyrd-skald-spec` (132 passed). `mise run test:ingress:journey`, which also
     rebuilt the Python extension because `wyrd-skald-spec` is linked into it.
     Under repository Postgres: `wyrd-server-gateway --lib` (118 passed),
     `test:gateway:native:inner` (34 passed, 2 skipped), the Rust SDK
     `gateway_decisions` journeys (7 passed), and the Python gateway, Decisions
     and gateway admin files (103 passed). Clippy `--all-features --all-targets
     -- -D warnings` on `wyrd-skald-spec`, `wyrd-skald-providers`, `wyrd-spec`,
     `wyrd-gateway` and `wyrd-server-gateway`; `lint:workspace:governance` at
     base `25287f079e`, `fmt:check`, `codegen:check`, `check:deps`, `py:lints`,
     `py:typecheck`, `docs:check`; `git diff --check origin/main HEAD`.
   - **Earlier failed runs.** The first ingress run stopped because the merge made
     the local UI bundle stale, so four gateway admin tests then failed against
     the old extension. A Postgres run started in parallel failed to connect
     because its port answered with HTTP. After `mise run ui:build:spa`, and run
     one after another, all passed on the same revision.
   - **Falsification.** Ignoring the Decisions total, accepting its `null`,
     overlaying every protocol's reports, replacing every protocol's reports and
     keeping counts past an Anthropic report without any each failed a matching
     unit test.
   - **Limits.** The supplier is the local mock. A Google or OpenAI stream that
     spread its counts over several reports would be read from the last alone.

10. Merge integration. Merge commit and tested code revision
   `20d6d68ea6ebdb6af5a8e86cef3c2ba994e4f3de`, which merges `origin/main` `bfa9cf2e49`
   (TASK-009). The later commit changes this file only.
   - **Conflicts.** Nine files conflicted. Both sides' features, translations,
     routing rules, guide text and tests are kept.
   - **Usage.** The Responses translation no longer decodes Anthropic usage
     itself. `TokenCounts::responses` writes it from the counts that also feed
     Chat usage and accounting, buffered and streamed. Usage that is not
     accepted is `null` for the caller and unknown for accounting, and the
     answer is kept. `a_typed_answer_survives_malformed_usage` gained a Responses
     case, and `unaccepted_streamed_usage_is_null_in_the_finished_response` covers
     streams.
   - **Discovery.** `claude-sonnet-4-6` lists schemas on Chat and stateless
     replay on Responses; Responses there still refuses schemas.
   - **Commands, all exit 0.** `dev:test` on `wyrd-gateway` (157 passed),
     `wyrd-spec` (851 passed) and `wyrd-skald-spec` (132 passed). `py:setup`,
     `test:ingress:journey` and `test:principals:integration`. Under repository
     Postgres: `wyrd-server-gateway --lib` (118 passed),
     `test:gateway:native:inner` (34 passed, 2 skipped), and the Python gateway
     directory, which holds `test_gateway_openai_client.py`, with the Decisions
     and gateway admin files (107 passed). Clippy `--all-features --all-targets
     -- -D warnings` on `wyrd-skald-spec`, `wyrd-skald-providers`, `wyrd-spec`,
     `wyrd-gateway` and `wyrd-server-gateway`; `lint:workspace:governance` at
     base `bfa9cf2e49`, `fmt:check`, `codegen:check`, `check:deps`, `py:lints`,
     `py:typecheck`, `docs:check`; `git diff --check origin/main HEAD`.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-gateway for schema, usage
and translation. Use TASK-001 Python OpenAI for Chat and Responses
and native for affected Messages cases. Check generated
wire contracts. Reuse existing valid media, strict and refusal cases
where they exercise these exact semantics. Coordinate OpenAI types,
Anthropic conversion and shared receiver changes with TASK-009.

Apply shared file and Clippy caps, open baseline and evidence rules.
