---
id: TASK-006
kind: implementation
status: review
spec: SPEC-gateway-architecture
spec_revision: 3
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008]
depends_on: [TASK-005]
---

# Give each wire format one conversion owner

Use [TASK-005](TASK-005-provider-bindings.md)'s operation selection in
wyrd-gateway. Move conversion from adapter/mod.rs and its format modules
into [protocols/](../design/notes.md#gateway-source-layout) with its callers
and tests. Split adapter/tests.rs during the move so reviewers can match
the existing cases to the new owners once. Keep common agreement cases
shared. Retain the adapter entry points and Skald wire types and clients.
No new dialects, supplier options, transport or changes to server routes.

Apply [shared verification](TASK-005-provider-bindings.md#revision-3-delivery-and-verification)
including the 2,500-line ceiling, Clippy thresholds of 7 arguments and
complexity 25 where enabled, fixture justification and baseline parity.
Reuse TASK-002's conversion cases and TASK-005's unchanged credential proof.

## Acceptance

1. **REQ-004/005/008 · Local source and library.** Trace OpenAI including
   Responses, Anthropic Messages, Google including Decisions and Jev
   SystemOne from check through prepare, complete and event handling.
   Each protocol owns validation, tool/schema representation, encoding,
   replies, errors and usage once. Keep check and prepare in agreement
   with the same typed capability source. Remove former implementations.
   Fail on supplier logic in shared execution, protocol decoding in the
   relay or indirect selection in production or scripted tests.
2. **REQ-001/002/004 · Local adapter and operations cases.** Trace one
   supported operation and one refusal per binding. Reuse the same Chat
   input for Gemini and Vertex and inspect one GenerateContent converter.
   Show where a provider-only variation would go without changing peers.
   Compare Messages and GenerateContent behind that Chat entry for ordered
   events, buffered answers, usage and malformed replies. Exercise Jev
   answers and bad forms, native Responses, media and batch cases. Compare
   native bytes and refusal status/body. Unsupported forms send nothing.
3. **REQ-001/003 · Local stock OpenAI pytest.** Use the [existing SDK journey](../spec.md#req-001--existing-sdk-calls-and-refusals)
   on the production dispatcher. Buffered and streamed Chat each send
   once to /v1/messages, return hi and report 5 input and 3 output tokens.
   Check stream terminal usage and both attributed Bifrost outcomes.
   With no fallback, tools on that stream must refuse with no upstream
   delivery. Cover affected native SDK cases with the same lifecycle.
4. **REQ-002/003/006 · Local relay and resilience cases.** Interrupt after
   visible output and cancel pending work. Observe through upstream drain,
   with no replay, one terminal outcome, bounded backpressure and capacity
   held until release. Reuse accounting and saturation evidence where
   unchanged. Inspect warm-path deltas through termination for added waits,
   requests, statements, read waves, locks across awaits, body copies or
   serialization. Native forwarding borrows where possible. Require zero
   dispatch allocations per frame and retain the outer handler size bound.
5. **REQ-007/008 · Local discovery and selected CI.** Compare nextest
   discovery and fast-lane membership before and after, mapping moved
   cases including cross-adapter agreement. Count physical lines in every
   resulting file including retained originals and renames. A passing
   ratchet alone misses an oversized original. Credit selected CI for
   remaining moved cases only where execution is confirmed.

## Evidence

**Layout.** `protocols/` owns every wire format. `adapter/` keeps `check`, `prepare`,
`complete`, HTTP dispatch and the relay. The former `adapter/{openai,anthropic,google,jev,media,batch}.rs`
are gone, with no re-export left behind.

| Owner | Holds |
|---|---|
| `protocols/mod.rs` | `Wire`, the closed protocol choice; `IngressDialect`; `UnsupportedRequest` |
| `protocols/usage.rs` | the one reader that finds a usage object and normalizes it, whatever the protocol |
| `protocols/openai/` | Chat source form with its tools and schemas (`chat.rs`), Embeddings bounds and answer fidelity, media and batch forms, stream events and Chat chunks, usage, errors, raw routes |
| `protocols/anthropic/` | Messages checks, request, reply, refusal, events, usage |
| `protocols/google/` | one `GenerateContent` conversion for Gemini and Vertex; `decisions.rs` for Decisions |
| `protocols/jev/` | `systemone` checks, request, Chat pass-through, refusal, usage |

Four reads that were inline in shared code moved to their protocol. No behavior changed.

| Was in shared code | Now |
|---|---|
| `/error/message` of a translated refusal, in `refusal` | `Wire::refusal_message` |
| `stream_options.include_usage` and `n`, in `http.rs` | `ChatChunks::for_body` |
| Embeddings and batch-model rules, in `check` | `openai::check`, `openai::carries_model` |
| which dialects carry `stream` in the body, in `check` | `IngressDialect::streams_in_body` |

### Acceptance 1 · protocol traces

`ProviderAdapter::serves` stays the only capability source: `check` consults it, then asks
the binding for its `Wire`. `prepare` calls `check`, so the two cannot disagree.

| Protocol | `check` | `prepare` | `complete` | Events |
|---|---|---|---|---|
| OpenAI Chat | native; `openai::check` | borrowed body, model applied on the wire | bytes kept; `openai::counts` | `chat_terminal`, `has_content`, `event_usage` |
| OpenAI Responses | same | same | same | `responses_terminal`, `responses_error_frame` |
| Anthropic Messages | `anthropic::check`, or native | `anthropic::request` | `anthropic::response` | `anthropic::{terminal, chunks, stream_usage}` |
| Google `GenerateContent` | `google::check`, or native | `google::request` | `google::response` | `google::{terminal, chunks, stream_usage}` |
| Gemini Decisions | `google::decisions::check` | borrowed body | bytes kept; `decisions::counts` | never streams |
| Jev SystemOne | `jev::check` or `jev::chat_questions` | `jev::request` or `jev::chat_request` | typed answer or `jev::chat_response` | never streams |

Source search found no `dyn`, boxed future or `async_trait` in the crate, no provider member
read in `adapter/http.rs` or `adapter/stream.rs`, and only the caller's own `stream` member read
in `adapter/mod.rs`. Anthropic, Google and Jev import only the OpenAI Chat form, never each other.
Supplier names in `adapter/` are the six typed client arms TASK-005 left.

### Acceptance 2 · one supported operation and one refusal per binding

| Binding | Supported | Refused, nothing sent |
|---|---|---|
| OpenAI | native Responses in `native_streams_relay_bytes_and_usage`, `media_routes_relay_json_binary_and_text_answers`, `batch_actions_reach_their_routes_with_native_files` | `media_files_are_matched_to_the_route` |
| Anthropic | `openai_chat_translates_to_anthropic_and_back` | `unrepresentable_chat_features_are_rejected_with_the_offending_member` |
| Gemini | `openai_chat_translates_to_gemini_and_back`, `decisions_forward_natively_and_account_google_usage` | `gemini_alone_refuses_a_native_vertex_body`, `decisions_bad_forms_are_rejected_before_provider_io` |
| Vertex | `gemini_and_vertex_share_one_conversion_with_their_own_routes` | Decisions, in `preparation_matches_the_typed_capability_source` and the Decisions journey |
| Jev | `jev_answers_return_typed_with_usage` | `jev_bad_forms_are_rejected_before_provider_io` |
| Compatible | `compatible_passthrough_rewrites_model_and_uses_provider_credential` | metadata address, in `refusals_and_untranslatable_answers_fail_explicitly` |

- **One converter.** `gemini_and_vertex_share_one_conversion_with_their_own_routes` sends one Chat
  input to both and requires the same body, each provider's own path and sole credential.
- **Provider-only variation.** It goes in `providers/<name>.rs`, as `Gemini::refuses` does. If it
  changes conversion, that binding's `protocol` returns a new `Wire`, whose arms name the differing
  function and reuse the rest. A buffered typed reply also needs `complete`'s `GenerateContent` arm to
  match that wire, because Gemini and Vertex share its response variant. Peers keep their own arm.
- **Two converters, one Chat entry.** `translated_streams_become_chat_completion_chunks`
  and `untranslatable_stream_event_closes_without_usage` run both protocols for ordered events, usage
  and malformed events. Buffered refusal status and body and unrepresentable answers are in
  `refusals_and_untranslatable_answers_fail_explicitly` for Messages and
  `google_refusals_and_unrepresentable_answers_fail_explicitly` for `GenerateContent`.
- **Added test.** The Google case is new. No existing test covered a translated Google refusal, and
  `google::refusal_message` is now its own function. Reading the wrong member there makes it fail.

### Acceptance 3 · stock clients

`test_openai_client_reaches_the_backend_through_the_server[anthropic/claude-sonnet-5]` sends buffered
and streamed Chat, once each to `/v1/messages`. Both return `hi` and 5 input and 3 output tokens,
the stream's in its terminal usage, with two attributed `succeeded` rows in `bifrost.gateway.calls`.
`test_translated_tool_stream_is_refused_without_dispatch` requires the refusal and no delivery.

### Acceptance 4 · relay and cost against base

`adapter/stream.rs` changed only its imports. `ChatChunks`, `DONE_FRAME` and two protocol tests left
it. Interrupt, cancellation, backpressure and capacity evidence comes from the relay cases in
`adapter::tests` and the `resilience` journeys below.

By source trace against ab0eaf6386:

| Cost per call | Base | Now |
|---|---|---|
| Provider HTTP requests | 1 per attempt | same |
| Foreground SQL, warm | 0 | 0 |
| Foreground Bifrost waits and read waves | 0; records staged | same |
| Payload serializations per attempt | 1 for a JSON request; each translated answer or chunk is serialized once more for the caller | same |
| Body copies on native forwarding | 0; body borrowed | same |
| Decodes per stream event | 1 JSON parse; a translated event is then converted from that parsed JSON to its typed form | same |
| Protocol selection allocations per frame | 0; `match` on a `Copy` enum | same |
| Locks across awaits | 0 | 0 |

`wyrd-server-gateway` is untouched, so the boxed invocation in `routes.rs` that bounds the outer
handler's size is unchanged. No benchmark ran.

### Acceptance 5 · discovery and file sizes

`cargo nextest list --locked -p wyrd-gateway --lib`, compared by test name:

| | Base ab0eaf6386 | Candidate |
|---|---|---|
| Cases | 93 | 94 |
| Ignored | 0 | 0 |
| In the default fast lane | 93 | 94 |
| Named `pg_*` | 0 | 0 |
| Missing | | 0 |
| New | | 1, `google_refusals_and_unrepresentable_answers_fail_explicitly` |

Before that addition, the counts across the moved files of `assert!`, `assert_eq!`, `expect`, `expect_err`, `panic!` and
quote characters were identical to base (102, 194, 149, 11, 36 and 6,487).

53 cases kept their path. 40 moved, each keeping its name:

| From | To | Cases |
|---|---|---|
| `adapter::tests` | `adapter::tests::capture` | 8 |
| `adapter::tests` | `protocols::openai::tests` | 13 |
| `adapter::tests` | `protocols::google::tests` | 7 |
| `adapter::tests` | `protocols::jev::tests` | 5 |
| `adapter::tests` | `protocols::anthropic::tests` | 1 |
| `adapter::tests` | `protocols::usage::tests` | 2 |
| `adapter::stream::tests` | `protocols::tests` | 2 |
| `adapter::batch::tests` | `protocols::openai::batch::tests` | 2 |

The 18 cases still in `adapter::tests` cover every protocol, including
`preparation_matches_the_typed_capability_source`.

Physical lines, with comments, blanks and tests. `adapter/tests.rs` was 4,963.

| File | Lines | File | Lines |
|---|---|---|---|
| `adapter/tests.rs` | 1,903 | `engine.rs` | 1,600 |
| `protocols/openai/tests.rs` | 1,126 | `adapter/stream.rs` | 910 |
| `adapter/tests/capture.rs` | 774 | `adapter/http.rs` | 742 |
| `protocols/anthropic/mod.rs` | 659 | `protocols/google/mod.rs` | 653 |
| `adapter/mod.rs` | 567 | `routing.rs` | 554 |
| `protocols/google/tests.rs` | 615 | `protocols/jev/tests.rs` | 500 |
| `protocols/usage.rs` | 349 | `protocols/openai/chat.rs` | 348 |
| `protocols/openai/batch.rs` | 340 | `protocols/mod.rs` | 325 |
| `providers/mod.rs` | 314 | `protocols/jev/mod.rs` | 197 |
| `protocols/openai/stream.rs` | 182 | `protocols/openai/embeddings.rs` | 135 |
| `protocols/openai/media.rs` | 113 | `protocols/openai/mod.rs` | 101 |
| `providers/compatible.rs` | 93 | `protocols/anthropic/tests.rs` | 84 |
| `providers/gemini.rs` | 81 | `providers/vertex.rs` | 74 |
| `providers/openai.rs` | 71 | `lib.rs` | 61 |
| `providers/anthropic.rs` | 60 | `providers/jev.rs` | 57 |
| `protocols/openai/usage.rs` | 54 | `protocols/google/decisions.rs` | 39 |
| `scripted.rs` | 297 | | |

Every other file in the crate is unchanged and at most 1,221 lines.

## Execution record

Linux x86_64, base ab0eaf6386. First-round code commit
0609d15079ce380ba618a9e84aa708facd7e9ab0; the review repair is recorded below.
`PG "<cmd>"` means `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`.

| Id | Commit | Command | Result |
|---|---|---|---|
| P1 | 0609d15079 | `PG "cargo nextest run --locked -p wyrd-gateway -p wyrd-server-gateway --lib --no-tests=fail --no-fail-fast"` | 204 passed, 0 skipped |
| P2 | 8b845cbc08 | `mise run py:setup`, then `PG "cd sdks/wyrd-sdk-python && uv run python -m pytest -v -rs -m integration tests/integration/gateway/test_gateway_openai_client.py tests/integration/gateway/test_gateway_native_clients.py"` | 20 passed, 0 skipped |
| P3 | 8b845cbc08 | `PG "mise run test:gateway:native:inner"` | 26 passed: compatible 5, native 4, operations 4, resilience 9, usage 3, peer 1. The 2 deselected are the Vault cases |
| P4 | 0609d15079 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway --lib --tests -- -D warnings` | pass |
| P5 | 8b845cbc08 | `mise exec -- cargo clippy --locked -p wyrd-testing --test gateway -- -D warnings` | pass |
| P6 | 8b845cbc08 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| P7 | 0609d15079 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=32, ceiling=2500) |
| P8 | 8b845cbc08 | `mise run check:deps` | pass |
| P9 | 8b845cbc08 | `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" mise exec -- cargo doc --locked -p wyrd-gateway --no-deps --document-private-items` | pass; one private-link warning in unchanged `request.rs` |
| P10 | 0609d15079 | `mise exec -- cargo nextest list --locked -p wyrd-gateway --lib` | 94 cases, compared above |
| P11 | 0609d15079 | `mise exec -- git diff --check ab0eaf6386 HEAD` | clean |

0609d15079 differs from 8b845cbc08 only in `protocols/google/tests.rs`, which is `#[cfg(test)]`, so
the results at 8b845cbc08 cover the final production code.

**Baseline.** No check failed on a candidate, so no base run was needed beyond discovery.

**Reuse.** TASK-005's Vault and credential proof (P2 there) stands: credential resolution, endpoint
screening and client construction are unchanged. Its release binary inspection was not repeated. No
manifest or feature changed, and dispatch stays a concrete `async fn`.

**Not run.** `test:gateway:journey`, broad Rust lanes and benchmarks, as assigned. Selected CI is
pending. `wyrd-server-gateway` sources are unchanged.

### Review repair, round 1

R1 to R6 ran at f1e5cd01922393bafda64a03a968296a2e2369cd, the final code commit. The commit
holding this record changes only this file.

- **REQ-005.** `Scripted` held `repeated: fn() -> Step`. It now holds the closed enum `Repeated`, whose
  return, park and hang variants are matched exhaustively. `repeating` calls its closure once, when the
  script is built, so no fixture changed. A repeated step must be a JSON completion without a capture,
  as all 7 callers are; any other result panics there. Queued steps still take every result.
- **Rustdoc.** `BatchInput::fmt` errors; the per-event `limit` of `Client::stream`; runtime and
  cancellation on `Client::stream`, `speak` and `lifecycle`; the owned Jev Chat case on `Target` and
  `check`.
- **Cost table.** The serialization and decode rows now state the translated case. Base and candidate
  still match.

| Id | Command | Result |
|---|---|---|
| R1 | the P1 command | 204 passed, 0 skipped |
| R2 | `PG "cargo nextest run --locked -p wyrd-server-platform -p wyrd-server-verification --lib --no-tests=fail -E 'test(/^pg_gateway_tests::/)'"` | 5 passed; the 279 skipped are outside the filter |
| R3 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway -p wyrd-server-platform -p wyrd-server-verification --lib --tests -- -D warnings` | pass |
| R4 | the P9 command | pass; the same unchanged `request.rs` warning |
| R5 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=33, ceiling=2500) |
| R6 | the P11 command | clean |

P2, P3, P5, P6 and P8 are reused from 8b845cbc08. The repair changes only production rustdoc and
`scripted.rs`, which compiles only for tests and the `test-support` feature.
