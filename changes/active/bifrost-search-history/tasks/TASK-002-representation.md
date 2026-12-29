---
id: TASK-002
kind: implementation
status: review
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

   - **Evidence.** `replay_decodes_only_the_selected_branches` finds six nodes for
     `A, AB, ABC, ABD, BD, AB`. Both AB rows end at the inner node that ABC and ABD
     continue from, and the expected frames are unchanged from TASK-001.
     `repeats_and_separators_survive` keeps a changed gap, a changed ending and a repeat
     apart, also with every hash forced equal. `identical_bytes_stay_apart_across_boundaries`
     finds one node per path, class and part split. The tool loop passes unchanged.
     `damaged_branches_fail_without_partial_rows` adds a missing end, an end, element and
     parent out of range, a node that is its own parent and two that follow each other. A
     parent must have a smaller id, so no cycle passes. `long_arrays_are_walked_in_a_loop`
     replays 20,001 elements and shows the walk alone stops on cancellation and on a full
     budget. `two_bindings_share_one_residual` shows a refused value leaves no node that
     no row reaches.
2. **One comparison · REQ-004, REQ-007.** Complete the frozen growing
   fixture comparison with whole-segment Zstd and prefixes. Use the
   same inputs, canonical packing and settings as the verified controls.
   Confirm exact replay of all four. Record the four byte counts, peak
   scratch and independent backing reconciliation. Check 136 uses, 16
   endpoints and 16 distinct payloads each compressed once per shared
   candidate. Verify 16 non-root prefix nodes and at most 15 stored
   gaps for 120 uses. These counts alone cannot prove savings.

   - **Evidence.** `sixteen_growing_calls_cost_less_shared` ran on the prefix code at
     `4d49ccff5` and on the flat code of `ee3d76a69`, with the same rows, frames and Zstd
     settings. The builder gets its own tracked copy of the rows. The test drops that copy
     and the builder and checks that no input buffer is alive before it counts or replays
     anything, then compares with separately held originals. For the flat run that input
     release and the visit counts of entry 3 were applied to `ee3d76a69` in the working
     tree and not committed. The bytes below did not change from the
     first measurement. TASK-001's native fixture has no JSON gaps, so the same calls also
     run as JSON text.

     | Retained or compressed bytes | Native | JSON text |
     |---|---:|---:|
     | Ordinary, 64 KiB frames | 295,756 | 295,644 |
     | Whole segment, one frame | 50,871 | 50,916 |
     | Flat references | 51,278 | 51,907 |
     | Prefixes | 50,990 | 51,011 |
     | Peak scratch, flat | 1,552,844 | 1,546,252 |
     | Peak scratch, prefixes | 1,552,396 | 1,544,780 |

     Shared rows replay together and alone. The ordinary frames replay too, and the
     whole-segment frame decodes to the canonical bytes of every row. Each message occurs
     once in the shared frames. The 136 uses end at 16 terminals over 16 nodes, and the 120
     gaps between JSON elements are stored on 15 nodes. The sum of all allocations matches
     the charge.
3. **Select the result · REQ-005, REQ-007, REQ-008.** Record decoded
   bytes and references visited for both shared candidates in both cold
   modes, 16 individual selections and one combined batch. Apply the
   exact REQ-007 comparison, including the no-regression rule for a
   replay win. Record the choice and why. If neither qualifies, leave
   acceptance open. Do not loosen the control or add a timing threshold.

   - **Evidence.** Uncompressed bytes decoded and references visited, from the same runs.
     Each replay follows its references twice, to find the frames and to rebuild the rows,
     and both passes count.

     | Cold replay | Flat | Prefixes |
     |---|---:|---:|
     | Native, 16 single reads | 1,014,891 bytes, 544 references | 1,014,891 bytes, 816 references |
     | Native, one batch | 67,296 bytes, 544 references | 67,296 bytes, 816 references |
     | JSON, 16 single reads | 1,015,180 bytes, 848 references | 1,015,180 bytes, 1,120 references |
     | JSON, one batch | 67,315 bytes, 848 references | 67,315 bytes, 1,120 references |

   - **Decision: prefixes.** They beat the 64 KiB ordinary control and retain fewer bytes
     than flat references, by 288 native and 896 as JSON text, which is the byte condition
     of REQ-007. They have no replay win. Decoded bytes are equal and each use follows one
     more reference per pass, its node. The margin over flat is 0.6% native and 1.7% as
     JSON text on this fixture. It grows with the square of the number of calls only while
     each call appends one element to an unchanged prefix, as here, and is no guarantee for
     other workloads. Rows that share no prefix pay more per use, and REQ-008 still sends
     them to ordinary storage when that is smaller. The whole-segment
     frame is slightly smaller than either candidate, but any read must decode all of it.
4. **Confirm the chosen path · REQ-001–008.** Verify the normal crate
   operations actually select sharing on the growing fixture. Check the
   selected result beats ordinary frames under TASK-001's independent
   accounting. Retain exact rows and the same tie, one-byte, capacity
   and deterministic fallback behavior. Reuse
   TASK-001 proof for unchanged paths. Where selection changes references,
   lifetimes, decoding or costs, exercise the affected existing checks on
   the chosen path. Inspect the combined diff for changes to public scope
   or activation. Count the passing evidence once on the integrated tree.

   - **Evidence.** `HistoryBuilder::build` stores the growing fixture in one shared region
     of 50,990 bytes against 295,756. `sharing_without_a_saving_is_declined` still shows a
     tie staying ordinary, one saved byte sharing, and unique or weakly repeated rows
     staying ordinary. `every_grant_conserves_rows` finds exactly the nodes of the admitted
     rows after rollover and repeats each choice. Prefix nodes replaced the flat references,
     so the crate has one shared form, no switch and no second writer. The flat code
     stays available at `ee3d76a69`. Exports, manifests, the lockfile and production
     callers did not change.

[Gateway acceptance](../../../initiatives/bifrost-search/qualification.md#gateway-storage)
remains required with trace access and custom opt-in at first production
storage integration. These component results cannot establish authorized
SQL, actual file savings, Forge behavior or latency.

### Handoff run

Tested revision `4d49ccff5` on macOS arm64. All commands passed.

- `mise run dev:test -- bifrost-storage 'test(/^vortex::variant::/)'`: 38 passed, one of
  them new. `NEXTEST_SUCCESS_OUTPUT=immediate` prints the measurements.
- `mise exec -- cargo clippy --locked -p bifrost-storage --lib --tests -- -D warnings`
- `mise run fmt:check`, `mise run check:deps`, `mise run check:tenant-isolation`,
  `mise run lint:bifrost:file-lines` and `git diff --check`

Twelve temporary faults were tried in node equality, undo, parent order, the chain walk, the
row end, the envelope loop and the cost. The first pass missed nodes left by a refused value,
and a removed cycle check hung instead of failing. Both tests were tightened, and each fault
now fails a test. The Bifrost gate and CI have not run.
