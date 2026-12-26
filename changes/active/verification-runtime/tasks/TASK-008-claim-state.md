---
id: TASK-008
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-001, TASK-003, TASK-004]
---

# Keep live claim state and snapshot progress in Vala

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Move [live mutations](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L633)
and [snapshot scheduling](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L354)
together into `vala-verify::RunState`. Start from 003's decoded value,
implement 004's callbacks and use 001's recording contract for physical
writes and receipts in both hosts. Keep the existing cumulative format,
bounded encoding lane, outbox and physical retries. Switch the graph,
session, publication and decision callers together. The runner consumes
the same required flush result for every transition.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** Move the relevant state library cases. Apply transitions
   to a recovered claim and inspect its next snapshot. Retain attempt
   and spend, settlement order, frozen control and approval occurrence.
   A lost claim cannot mutate it. Keep the same charge through selection
   or release. No transition waits on the writer.

   Evidence, working tree on the staged 007 index: `dev:test` passed 18 in
   `vala-verify`, 12 of them `state::`, over the in-memory host's stored
   checkpoints. New `a_recovered_claim_extends_the_progress_it_restored`
   restores a stored revision and reads the next one back. The moved charge
   case now also counts the held revision's own copy, and the moved
   lease-loss case checks nothing is written after loss. The server's
   `state.rs` keeps only the Bifrost row, its batch identity and the read.
2. **REQ-004, REQ-006, REQ-010** Reuse [publication custody](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1869) for a
   replayed call and changed arguments. This case uses JSON. Verify File
   identity with the real lost-reply journey at integrated review, or
   here if the hosted publication path changes.

   Evidence, same tree: moved `a_call_keeps_its_original_publication`
   passed and now restores the stored revision rather than a live copy.
   `hosted/publications.rs` changed imports and type names only, so File
   identity stays with integrated review.
3. **REQ-001, REQ-004, REQ-007** Use [held writer cases](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1454) to observe
   in-memory progress while the first snapshot is pending. There is
   at most one outstanding per claim. The next snapshot covers every
   intervening change. The charged payload survives until drain and
   encoding waits for the bounded CPU lane outside the graph.

   Evidence, same tree: moved
   `held_changes_coalesce_into_the_next_revision` passed and now counts one
   offered revision while three changes are pending. In the server,
   `checkpoint_preparation_waits_for_a_shared_lane` and new
   `an_abandoned_revision_stays_charged_until_its_lane_drains` passed.
4. **REQ-004, REQ-005, REQ-010** Hold the required revision at the runner's common flush
   boundary. No retry, deferral, park or settlement can outrun it.
   Reuse refusal and lease-loss cases to detect false acknowledgement
   or another write after loss. Do not repeat this hold per caller.

   Evidence, same tree: `runner::flush` is the one wait before every ending,
   replacing four. `no_ending_outruns_the_required_revision` and
   `an_unaccepted_revision_never_ends_the_claim_as_offered` passed over a
   held Scribe; `dev:test` passed 5 in `wyrd-server-verification`
   `state::`. No journey was run.

## Enclosing future sizes

REQ-007 diagnostic: `std::mem::size_of_val` on the unpolled futures in
`dev:test` (test profile, macOS arm64), using temporary probes since removed.

| Future | Bytes |
|---|---:|
| `Writer::flush` over `ScribeRecording`, the spawned background flush | 976 |
| `Writer::write_next` over `ScribeRecording`, one revision | 952 |
| `ScribeRecording::reserve_checkpoint` | 360 |
| `ScribeRecording::record_checkpoint` | 816 |
| `RunState::persisted` | 104 |
| `runner::flush` | 520 |

Over the in-memory test host, `Writer::flush` is 1744 and
`Writer::write_next` is 1720.
