---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-04, VE-08, VE-09, VE-10, VE-13, VE-14, VE-15, VE-16, VE-20, VE-22, VE-25, VE-27, VE-29]
depends_on: [TASK-004]
---

# Settle the selected decision and publish only the winner

[Run only affected checks](../acceptance.md#task-verification-scope) for settlement, publication and live winner reads.

Consume 004’s live guard, selected chain, status versions and pending bit.
Remove the separate queued detail ACK and the retry that redrives graph
work on delivery failure.
Follow [queued closure](../design/notes.md#4-queued-admission-and-processing)
and [versioned publication](../design/handoff.md#statement-and-wait-budgets).

## 1. Finish a claim after interruption · VE-04, 08, 09, 13, 15, 16, 20, 25, 27, 29

In `vala-verify` replace the extracted `runner.rs` conclusion and delivery
path. Validate 003’s ordered recipe before freezing the decision. Release
compute after outstanding host work drains and keep claim capacity and
renewal through selection and settlement. A result-bearing disposition
requires the validated selected decision. Failure carries a sanitized
reason without judgment. Recheck current authority, including missing
SYSTEM, even when no compute remains. A selected terminal decision takes
precedence over elapsed deadline and exhausted attempts.

Use `runtime/completions.rs`’s `Completions::complete` and `Flusher::commit`
and the single completion path in `sql/src/queries/verifier_executions.rs`.
Enforce running ownership, expiry and selected pair in the same transaction
as status, version, pending, GroupEnd verdict comparison, PR extraction
and Operator dispatch. Keep independent cancellation and
`crates/wyrd/wyrd-auth/src/revoke.rs` transactional and available without
Scribe. Freeze the last pair. Reconcile ambiguous completion by disposition
and ownership before further work.

### Read the committed decision before publication

Extend 004’s live status reader through settlement. Replace the old
three-table join in `runtime/inputs.rs::InputResolver::result` for live
queued winners with one fixed authorized read of the selected chain.
Verify the queue result ID against the selected recipe before projecting
the verdict. Preserve current permissions, audit and [read budgets](../acceptance.md#read-and-wait-observations).
Keep S4’s [authenticated HTTP readback](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2339-L2370).
Check the committed winner during publication lag and after delivery.
A losing private success cannot appear. 006 adds the retired-row path.

### Settle once under interruption

Extend S4 with the production evaluator and counted effects. Keep
`EngineScript` for isolated fault injection only. Use 004’s selected
terminal case for the first observation.

- **Reclaim.** Hold terminal persistence. Compute is free while the
  claim renews. Interrupt before settlement and reclaim past deadline on
  the last attempt without a mutable plan. Match the original ID,
  timing, ordered judgments, outputs and evidence. No new call or timeout.
  Leave field encoding variants to 003.
- **Uncertain settlement.** Roll back, then lose a successful commit
  reply. Reconcile the same result as applied and a different one as
  stale. Keep the pair, version and pending state. Use a bound group
  verdict change to observe the original previous verdict and a single
  Operator dispatch. Unbound work produces none.
- **Competing dispositions.** Race cancellation and principal revocation
  against private success with Scribe stalled. Cancellation or revocation
  must commit immediately if it wins. No losing verdict or dispatch.
  Preserve missing SYSTEM and sanitized failures without inventing a
  verdict. Reuse 004’s pre-input cancellation case for the absent pointer.

## 2. Discover the winner after restart · VE-10, 13, 14, 20, 22, 25, 29

Implement `VerificationEngine::publish_pending` on both hosts, supervised
by `runtime/runtime.rs`’s existing worker role. Replace competing admission,
running, settlement and `outbox/scribe_outbox.rs` cancellation status
emitters. Preserve local cancellation notification. Discover tenants with
pending work independently of runnable claims through the named operator
capability. Rotate tenants and advance an indexed execution-ID cursor even
across blocked pages. Wrap to revisit skipped rows.

Read committed coordinates and version together. End the transaction
before one bounded history set read for activated entries. Use explicit
no-input identity otherwise. Use 004’s complete-stream check for the
header set. Do not fetch the full progress chain for a header. Missing
headers or an incomplete read leave affected versions pending. Vala builds
stable narrow facts with original parent, root digest, Verifier, subject,
origin, correlations and transition times. Exclude renewal and attempt
fields. Only terminal versions carry a selected pair when present. Only
the winning result carries ID, timing and verdict. Publish through the
existing outbox by tenant, execution and version. Clear in a conditional
batch only on matching custody and still-pending version. Revisit an
uncertain clear through the sweep. No lease or graph retry for delivery.

### Keep a newer version pending

In S4 hold the admission ACK for version A. Commit terminal version B,
lose B’s ACK after durable append and restart the publisher. Hold the
successful B retry before it can clear pending. From another connection
prove B is pending. Deliver the stale A acknowledgement to the real clear
path and reread. B must still be pending. Only matching B custody may
clear it. An unconditional clear would lose this work.

Compare the actual B writes before and after retry. Require identical
source identity and logical bytes, no new judgment or graph effects.
Renewal and reclaim alone must not create a new version. Use 004’s PR
case for no publication of a bare reservation and one logical activation
on retry. Give the reordered A and B facts to 006 for the caller-visible
winner check.

### Publish independently of claims

In the held-runtime setup from 004, submit via `VerificationFixture`.
Drive just the production `publish_pending` pass with the real adapters
from the test harness. Leave all other runtime workers held. Verify the
activated ID and version at the acknowledged write without a claim.
006 uses this setup and waits for visibility through the new projections
before measuring search. A flush alone cannot publish a queue row.

With settled work alone hide the first page’s headers. A following valid
page must drain and the hidden rows must resume on visibility. Apply [read probes](../acceptance.md#read-and-wait-observations)
at both sizes to the actual publisher. Separate tenant discovery from one
indexed SQL page and at most one Bifrost read in two waves. Reuse this
winner for retained inspection in 006.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
