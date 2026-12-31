---
id: TASK-007
kind: implementation
status: complete
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Round-trip signed Google calls through stock Chat

[Phase 5](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Reuse TASK-001 stream handling and TASK-002 eligibility.
The supplier additions do not implement Google translation.
Extend Skald openai_chat and Google wire contracts and wyrd-gateway
protocols/google. Preserve the distinct Gemini and Vertex bindings.
The [experiment](../design/experiments.md#google-signed-replay) proves SDK
assembly only. Current Chat validation rejects its actual replay shape.

## Acceptance

1. Using openai 3.14.1, discover and invoke gemini-3.5-flash separately
   through Gemini and Vertex. Exercise bounded buffered and streamed
   generation. Verify native GenerateContent still works on both using
   google-genai 2.30.1. Check API key versus issued bearer, project,
   location, actual SSE request, errors and terminal usage independently.
2. On each channel replay a signed first call and unsigned peer through
   the SDK. Interleave their fragments once at the conversion owner.
   Inspect both upstream bodies. Preserve whole arguments as single
   deltas where supplied. Use the actual
   SDK-assembled assistant message including indices, null annotations and
   parsed_arguments. Return local results in reverse order. Inspect Google
   parts for the original opaque signature on exactly the original call,
   correct IDs and results. Verify the client finishes the turn. Preserve
   provider IDs and unambiguous turn-local association if IDs are absent.
3. Cover malformed fragment ordering once at the owner. Validate indices,
   forced choice by observing the requested function upstream, mismatched
   results and unsupported parallel settings.
   Reject unrepresentable requests before dispatch. Do not strip SDK fields
   in fixtures, fabricate signatures, log opaque state or cache the turn.
4. Verify discovery exposes the working combination only for qualified
   targets. Keep native Google Decisions and Vertex restrictions intact.

5. Execution record. Base `08f60d687f35`, tested code revision
   `b8a79bd959`. Later commits change this file only.
   - **Items 1 and 2.** `test_openai_client_replays_a_signed_google_tool_turn`
     runs eight cases: Gemini and Vertex, streamed and buffered, with and
     without supplier IDs. Each finds the model through
     `GET /v1/gateway/capabilities`, receives a signed first call and an
     unsigned peer, and sends the message the SDK assembled back unchanged with
     results reversed. An HTTP hook on the SDK's client confirms the streamed
     replay carries both indices, `annotations: null` and
     `parsed_arguments: null`. Both upstream bodies are read: the signature is
     on the first call only, each result has its call's ID, and without
     supplier IDs no ID is sent and results return in call order. The client
     finishes, and Bifrost holds one attempt and the exact usage per turn.
     `test_openai_client_reaches_the_backend_through_the_server` covers bounded
     buffered and streamed text on both channels: path, project, location,
     `alt=sse`, usage, and API key versus bearer.
     `test_genai_client_reaches_gemini_3_5_flash_on_each_google_channel` does
     the same for native `GenerateContent` and checks a supplier error on each.
   - **Interleaving.** Google supplies whole arguments, so its owner test,
     `interleaved_calls_keep_their_own_identity_and_signature`, spreads whole
     calls over events between text and thought parts. Interleaved argument
     fragments stay covered by TASK-001 at the Anthropic owner.
   - **Item 3.** `broken_call_streams_never_finish` covers malformed streams.
     `tool_settings_translate_or_are_refused` reads the forced function
     upstream and shows bad indices, mismatched results, strict tools, `n > 1`
     and `parallel_tool_calls: false` refused by field with nothing sent.
     `members_of_a_replayed_call_are_judged_by_shape_and_position` and
     `a_replayed_sdk_message_keeps_its_calls_and_signature` pin the members.
   - **Item 4.** `google_channels_publish_the_turn_they_can_carry` and the
     Python cases show the combination on `gemini-3.5-flash` only, with
     sequential calls refused. The facts are separate for Gemini and Vertex.
   - **Decision: calls without an ID.** Chat needs one, so the gateway assigns
     `wyrd_<call id>_<position>` and omits that form on replay. Remediation
     round 1 replaced how it is told from a Google ID. Nothing is cached.
   - **Commands, all exit 0.** `mise run dev:test --` with `wyrd-gateway 'all()'`
     (129 passed), `wyrd-skald-spec 'all()'` (121), `wyrd-spec
     'test(/^gateway::/)'` (25), and `'all()'` for `wyrd-skald-tool`,
     `wyrd-skald-agent` and `vala-verify-agent`. Under repository Postgres after
     `py:setup`: `test_gateway_openai_client.py` (39) and
     `test_gateway_native_clients.py` (11).
     Rust gateway journeys, `test:gateway:native:inner` (33 passed).
     `mise run test:principals:integration` passed; it was needed because the
     served Chat body schema gains the new tool-call members.
     `mise run test:ingress:journey` passed on a rerun by itself. Its first run,
     beside another Postgres stack, stopped before any test because Mailpit's
     published port never accepted a connection.
     Clippy `--all-targets --all-features -- -D warnings` on every changed
     crate; `fmt:check`, `lint:workspace:governance`, `check:deps`,
     `codegen:check`, `py:lints`, `py:typecheck` and
     `git diff --check origin/main HEAD`. The Python lanes ran before a
     comment-only edit in `routing.rs`.
   - **Falsification.** Matching IDs by prefix alone, dropping the signature,
     accepting a repeated ID and ignoring the index each failed a named test.
   - **Baseline.** No base run was made: no required check failed on the tested
     revision.
   - **Limits.** The supplier is the local mock; no live call was made.
     Signatures on text parts are not carried to Chat. Google's documents
     disagree about the model: Google Cloud lists `gemini-3.5-flash` as
     current, while AI Studio calls it deprecated and says Gemini API requests
     route to `gemini-3.6-flash`. Its revision is therefore published as
     unknown, and live qualification must settle what the Gemini channel serves.

6. Remediation round 1. Reviewed `4f9483a7e8`, repaired code revision
   `a01c782a32`. Later commits change this file only.
   - **F1, supplier IDs.** A Google ID that starts with `wyrd_` now reaches
     Chat as `wyrd_id_<Google ID>` and returns to Google unchanged, so no
     supplier ID can be read as an assigned one. Other IDs are untouched.
     `supplier_identifiers_in_the_reserved_form_round_trip` streams an ID with
     the exact assigned text beside a call without one, replays both and reads
     call and result: the first keeps its ID, the second still has none.
   - **F2, signatures in capture.** `capture.rs` redacts `thought_signature`
     and `thoughtSignature`.
     `payload_capture_redacts_opaque_signatures_in_both_directions` covers both
     spellings in request and response. The eight signed journeys now capture
     both payloads and read them back from Bifrost: the call is there, the
     signature is not.
   - **F3, finish reasons.** Only text finishes a Google stream. The Chat
     translation refuses an event whose reason is `null` or not text, even with
     a stop after it (`broken_call_streams_never_finish`); a native stream that
     ends on one is aborted and settles as failed
     (`a_native_stream_ends_only_with_a_textual_finish_reason`).
   - **F4, supplier errors.** `test_google_refusal_reaches_the_openai_client_once`
     runs on Gemini and Vertex, streamed and buffered: the SDK raises
     `BadRequestError` with Google's message, one request was sent with the
     channel's own credential, and Bifrost holds one failed call without usage.
   - **F5, rustdoc.** Both conversions to Chat, the comment that denied Google
     call IDs and the two test helpers are corrected.
   - **Falsification.** Removing the escape, the textual finish rule in either
     path or the redaction each failed its named test.
   - **Checks.** All exit 0 on `a01c782a32` unless noted.
     `mise run dev:test --` with `wyrd-gateway 'all()'` (131 passed),
     `wyrd-skald-spec 'all()'` (121) and `wyrd-skald-agent 'all()'` (20); the
     first two ran on the same content just before the commit. Under
     repository Postgres after `db:migrate:all:inner`:
     `cargo nextest run --locked -p wyrd-server-gateway --lib` (117),
     `test:gateway:native:inner` (33) and, after `py:setup`,
     `test_gateway_openai_client.py` with `test_gateway_native_clients.py`
     (54). Clippy `--all-targets --all-features -- -D warnings` on
     `wyrd-skald-spec`, `wyrd-skald-agent`, `wyrd-gateway` and
     `wyrd-server-gateway`; `fmt:check`, `lint:workspace:governance`,
     `py:lints`, `py:typecheck` and `git diff --check origin/main HEAD`.
     `test:ingress:journey`, `test:principals:integration`, `codegen:check` and
     `check:deps` were not rerun: no route, served schema, generated source or
     dependency changed.

7. Remediation round 2. Reviewed `8a0b3cc7fb`, repaired code revision
   `8728b5e77c`. Later commits change this file only.
   - **F3, finish reasons.** Round 1 let a native stream recover when a `STOP`
     followed a malformed reason. The relay now fails native and translated
     Google streams at that event through one check, `Wire::malformed`.
     `a_native_stream_fails_at_a_finish_reason_that_is_not_text` replaces the
     round 1 native test: `null` and `123`, alone and followed by `STOP`, each
     abort the transport, settle as failed without usage and relay nothing of
     the later event. `broken_call_streams_never_finish` still covers Chat.
   - **Falsification.** Removing the check failed both tests.
   - **Checks.** All exit 0 on that content: `mise run dev:test -- wyrd-gateway
     'all()'` (131 passed); Clippy `--all-targets --all-features -- -D warnings`
     on `wyrd-gateway`; `fmt:check`, `lint:workspace:governance` and
     `git diff --check origin/main HEAD`. As the review directed, Python and
     the other lanes were not rerun; their round 1 results predate this change.

## Verification

Run dev:test on wyrd-skald-spec wire and wyrd-gateway Google conversion
and routing cases. Run both Python native and OpenAI lanes from TASK-001.
Inspect schemas and use existing
Rust gateway native cases for altered boundaries. Coordinate Chat types,
eligibility facts and test_gateway_openai_client.py with TASK-008.
Reuse TASK-001 interruption and TASK-002 paging proofs.

Apply shared file and Clippy caps, open baseline and evidence rules.
