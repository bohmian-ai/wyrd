---
id: TASK-002-R2
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 9
requirements: [REQ-013]
original_task: ../../tasks/TASK-002-agent-tool-sources.md
prior_remediation: ../task-002-5f1b600a6-20261122/TASK-002-R1-content-identity-and-proof.md
review_base: a7338de8c08ca55fe88c287f2ec573bb2e74a620
review_candidate: 571d0e4c242d90896fa9c7c475152a149627cd34
findings: [FIND-TASK-002-10, FIND-TASK-002-11]
---

# Preserve failed tool-result status through session continuation

A continued Agent session must retain whether each prior tool call succeeded or
failed, alongside its content and media. Keep the repaired call/result grouping
and correct the status loss in the existing session owner. Complete the mandatory
documentation on the new or materially changed test helpers. Full diagnoses and
independent validation are in [findings-validation](findings-validation.md).

## Existing owners and smallest correction

- **FIND-TASK-002-10 — REQ-013:** the live loop knows each result's success flag,
  but the grouped session record drops it and conversion restores success for
  every result. Consequently a previously failed result becomes Anthropic
  `is_error: false` on continuation. Preserve the result status through the
  existing SessionExchange/session conversion and provider request path. Keep
  successful and failed results in the same complete exchange, including typed
  media and exact call IDs; do not create another memory or provider pipeline.
- **FIND-TASK-002-11 — mandatory changed-item rustdoc:** document only the
  RecordingProvider constructor, last_messages helper and send implementation
  identified by validation in `session_journal.rs`. Include the relevant named
  invariant panics, fallible behavior and observable request-recording behavior
  where applicable. No runtime change or invented test is needed for docs alone.

The original findings 1–8 are closed by R1; preserve their valid evidence and
corrections. Finding 9 is waived by the maintainer. Do not reopen those findings
or add benchmark work.

## Observable closure

1. **Failure status survives a real continuation request** (FIND-10; REQ-013).
   In the existing session integration fixture, execute an assistant turn with
   successful and failed tool calls, retain the complete exchange, then continue
   the same session. Assert each replayed result retains its actual success flag,
   and inspect the outgoing Anthropic request: the failed result has
   `is_error: true`, the successful result has `is_error: false`, and their
   originating call IDs, grouping and supported content/media remain intact.
   The current unconditional successful replay must fail this assertion before
   the correction. Reuse the request-capturing fixture and session conversion
   owner; no live provider or credentials are needed. Retain the existing Chat
   call/result/media continuation and single-append complete-exchange assertions.
   - **Evidence (PASS).** Test `session_journal::a_failed_tool_result_stays_failed_in_a_continued_anthropic_request`
     (`crates/skald/skald-agent/tests/integration/session_journal.rs`), command C_FAIL.
     It runs an Anthropic Agent whose turn calls `chart` (c1, cells and an image) and
     `tool_fail` (c2), then continues the session and asserts: the one stored exchange
     keeps `failed` false/true; the continued request has one assistant message with
     both `tool_use` ids, then `tool_result` c1 `is_error: false` with cells and the
     base64 image and c2 `is_error: true` with the error text; the replayed
     conversation results are ok/failed.
   - **RED** (before the correction, on 571d0e4c2 plus the test): the request assertion
     failed with left `[(Some("c1"), Some(false)), (Some("c2"), Some(false))]`, right
     `[(Some("c1"), Some(false)), (Some("c2"), Some(true))]`. An earlier ordering of the
     same test failed first on the replayed conversation flags for the same cause.
   - **GREEN:** C_FAIL 1 passed; C_ALL 135 passed, which includes the retained Chat
     continuation and single-append tests named in verification.md.
   - **Correction at the existing owner:** `SessionTurn.failed`
     (`crates/skald/skald-agent/src/session.rs`), written by the loop's exchange
     storage from the live result's flag and read by both session conversions. It is
     omitted from stored JSON when false, and
     `session_conversion::session_turn_round_trip_all_roles` asserts a turn stored
     without it reads as succeeded and a failed result round-trips. No status is
     inferred from content. The fixture gained `RecordingProvider::named` and an
     Anthropic arm in `last_messages`; no other memory or provider path was added.
   - **Limitation:** OpenAI Chat has no result error flag, so its request is unchanged;
     Gemini and Responses serialization of the flag was not exercised here.
2. **Changed helpers meet the item documentation rule** (FIND-11).
   Read the three identified items and verify their rustdoc describes their actual
   behavior, errors and panics as applicable. Do not document unrelated untouched
   helpers or change working behavior to satisfy this documentation correction.
   - **Evidence (PASS, content review).** `RecordingProvider::new` now states the
     queued-response order and empty request record; `last_messages` has `# Panics`
     (no request, other dialect, serialization, poisoned lock); `Provider::send` states
     that it records then answers, `# Errors` for an exhausted queue and `# Panics` for
     the lock. The new `named` helper and Anthropic response helpers are documented.
     `mise run lints` clean. No unrelated helper was documented.

## Verification and evidence

Own runtime proof in existing skald-agent session integration/conversion and
request-builder tests. Use the focused nextest runner already recorded in
[verification](verification.md), through mise. Record actual new test names,
exact commands, expected RED, GREEN and candidate identity before implementing
the behavioral fix. Run Rust format/lints and the affected focused tests.
Only broaden checks if a changed public projection or actual failure requires it.

### Recorded commands

Candidate: working tree on `571d0e4c242d90896fa9c7c475152a149627cd34` (uncommitted).

- C_FAIL: `mise exec -- cargo nextest run --locked -p wyrd-skald-agent -E 'test(=session_journal::a_failed_tool_result_stays_failed_in_a_continued_anthropic_request)'`
- C_ALL: `mise exec -- cargo nextest run --locked -p wyrd-skald-agent`
- `mise run fmt`, `mise run lints`, `git diff --check`: clean.

TDD for this task: PASS (RED recorded before the production change). The historical
violations named below stay as disclosed.

Carry forward R1's SDK, hosted MCP, identity and recovery proof where unchanged.
Preserve disclosed historical TDD violations, including R1's early exchange-field
addition; later passing assertions cannot repair that history. No benchmark,
full journey suite, new session API feature or performance claim is required.
