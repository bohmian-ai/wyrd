---
id: TASK-002
kind: implementation
status: complete
spec: SPEC-gateway-architecture
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-008]
depends_on: [TASK-001]
---

# Keep wire conversion with each protocol

Use the [direct Chat path](TASK-001-direct-dispatch.md)
to demonstrate [all three provider integrations](../design/notes.md#how-to-add-a-provider).
Today ChatChunks interprets supplier events. Keep framing, bounds,
backpressure, cancellation and one terminal signal in the shared relay.
Keep the existing supported combinations, including translated stream
refusals. No plugin system, parallel capability table or new crate.

Apply the [file and Clippy limits, fixture rules and baseline checks](TASK-001-direct-dispatch.md#verification-for-all-four-tasks).
Select dev:test adapter cases, gateway operations and stock OpenAI pytest.
Reuse TASK-001 evidence for unchanged variants. Recheck affected paths.

## Acceptance

1. **REQ-004/006/008 · Local source and adapter checks.** Trace each
   existing provider's typed per-operation selection through wyrd-spec
   serves restrictions, CallPlan and adapter check, prepare, complete
   and stream handling. Reuse exhaustive choices and agreement cases.
   Keep identity, price, destination, auth and restrictions distinct from
   protocol. Prefer borrowing native inputs. Inspect for extra
   serialization, per-frame dispatch allocation or supplier logic in
   governance. Apply TASK-003's cost comparison to changed paths.
   - Evidence (source, P3, P5): `serves` in wyrd-spec → `CallPlan` → `check`
     (typed `Target`) → `prepare` (`Prepared`) → `complete` or `relay`, read as
     the protocol `Wire::of(adapter, operation)` selects. Both selections are
     exhaustive. `Wire::OpenAiResponses` replaces the relay's `responses` flag.
     `preparation_matches_the_typed_capability_source` pins agreement.
   - Cost, by inspection against cd3919dcba: no added await, lock, HTTP, SQL or
     Bifrost statement, and no added serialization. Event dispatch is a `match`
     on a `Copy` enum and allocates nothing. Terminator and content checks no
     longer build a `String` or formatted pointer per event, and settling a
     stream no longer copies the merged usage. `engine.rs`, `routing.rs` and the
     server gateway are unchanged, so no supplier logic entered governance.
2. **REQ-001/004 · Local reuse and variation.** Compare the same Chat
   input in the existing Gemini and Vertex HTTP cases. Require one Google
   GenerateContent conversion, Gemini model path and API key versus
   Vertex project/location path and bearer only. Point to the typed
   selection and local conversion site for a hypothetical field difference
   without implementing one. Pair operations.rs Gemini Decisions success
   with a Vertex refusal and zero Vertex deliveries. Correct bytes alone
   cannot detect duplicated codecs or an expanded capability.
   - Evidence (P3, P5, P6):
     `gemini_and_vertex_share_one_conversion_with_their_own_routes` replaces the
     Vertex-only case. One Chat input yields the same body and answer through the
     only converter, `google.rs`. Each route takes its own credential header and
     must not carry the other's, and each attempt makes exactly one delivery.
   - A Vertex-only request difference would split the Google arm of `check` in
     `adapter/mod.rs`, where the adapter is known, into its own `Target` variant.
     `prepare` would then call a Vertex conversion around `google::request`. A
     stream difference would split `Wire::of`'s Google arm. A buffered reply
     difference needs that split too, and the `GeminiGenerateContent` arm of
     `complete` must then match the distinguished wire: today it calls
     `google::response` and reads usage as `Wire::Google` for both providers.
     Gemini keeps `google::response`, and `google.rs` stays unedited.
   - `gemini_decisions_dispatch_natively_within_their_boundaries` now also gives
     the caller an authorized Vertex Chat deployment. Declaring Decisions on
     Vertex is a 400, invoking it is a 404, and the shared upstream still holds
     only the one Gemini delivery. The harness invoker role gained `vertex` so
     the refusal comes from capability rather than permission.
3. **REQ-001/002/003/004 · Local distinct protocols.** Follow Messages
   and GenerateContent through the same Chat entry, attempt loop, bounded
   relay and settlement. Move provider event interpretation beside each
   protocol's checks, request, reply, error and usage conversion. Use
   adapter acceptance and rejection, buffered, ordered stream, malformed
   or interrupted event and usage cases plus the affected stock Chat
   journeys from TASK-001. Check finish reasons and terminal usage, no
   replay after output and one settlement. A relay decoding provider
   events or a converter depending on its peer fails even with green SDKs.
   - Evidence (source, P3, P4, P5, P6): `anthropic.rs` and `google.rs` own their
     terminator, content, usage, chunk and error conversion, and neither imports
     the other. `stream.rs` names no provider event; it keeps framing, bounds,
     backpressure, cancellation and one `StreamEnd`. `ChatChunks` is the shared
     Chat output and itself refuses a choice beyond the requested count.
   - `untranslatable_stream_event_closes_without_usage` now covers malformed
     Google JSON followed by a valid finish, so skipping the bad event would
     report success and fail. P4 covers cancellation, one settlement and no
     replay. P6 covers buffered and streamed Chat on all four backends.
   - Behavior change: provider token counts whose Chat total overflows `u64` now
     omit Chat usage. The base added them unchecked, which panics in debug and
     wraps in release. Accounting already treated an overflowing input or output
     sum as unknown.
4. **REQ-001/008 · Surface continuity.** Reuse native client journeys,
   gateway_onboards_compatible_provider_at_runtime, Jev adapter cases
   and operations.rs media and batches. Compare native bytes, terminal
   refusal status/body and delivery counts. Run affected cases locally,
   credit unchanged variants in integrated coverage. Keep pins and batch
   replay safeguards intact.
   - Evidence (P3, P5, P6): native client journeys, compatible onboarding, the
     five Jev adapter cases, and the media and batches journeys pass with their
     assertions unchanged. Pins and batch replay code are untouched.

## Execution record

P1 to P10 ran at a4a486e9182575a2bcda6dbd281c564248858b40 and R1 to R4 at
c38cbd78e935050fb5ec9ad9d7d13afe466d671b, on Linux x86_64. The commits holding
this record change only this file. `PG "<cmd>"` means
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`.
P4 and P5 also set `WYRD_TEST_GATEWAY_PROVIDER_KEY=sk-native-upstream`, as
`test:gateway:native:inner` does. `J` means
`cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all --no-tests=fail`.

| Id | Command | Result |
|---|---|---|
| P1 | `mise exec -- cargo clippy --locked -p wyrd-gateway -p wyrd-server-gateway --lib --tests -- -D warnings`; the same packages plus `-p wyrd-testing` with `--lib --test gateway` | pass, pass |
| P2 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| P3 | `PG "cargo nextest run --locked -p wyrd-gateway -p wyrd-server-gateway --lib --no-tests=fail"` | 200 passed, 0 skipped |
| P4 | `PG "J -E 'test(/^(resilience\|usage)::/)'"` | 12 passed, 16 filtered out |
| P5 | `PG "J -E 'test(/^(operations\|native\|compatible)::/)'"` | 13 passed, 15 filtered out |
| P6 | `mise run py:setup`, then `PG "cd sdks/wyrd-sdk-python && uv run python -m pytest -v -m integration tests/integration/gateway/test_gateway_openai_client.py tests/integration/gateway/test_gateway_native_clients.py"` | 20 passed |
| P7 | `mise run check:deps` | pass |
| P8 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=10, ceiling=2500) |
| P9 | `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links"` with `mise exec -- cargo doc --locked -p wyrd-gateway --no-deps --document-private-items` | pass; one private-link warning in unchanged `request.rs` |
| P10 | `mise exec -- git diff --check cd3919dcba HEAD` | clean |
| R1 | `mise run dev:test -- wyrd-gateway 'all()'` | 91 passed, 0 skipped |
| R2 | `mise exec -- cargo clippy --locked -p wyrd-gateway --lib --tests -- -D warnings` | pass |
| R3 | `mise run fmt:check`; `mise run lint:workspace:governance` | pass; OK (manifests=74, changed_rs=10, ceiling=2500) |
| R4 | the P9 command; the P10 command | pass with the same warning; clean |

R1 to R4 cover the first review repair: an exact delivery count per attempt in
the shared-conversion case, Responses fixtures on `Wire::OpenAiResponses`, and
the buffered-reply variation text. From a4a486e918 to c38cbd78e9 the crates
change only test code and one module comment, so P2, P4, P5, P6, P7 and the
`wyrd-server-gateway` part of P1 and P3 are reused.

`adapter/tests.rs` is 4,967 lines, as at base. No Python file, manifest or
generated contract changed, so Python static checks and `check:workspace-hack`
did not apply.

Reuse: TASK-001's engine-loop, platform and verification evidence (its C4)
stands because no code on those paths changed. The `peer` and `vault` journeys
were not run; credential resolution and peer routing are unchanged.

Baseline disposition: the base was not run. The final candidate has no failing
required check, so no comparison was needed.
