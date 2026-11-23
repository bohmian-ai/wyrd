# Session boundary remediation review

Reviewed candidate `571d0e4c242d90896fa9c7c475152a149627cd34`, remediation
baseline `a7338de8c08ca55fe88c287f2ec573bb2e74a620`, prior candidate
`5f1b600a656332403d2a8639998e25a6105d8c71`. HEAD remained the candidate.
Scope: FIND-TASK-002-3 / REQ-013, changed session grouping and supported
consumers, failure/cancellation, request replay, and R1 scenario 3 assertions.
Other findings and TASK-003 were excluded, except the primary closure reviewer's
rustdoc proposal (forwarded by coordinator) independently validated below.

Authority: approved supplied spec revision 9, REQ-013 (`spec.md:433–449`),
Agent owner (`architecture/wyrd-design.md:661–700`), root AGENTS.md,
`agent_docs/rust.md`, `agent_docs/maintainer-style.md`, `TESTING.md`, and
`changes/spec-driven-development.md`. The task and remediation describe proof;
they do not add session promises. CodeGraph was consulted before source/caller
searches. No source/task/spec edits, Cargo commands, or benchmarks were made.

## Coverage and prior closure

| Boundary | Source and proof | Assessment |
|---|---|---|
| Originating assistant call | `loop_runtime.rs:516–528,593,735–758` retains native `MessageNum`; `:834–848` replays it before its results | Original orphan-call defect repaired |
| Every result and atomic grouping | `loop_runtime.rs:600–729,731–758` collects all results, sorts call order, stores one exchange; failing tools and callback refusals become result turns | Group linkage repaired; failed status concern S-01 below |
| Native image and cells in continuation | `session_journal.rs:552–686` continues the same session, then inspects `RecordingProvider::last_messages`; asserts assistant IDs c1/c2, consecutive matching tool IDs, cells text, failure text, two total tool results, and media after both results naming c1 with expected data URI | Credible structural proof of original FIND-3; stronger than prior request-ignoring fixture |
| One append per group | `a_tool_exchange_appends_as_one_turn_with_every_result`, `session_journal.rs:198–265`, asserts no standalone tool append, one assistant exchange, c1/c2 result order and error text | Correct assertion boundary for grouping |
| Serialization/public Rust | `session_conversion.rs:133–205` includes serialized exchange round trip; `session.rs:56–74` defaults absent exchange/media; `skald-agent/src/lib.rs:53–55` and `wyrd/src/agent.rs:10–16` export exchange with turn and memory | Existing stored text turns remain readable; caller struct literals updated |
| Existing consumers/adapters | Repository references show session producers/consumers only in Agent and Rust test backends. Python has run-config projection but no SessionTurn/SessionMemory binding/backend; no Python-lifetime or adapter changes required | No omitted shipped session adapter located |
| Shared owner | Session struct and Agent loop own persistence/replay; unchanged request-builder converts to native provider messages | No second session engine or hosted-only repair |

The supplied R1 record reports 134 package tests passed and C_SES passing.
I inspected assertions and source rather than independently rerunning them;
the coordinator owns fresh execution. `C_SES` filters `/tool_media_/` and thus
does not itself select the separately renamed group-append test; the reported
whole-package run includes it. This report does not claim new runtime results.

The test's media request assertion uses string containment for data URI rather
than an exact nested type assertion, but in combination with production
`request_builder.rs:433–451` (constructs native OpenAI image parts) and prior
provider conversion coverage it establishes the original grouping repair.
Do not reopen unchanged provider conversion simply because this fixture uses
Chat. S-01 arises specifically from newly persisted failed results.

## Failure and lifetime trace

Tool invocation errors become `ok=false` result turns, with media removed,
at `loop_runtime.rs:667–720`; before/after-tool callback aborts also return
result turns. Ordinary tool failures do not abort group collection. Panic/error
returns from callbacks or journal appends fail the collection before the one
session append, so no call-only or result-only exchange is stored. Cancelling or
timing out before that append similarly leaves the already appended user turn
and any previous complete exchanges; there is no new guarantee of exactly-once
tool side effects, rollback, or storing interrupted work. `run_with` still uses
the same timeout/drop boundary (`loop_runtime.rs:169–183`). If append returns an
error, the existing SessionAppendFailed path propagates it. A backend's own
atomicity is not newly promised or implemented here.

The `From<SessionTurn> for ConversationTurn` remains a single-turn legacy
conversion; no current session replay caller uses it for exchanges. Actual
replay expands the group in `seed_session_recent`. Provider switching with a
stored native tool message fails the existing dialect check; valid cross-provider
translation of tool exchanges was not an accepted existing capability and is
not a new review requirement.

## S-01 — proposed INCORRECT: failed result loses native failure status

This is a **new proposal requiring independent validation**, not a retained
finding ID. It does not negate closure of the original missing-call defect.

- Authority: REQ-013 preserves shared results through continuation and existing
  error semantics (`spec.md:439–449`). The same shared owner already supplies
  the original failure to supported native providers.
- Exact defect: `loop_runtime.rs:740–753` destructures results with `..`, drops
  `ok`, and persists only role/content/call/media. `SessionTurn` has no status
  field (`session.rs:48–63`). Continuation converts every stored result to
  `ConversationTurn::ToolResult { ok: true, ... }` at `session.rs:179–184`.
  `request_builder.rs:453–475` maps this bool to Anthropic `is_error: Some(!ok)`.
- Concrete supported scenario: an Anthropic Agent invokes a tool which returns
  a normal ToolError, then completes its run and continues the same session.
  The original next provider request sees the result with `is_error:true`;
  the continued request replays the exact same failure with `is_error:false`.
  A before/after-tool refusal has the same loss. Call/result IDs remain matched,
  but a provider-native failure is reported as a success.
- Consequence: continuation changes the meaning of the observed result for a
  supported provider and for the returned continued conversation. The new Chat
  test checks failure text but cannot detect this because Chat's output format
  does not carry an explicit failure flag.
- Minimum correction boundary: retain result success/failure in the existing
  session exchange representation and use it during replay. Keep legacy
  success-only session entries readable. Do not infer status from error-looking
  JSON, which can also be successful tool data. Add a focused same-session
  Anthropic request assertion showing the same failed call is `is_error:true`
  before and after persistence, with unchanged linkage and successful result
  semantics. No new session engine, network provider, or broad suite is needed.

## Independent validation of primary closure reviewer's rustdoc proposal (forwarded by coordinator)

**CONFIRMED — mandatory VIOLATION, focused residual/new issue.** Original
ToolId documentation closure is unaffected. Root `AGENTS.md:152–154` explicitly
blocks missing rustdoc; `agent_docs/rust.md:235–241` includes private test helpers
and requires Errors/Panics and async partial-progress documentation.

The actual remediation diff changes `session_journal.rs:864` constructor to
initialize request retention, adds `:872 last_messages`, and changes `:894 send`
to record the request. Constructor and send lack item rustdoc; last_messages
has a purpose sentence but no Panics section despite lock/serialization expects
and explicit unsupported/missing-request panic (`:873–880`). Send now panics on
poisoned requests lock (`:895–897`) and can return ProviderError after recording
the request (`:898–901`). This is an explicit gate rather than subjective style.

Minimum correction: document the constructor's queue/empty recording intent;
document last_messages' OpenAI-Chat assumption and panic conditions; document
send's recording/response-queue side effects, empty-queue error and lock panic,
and relevant cancellation/partial progress. Do not expand to unchanged
responses/stream/name or alter production behavior to satisfy this finding.

## Limits

Original FIND-3's missing originating-call failure has credible source and
assertion closure. S-01 needs the primary reviewer's independent validation;
the primary closure reviewer's rustdoc proposal has received that validation here. Preserve
the recorded SessionTurn.exchange test-first violation independently of
behavioral acceptance. Benchmarks were explicitly waived. No live provider,
Cargo, lint, or fresh executable verification was run by this specialist.
