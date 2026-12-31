---
id: TASK-012
kind: implementation
status: complete
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-008, REQ-009, REQ-010]
depends_on: [TASK-010]
---

# Make native Antigravity compatibility reproducible

[Phase 7](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

TASK-007 protects signed Google behavior. TASK-010 supplies the shared
[real CLI journey](TASK-010-claude-code.md#common-session-proof-for-phase-7).
The [temporary probe](../design/early-qualification.md#antigravity-cli-167)
already worked. Close the durable acceptance and onboarding gap through
the shared external CLI journey and gateway docs owners. Do not add new
gateway machinery solely for a passing route. No Gemini CLI substitute.

## Acceptance

1. Document and run Antigravity CLI 1.6.7 with modelProvider gemini,
   the Wyrd origin and key and the tested customModelsConfig entry.
   Select gemini-api://gemini/gemini-3.5-flash. Inspect the actual native
   streamGenerateContent path at both boundaries. Never infer success
   from the display label or accept a bare model. Preserve auth scope.
   *Evidence:* the lane compares every request at both boundaries. Wyrd gets
   `/v1beta/models/gemini/gemini-3.5-flash:streamGenerateContent?alt=sse`, the
   supplier gets the same path without the deployment and an identical body.
   The only supplier credential is its own key; the Wyrd key never arrives.
   The CLI refused both the bare address and the display label before any call.
2. Verify native read and write calls, IDs, opaque signed parts and
   corresponding responses through the next turn without stripping the
   prefix at the client. Keep a complete signed replay distinct from
   the reduced conversation if compaction drops earlier parts.
   *Evidence:* a session without a summary ends with both signed calls, each
   exact and followed by its own successful result. The summary session proves
   the reduced form separately: the read call is gone and its marker remains.
   IDs and signatures are random per run.
3. Exercise the common session with the pinned Antigravity binary.
   Require its actual text-summary request on GenerateContent, marked
   continuation and successful file edit. A summary retry without the
   expected tool result cannot pass. Verify cancellation directly.
   *Evidence:* 980,000 reported prompt tokens trigger the summary request. It
   must carry the signed read and a result holding exactly the seeded value.
   The write needs the whole summary, value included, back in one part.
   Exactly four calls settle, with exact usage, cost and one staged record
   each. The interrupted client exits 1; the lane observes upstream EOF, one
   request, one `cancelled` row and released concurrency.
4. Publish working configuration and version-specific limitations. Check
   docs against actual invocation. No extension of compatibility claims
   to other versions, translated Chat, Vertex or live service.
   *Evidence:* the gateway page publishes the tested settings, command and limits.

## Verification

Run TASK-010’s new test:gateway:coding-clients lane selecting Antigravity
and docs:check for the published setup guide. Verify the external script
through that invocation. Reuse TASK-007 protocol proof unless that boundary changes.
TASK-011 shares harness and documentation resources only. Integrated
acceptance needs all three binary results on equivalent inputs, including
any rerun invalidated by later common harness changes.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Code at d9a97ff30f on base 09caa89e43. No gateway or other Rust file changed.
All commands exit 0:

- `test:gateway:coding-clients antigravity` and `test:gateway:coding-clients claude`
- `docs:check`, `py:lints`, `lint:workspace:governance`, `git diff --check`
- `ruff check` and `ruff format --check` on the script, at its 100 columns

Baseline: no base run. The final candidate has no failure to compare. Early
failures were in new proof or in the shared trace reader, described below.

Five injected faults each failed the journey for the intended reason: a tool
error, an altered signature, no summary trigger, a tool call answering the
summary request, and the updater left on.

Shared trace reader, all from the C library resolving `localhost`:

- strace abbreviates a short netlink message. Its payload is now ignored, but
  only when the destination is a readable netlink socket.
- A `connect` to loopback port 0 sorts addresses and sends nothing, so it is
  not a destination. Remote port 0, and any send to port 0, still fail.
- `reached_only` takes several URLs and requires every one. The interrupted
  client reaches Wyrd, and the observer only if the observer denied something.
- The self-check gained five refused entries and two accepted ones.

Limits:

- Antigravity 1.6.7 sends usage reports to `play.googleapis.com`. No tested
  setting or variable stops this under `--print`. The observer denies and
  prints each attempt, and any other host fails the lane. The docs say so.
- `AGY_CLI_DISABLE_AUTO_UPDATE=true` stops the updater request.
- The supplier is controlled, never live Gemini. Only headless `--print` with
  `--no-server` is proven. The lane needs Linux strace.
- Integrated acceptance still needs all three clients on the merged harness.

Round 1 repairs, in the coding-client script only, on the branch with
87de7954b3 merged:

- The supplier checks the read result for the exact seeded value, as a whole
  line, before it summarizes. The resumed turns must carry the exact summary
  text in one part. Another well-formed value in the result is refused, and
  so is a summary with a changed value even when the seeded value appears in
  another part.
- A CLI must exit 0 from `--version` and report the pinned version first. The
  lane opens with a self-check that runs stub CLIs: `agy 1.6.8 previous 1.6.7`
  with exit 0 or 1, the right version with exit 1, and empty output all fail.
- `test:gateway:coding-clients antigravity` and `claude` exit 0 again, as do
  `ruff check`, `ruff format --check` at 100 columns, `py:lints`,
  `lint:workspace:governance` and `git diff --check`. Docs are unchanged, so
  `docs:check` was not rerun.
