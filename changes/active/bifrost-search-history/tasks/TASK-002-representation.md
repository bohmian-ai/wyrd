---
id: TASK-002
kind: implementation
status: in_progress
spec: SPEC-bifrost-search-history
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008]
depends_on: [TASK-001]
---

# Choose the shared encoding on measured bytes and replay work

[Approved contract](../spec.md) · [Decision rule](../design/notes.md#when-sharing-pays) · [Baseline](TASK-001-bounded-sharing.md)

Start after TASK-001 lands and its operations and controls are verified
on main. Prefixes can save repeated references but add parent traversal
and can join rows incorrectly. Compare them against the working flat
representation behind the same build and replay boundary. The storage
caller must get one selected behavior with ordinary fallback.

Both tasks touch the same private Variant history owner and fixtures.
Reuse the existing interning, frame handling, charge accounting and
controls. Keep the comparison in the owner. No second public selection
API, permanent dual write, edition, fork change or production rollout.

## Acceptance and execution record

Follow the [shared verification scope](TASK-001-bounded-sharing.md#verification-scope-for-both-tasks).
Record the [execution evidence](../../../implementation-execution.md#execution-record)
in these entries. Credit unchanged baseline evidence by reference.

1. **Prefix fidelity · REQ-002–005.** Exercise the real prefix candidate
   on the existing branches and tool loop. A row ending inside another
   row's prefix must stop at its own terminal. Check retries, changed
   JSON gaps, part splits and classes cannot merge incompatible edges.
   Reuse TASK-001's independent frame expectations, exact row checks
   and sibling exclusion. Reject invalid or cyclic
   selected parent chains without partial output. Keep iterative traversal
   within the same grant and cancellation bounds (REQ-006).
2. **One comparison · REQ-004, REQ-007.** Complete the frozen growing
   fixture comparison with whole-segment Zstd and prefixes. Use the
   same inputs, canonical packing and settings as the verified controls.
   Confirm exact replay of all four. Record the four byte counts, peak
   scratch and independent backing reconciliation. Check 136 uses, 16
   endpoints and 16 distinct payloads each compressed once per shared
   candidate. Verify 16 non-root prefix nodes and at most 15 stored
   gaps for 120 uses. These counts alone cannot prove savings.
3. **Select the result · REQ-005, REQ-007, REQ-008.** Record decoded
   bytes and references visited for both shared candidates in both cold
   modes, 16 individual selections and one combined batch. Apply the
   exact REQ-007 comparison, including the no-regression rule for a
   replay win. Record the choice and why. If neither qualifies, leave
   acceptance open. Do not loosen the control or add a timing threshold.
4. **Confirm the chosen path · REQ-001–008.** Verify the normal crate
   operations actually select sharing on the growing fixture. Check the
   selected result beats ordinary frames under TASK-001's independent
   accounting. Retain exact rows and the same tie, one-byte, capacity
   and deterministic fallback behavior. Reuse
   TASK-001 proof for unchanged paths. Where selection changes references,
   lifetimes, decoding or costs, exercise the affected existing checks on
   the chosen path. Inspect the combined diff for changes to public scope
   or activation. Count the passing evidence once on the integrated tree.

[Gateway acceptance](../../../initiatives/bifrost-search/qualification.md#gateway-storage)
remains required with trace access and custom opt-in at first production
storage integration. These component results cannot establish authorized
SQL, actual file savings, Forge behavior or latency.
