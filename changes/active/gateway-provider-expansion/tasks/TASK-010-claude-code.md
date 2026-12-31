---
id: TASK-010
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-005, REQ-008, REQ-009, REQ-010]
depends_on: []
---

# Complete Claude Code sessions with validated Messages options

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Start phase 7 after phase 6 rollout. Native Messages needs its own
proof independent of the translated Chat path. Extend ingress.rs,
the Anthropic provider and Skald auth at their existing boundaries.
Use [observed client settings](../design/experiments.md#claude-code-21354).
Do not forward arbitrary headers or change raw key scope.

## Acceptance

1. Claude Code 2.1.354 selects anthropic/claude-sonnet-4-6. Accept the
   literal beta=true on POST /v1/messages and the existing query-free
   path. Reject duplicates, false, unrelated names and URL credentials
   before dispatch. No other route inherits this exception. Extend native
   Anthropic SDK cases for this exact model on the query-free path. Check
   bounded buffered and streamed text, native errors and terminal usage.
   Verify the Messages path, unqualified ID and supplier-only auth.
   *Evidence:* `native::anthropic_beta_query_sends_only_approved_options`
   and `test_gateway_native_clients.py` pass, including the unchanged
   supplier error and `claude-sonnet-4-6` as the answering model, buffered
   and streamed. OpenAPI names the query and both headers.
2. Check the actual version and supported beta/body pairs. Reject
   incompatible options before sending content. A receiver must refuse
   missing required headers. Observe cache markers and read/write usage
   without double charging. Include absent counters. Preserve supplier
   auth without passing caller credentials. The prototype lost betas.
   *Evidence:* `betas_are_rebuilt_from_the_approved_list` and the native
   journey pin the approved set, refusals and cache usage. The CLI supplier
   refuses any turn without version 2023-06-01 and exactly all six observed
   betas, and the lane checks the same version arriving at Wyrd. Six is one more
   than the experiment recorded (`thinking-display-updates-2026-08-18`).
   Unknown betas are refused, so a newer client may need a new entry.
3. Complete the common session below through Messages using Read and
   scoped local copy permission. A tool error with exit zero must fail.
   *Evidence:* the lane passes with exactly four supplier requests: read,
   client summary, copy and answer. Bodies match apart from the model ID.
   Each has one recorded row with exact usage and cost, three lacking some
   cache counter. A tool error, lost summary or retry fails it.
4. Apply the cancellation check below to Claude Code. Confirm upstream
   closure and settlement even if the interrupted client exits zero.
   *Evidence:* the interrupted client exits 0. The lane still observes
   upstream EOF, one request, one `cancelled` row, one staged record and
   released concurrency.

Execution record, code at 1d981202b3 on base 95ac55b081. All commands exit 0:

- `test:gateway:coding-clients claude`. A missing CLI, version 2.1.300 or a
  missing strace each exits 1 and is named.
- `test:gateway:native:inner` 27/27 and `wyrd-server-gateway --lib` 110/110,
  both under repository Postgres
- `wyrd-gateway` and `wyrd-skald-providers` `--lib` 169/169
- `py:test:gateway:native:inner` 9/9, plus 22/22 in the two other gateway
  files that share the Anthropic fixture
- `test:ingress:journey`, `test:principals:integration`
- Clippy with warnings denied on the affected crates and gateway test,
  `lint:workspace:governance`, `fmt:check`, `check:deps`, `codegen:check`,
  `py:lints`, `py:typecheck`, `docs:check`, `git diff --check`

Baseline: no base run. The final candidate has no failure to compare. Two
early failures were in new proof: a usage-order assertion, and direct
connections to api.anthropic.com. The lane now sets, and the docs publish,
`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`.

Round 1 repairs:

- Edited Rust files opt in to the Clippy size lints with no suppression.
  Dispatch, the attempt walk, capture projection and six existing gateway
  tests were split without changing their assertions.
- strace follows each client's whole process tree in both runs. The session
  must connect to the observer alone and the cancellation to Wyrd alone. A
  helper that ignores the proxy, over IPv4 and IPv6, is shown to fail first.

Round 2 repair, in the coding-client script only:

- `strace -s 0` alone printed a `sendmmsg` batch as `[...]`, which passed
  unread. The trace now uses `-e abbrev=none -s 0`: every destination is
  printed and no payload byte is.
- Each traced call must show one readable destination per message.
  Abbreviated, undecoded, cut-short and unknown entries fail, as does
  io_uring. The self-check covers such entries, and proves a `sendmmsg`
  batch that hides a second destination behind Wyrd's fails by itself.
- `test:gateway:coding-clients claude` passes again with both client runs.
  Rust, Postgres and ingress results above are unaffected and were not rerun.

Round 3 repair, in the same script only:

- A split call that never resumed was read as if complete, so an unfinished
  `sendmsg` showing `msg_name=NULL` passed. Unresolved, overlapping and
  mismatched split calls now fail, as does any call without its result.
- The self-check puts each of 17 unreadable entries beside a valid Wyrd
  connection and process exit, and `reached_only` must refuse it. The same
  trace with a properly split call qualifies.
- `test:gateway:coding-clients claude` passes with both client runs.

Limits: the supplier is controlled, never live Anthropic. Only headless
`--bare --print` is proven. The lane needs Linux strace. Settings are in the
existing gateway page.

## Common session proof for phase 7

Each client task owns the following proof on its own pinned binary. Reuse
WyrdTestServer, repository Postgres, existing Python gateway support and
controlled receivers. Add a focused mise lane (proposed test:gateway:coding-clients)
with client selection and an external journey script
alongside scripts/server/test-sdk-transport.py, following test:ingress:journey.
Keep subprocesses outside SDK tests. Share setup starting with Claude Code.
Coordinate test registration and shared harness edits. Do not substitute
SDK calls or the live agent-readiness lane. No live credentials.

- Run the unmodified binary in an isolated profile with only a Wyrd key.
  Capture all destinations including auxiliary requests and denied traffic.
  Verify qualified address and supplier-only auth. Fail direct inference.
- Require the real read of an unpredictable file value and matching tool
  result before the receiver supplies a marked summary. Use the observed
  [usage triggers](../design/experiments.md#context-reduction-and-cancellation)
  for client-initiated reduction. Verify summary request and marker in the
  resumed turn, edited file, returned result and final answer. Check all
  billable attempts including summaries, attribution and eventual evidence.
- Interrupt a separate active stream directly. Observe upstream EOF, no
  replay, cancellation evidence and exactly one terminal settlement.
  Publish tested settings and limits. No independent count/compact API.

## Verification

Run affected server PG ingress and wyrd-skald-providers auth cases,
Rust gateway HTTP and native Python Messages checks. Run the new
test:gateway:coding-clients lane for Claude separately. Missing or wrong
binary versions must fail by name. Keep routine lanes independent of CLI
installs. Reuse the common lane in TASK-011 and TASK-012. No existing
gateway aggregate exercises these binaries.

Apply shared file and Clippy caps, open baseline and evidence rules.
