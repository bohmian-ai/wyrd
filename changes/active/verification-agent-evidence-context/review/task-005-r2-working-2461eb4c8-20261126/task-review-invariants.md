# TASK-005-R2 reader and resource review

Subject: the user-requested uncommitted candidate on
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`. Root identified the reviewed
source/authority set as 2,922 files with SHA-256
`60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
Reviewed the working diff from that base, actual working source and assertions,
R2 task and prior source-backed finding. No candidate source was changed.

This specialist owns FIND-TASK-005-2 closure and materially changed selection,
returned-content and reference-byte accounting. The domain reviewer owns
foreign-tenant proof, citation location semantics and persisted evidence.
Unchanged format/schema/GIF/cursor evidence is carried forward, not restarted.
CodeGraph preceded targeted source tracing. The working candidate is explicit
maintainer scope; absence of a candidate commit is not itself a blocker.

Authority: committed REQ-015–016, R2's shared-memory correction, hosted capacity
and Artifact inspection in `architecture/wyrd-design.md`, root/nested contributor
rules, testing and review workflow. Existing Agent-only/accepted-authority
decisions persist; the maintainer explicitly approved consumed and attachment
mapping persistence. This report neither expands that scope nor uses the
unrelated working-tree spec revision as replacement behavioral authority.

## Boundary closure

| Boundary | Implementation and assertions inspected | Assessment |
| --- | --- | --- |
| Source/returned-content lifetime | `Selected` carries ByteCharge; `kept_charge` retains content bytes; `Invocation::open` transfers it to attempt-owned `Delivered`. `Delivered::keep` merges without a second ledger charge. Remote bounded images use the same owner. | Prior premature release at reader return is corrected. Newly appended reference IDs remain unaccounted below. |
| Attempt lifetime and release | Hosted ToolSession keeps Invocation through its guard/tools/code. Shared Delivered dies with attempt ownership. `selections_charge_working_memory_and_returned_content` asserts nonzero held bytes and explicit transfer/drop; `opened_content_stays_charged_until_the_session_drops` tests ordinary completion and abort. | Credible source/recorded proof. A separate failure test is not demanded merely to repeat the same ownership drop; the relevant release mechanism is shared. |
| PDF pre-parse admission | Selection reserves twice source length before `Image::dimensions` invokes whole-document cloning/parsing. Busy on invalid PDF-shaped bytes under cramped capacity demonstrates reservation occurs before an unreadable parse result. | Prior allocation-before-admission ordering defect corrected. No exact parser/RSS claim is inferred. |
| Busy no-delivery | Existing real hosted Artifact capacity-refusal test remains recorded passing, with no provider image on refusal. | Credible preserved negative proof. |
| New references and final result cap | Images and rows receive IDs after selection accounting. ToolSession serializes value/media through existing Capped writer before delivery. | Final result-byte ceiling remains enforced by explicit refusal. Retained-memory accounting still omits the returned ID strings. |

Actual executable assertions and TASK-005's R2 command/results were inspected.
The record reports 103 Rust focused tests and nine Artifact Python journeys;
this review did not rerun tests or claim fresh runtime results. No historical
RED recreation or benchmark is needed.

## Remaining FIND-TASK-005-2 — VIOLATION

The original returned-content memory invariant is not fully closed. This is
the same stable finding and correction boundary, not a new product requirement.

**Authority:** REQ-016 applies existing memory limits to inspection;
`architecture/wyrd-design.md` hosted capacity requires actual retained bytes to
remain charged and forbids promising occupied capacity twice. R2 expressly
requires charges with returned content through the consumer lifetime.

**Locations:** hosted/inspection.rs:203 and 308–314 finalize image/table retained
charges; hosted/tools.rs:777–782 transfers that charge before cite(); 832–840
then clones each ID into returned content. Text accounting at
hosted/inspection.rs:469–470,497 explicitly includes REFERENCE_BYTES, unlike
the other two content kinds. Workspace::issue at workspace.rs:1331–1347
accounts the separate stored Citation, not the ID string in the returned
image/table payload.

**Starting condition and trigger:** a normal exact native Artifact is opened
as an image or a bounded table. For example, 200 tiny CSV rows are returned and
the caller cites the resulting row references. Under contention, the host may
have room for charged cells and citation objects but not the additional ID
strings retained by the model conversation.

**Expected:** account the complete retained content, including newly materialized
reference strings, before publishing those allocations. Refuse Busy when that
growth cannot fit and release all retained accounting with the attempt.

**Actual:** image retained charge is only the base64 data length; table retained
charge sums header and cell string lengths. That charge is moved into Delivered
before cite adds each `Some(id.to_owned())`. No subsequent growth accounts for
those returned IDs. Every normal ArtifactsOpen uses a workspace; its issue()
charges the stored Citation's fields and slot but does not include the separate
returned ID. Thus a 200-row tiny table retains approximately 200 additional ID
strings outside its content charge, and ordinary repeated opens accumulate that
gap. Text already reserves ID room, demonstrating the missing equivalent path.
The task acknowledges the image/row reference-byte omission.

**Consequence:** lifetime retention is now correct for the bytes admitted, but
the admitted amount is finalized before the payload is complete. The process
can still promise memory occupied by those added strings. This is a concrete
mandatory accounting boundary, not a claim about allocator overhead or a demand
for exact RSS measurement.

**Root cause and smallest correction:** content accounting and citation emission
remain separate stages, and the first stage seals the charge before the second
adds fields. Complete accounting at the existing shared selection/citation/
Delivered owner so image, table and text reference strings are reserved before
materialization and retained with their values. Reuse ByteCharge/ByteLedger and
Busy; do not add a parallel resource system or enlarge arbitrary envelopes.

**Observable closure:** a focused hosted citable image/table read must show that
the retained content charge includes its actual returned IDs, in addition to
the independently charged citation collection. Insufficient remaining capacity
for those IDs must refuse Busy before content delivery. Keep release-on-drop/
abort and existing no-image-on-capacity-refusal proof. Existing selection-only
tests without cite() cannot establish this final payload accounting. Confirm
actual focused test names after implementation and use the existing mise Rust
and real hosted integration runners; no full suites or new benchmarks.

**Scope distinction:** image/row IDs may cause the final serialized result to
cross the per-call byte limit, but existing ToolSession::dispatch Capped output
then refuses it explicitly. No oversized delivered-result defect is proposed.
The retained finding is solely unmanaged returned ID memory, not a request for
additional pagination behavior or a distinct result-limit finding.

## Limits and handoff

Only this report was written. No source, fixtures, generated docs or dependency
inputs were modified, and no Cargo/Python run was launched. The fresh validator
independently confirmed the returned-ID accounting trace before report closure.
Root must reconcile the full acceptance matrix, all reports and source
fingerprint before delivering the verdict.
