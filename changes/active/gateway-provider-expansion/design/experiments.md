# Targeted compatibility experiments

2026-12-31 · Base `8f60b34b75` · [Unmodified baseline](early-qualification.md)

These are design experiments against local receivers. The production tree
retains the baseline behavior. No live supplier, paid route or release
qualification is implied.

## Method

Used a temporary build of the Python test extension with one additional
Messages query shape and typed Responses namespaces containing function
declarations. Compilation required updating Skald accounting and the Python
tool kind projection as well. The experiment counted the serialized namespace
conservatively. Production needs a bounded estimate without serializing
another copy on the request path.

Used WyrdTestServer, repository Postgres, scoped Wyrd workload credentials,
isolated CLI profiles and controlled upstreams. A loopback observer recorded
request shapes on the client side. The receiver checked that the provider
credential arrived and the Wyrd key did not. External proxy requests were
denied. Each edit started with a random file value absent from the prompt.
Verify the read result on the next request, the subsequent tool output,
the actual destination file and the CLI exit. Compare against captured
Bifrost outcomes after flushing. One row alone cannot establish settlement.

## Claude Code 2.1.354

Accepting exactly `beta=true` on POST /v1/messages let the client reach
the receiver. Duplicate beta, false, beta plus a key parameter and an
unrelated query each returned HTTP 400 with WYRD_AUTH_400_BAD_TOKEN_FORMAT
and no dispatch. The body retained cache markers and context management.
The five beta values sent by the client were absent upstream. A receiver
that accepts this mismatch cannot prove Anthropic compatibility.

The bare Read/Write profile offered only Read. A tool error left the file
unchanged even though the CLI exited 0. With Read and Bash and permission
for the exact local copy command, the client completed the edit and returned
DONE. Check the actual effect and matching tool result in acceptance.

**P0.** Limit the query exception to the tested route and value. In
[ingress](../../../../crates/wyrd/wyrd-server-gateway/src/ingress.rs)
validate supported version, beta and field combinations. Recreate approved
headers only on the [Anthropic binding](../../../../crates/wyrd/wyrd-gateway/src/providers/anthropic.rs).
Require a receiver that rejects missing required pairs. Preserve native
cache metadata and verify accounting separately. No generic header relay.

## Codex CLI 0.180.0

Set `web_search = "disabled"` at the top level of the custom provider
profile. The CLI omitted hosted search and retained three namespaces and
four ordinary functions. All seven declarations reached the receiver
through the experimental [Responses contract](../../../../crates/skald/skald-spec/src/wire/openai_responses.rs).
The CLI used exec_command to read and copy the file, replayed matching
outputs and completed with exit 0. The baseline with search enabled
rejected web_search independently of namespace declarations.

**P0.** Document disabled search for this journey. Preserve typed
namespaces and nested function schemas with their local identities.
The client executed an ordinary function here. Verify a namespaced call
and result separately before advertising that combination. Do not enable
paid search, flatten names or silently discard declarations. Keep the
qualified model metadata warning visible until verified.

## Context reduction and cancellation

The receivers reported high first-turn usage to trigger each real CLI's
context policy in a short session. These are fixture inputs, neither actual
prompt sizes nor performance measurements. Each client read a random value,
requested a summary through its existing inference route, sent the returned
marker and value in the next request, executed a local copy or write and
returned the tool result. Each final run produced the correct file, exit 0
and four successful Bifrost call records. No count or separate compaction
endpoint appeared.

| Client | Trigger and observed summary route |
|---|---|
| Claude Code | 199,000 input tokens. Messages with a text-only summary instruction. |
| Codex CLI | 40,000 input tokens with [automatic compaction threshold](https://developers.openai.com/codex/config-reference) 32,000. Responses without tools. |
| Antigravity 1.6.7 | 980,000 prompt tokens. Native streamGenerateContent with a summary instruction. Returning another tool instead of text caused summary retries. A tagged text summary allowed continuation. |

Separate direct SIGINT runs after message_start and response.created closed
the upstream connections and recorded one cancellation each without replay.
Claude reported an execution error with exit 0. Codex exited 1. Retain the
[Antigravity cancellation evidence](early-qualification.md#antigravity-cli-167).
Client IP connections were loopback only. Blocked proxy requests included
GitHub, ChatGPT, Google Play and the Antigravity updater.

**Scope.** Require ordinary inference accounting for summary calls and
continuation after reduction in P0. Keep general exact counting and remote
compaction in P1. The experiment does not establish behavior at real context
limits, provider summary quality or an independently measured debit.

## Google signed replay

OpenAI Python 3.14.1 consumed a controlled Chat SSE response using
`chat.completions.stream` and `get_final_completion()`. Two tool calls
received interleaved argument fragments. Only the first carried
`extra_content.google.thought_signature`. Passing the assembled assistant
message back to the SDK with results in reverse order preserved both IDs,
arguments, result order and the signature on the first call only.

Replaying the SDK body through Wyrd with an explicit output limit failed
before dispatch. Removing nulls alone failed. With nulls omitted, either
`index` or `extra_content` independently caused rejection. Removing both
reached the controlled Gemini receiver, which deliberately returned 400.
Adding back `annotations: null` or function `parsed_arguments: null` one at
a time independently restored the contract rejection. This diagnostic
subtraction is never an acceptable production translation.

**P0.** Accept the observed replay shape at the [Chat contract](../../../../crates/skald/skald-spec/src/wire/openai_chat.rs).
Handle the nullable SDK fields narrowly. Validate indices against call
order and preserve IDs as the result keys. Emit the opaque signature on
the corresponding tool delta and restore it to the same [Google part](../../../../crates/wyrd/wyrd-gateway/src/protocols/google/mod.rs).
Prove the full two-turn SDK journey through Wyrd independently on Gemini
and Vertex. The SDK experiment proves serialization only.
