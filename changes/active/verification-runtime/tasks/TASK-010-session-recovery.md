---
id: TASK-010
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-008, TASK-009]
---

# Resume Agent turns from the accepted compaction

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Replace [HostedSessionStore](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L45)
with 009's Agent adapter implementing Skald `SessionMemory`. Lifecycle
supplies 008's queued state operations. Keep Skald types in the adapter
and the dependency pointing from lifecycle to Agent. Keep the journal
in the host. Direct calls have no queued session.

## Acceptance

1. **REQ-001, REQ-006, REQ-007, REQ-010** Move the [session library case](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L289).
   Given an accepted compacted turn and trailing exchanges, the next
   request uses the validated continuation only, even at a small limit.
   Reuse the existing append and lease-loss checks.

   Evidence, `625cfd22b` plus the staged 002-009 and this working tree:
   the case moved to `vala-verify-agent` as
   `session::tests::only_the_compaction_checkpoint_is_replayed`, and that
   library passed 20 of 20. The retained lifecycle session case covers append
   and lease loss through `SessionState`. `HostedSessionStore` is gone;
   `hosted/journal.rs` keeps only the journal. Direct calls supply no session.
2. **REQ-004, REQ-006** Use the [existing compaction case](../../../../crates/vala/vala-verify/tests/integration/blocks_agent.rs#L5979)
   for the Agent boundary. At the lifecycle boundary cover only the gap
   using the real graph and session adapter. Resume a compacted
   invocation with known prior spend and a retry still available.
   Observe the accepted continuation, next allowed attempt and remaining
   calls at the resource boundary. Do not supply a new attempt number or
   counter. [Hosted compaction](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_compaction.rs#L1802) sets
   those explicitly and only proves the conversation portion.

   Evidence, same tree: the 4 `sessions::` cases passed in the Agent
   integration binary.
   `a_resumed_agent_keeps_its_compaction_attempt_and_remaining_calls` passed
   in `vala-verify::dispatch`. Its first claim spends 2 of 3 tool calls,
   compacts and stalls. Its second is built only from the stored revision:
   the first request carries the continuation and neither the superseded nor
   the trailing content, the toolset sees attempt 2, and one more call runs
   before the budget refuses. The gateway, tool and stored row are in memory.
   The normal tree of `vala-verify-agent` has no lifecycle, history, server
   or `wyrd-sql` package. The server and `wyrd-testing` targets compile. The
   hosted compaction journey was not run and stays with integrated review.

## Enclosing future sizes

REQ-007 diagnostic: `size_of_val` on the unpolled boxed futures of
`QueuedSession<RunState<_>>` in `dev:test` (test profile, macOS arm64), using
a temporary probe since removed. `HostedSessionStore` was not measured.

| Future | Bytes |
|---|---:|
| `SessionMemory::recent` | 32 |
| `SessionMemory::append` | 216 |

Neither future awaits anything. The change adds no wait on PostgreSQL, Scribe,
object storage or Vault, and no lock is held across an await. A resume still
clones and decodes one checkpoint; an append still encodes one turn.
