# TASK-003 invariant review · acceptance only

Proposed **ACCEPTANCE_FIX_REQUIRED** for scenarios 2 and 4. No production verdict. Wyrd WORKING_TREE HEAD f7aedde3cfc531952a18438f234c5457324bf602. Verified binary diff SHA-256 58face3aa1707917e78fa3f576ab17055673c1c30e8a548343b0fad01d37ae39 and TASK-001 dirty base ea51e2a6d05e5de93364cc23cdfe08649bb097e71fe73227ba51ee6d23e24ea9 and test delta e9d9f366f516b20264bfa719dfc8640a68c273f152759644b61450a5a58615fa. The pre-existing hosted changes belong to the base. The untracked change packet supplies scenarios, no additional executable probes. Authority is approved SPEC-policy-citations-benchmark r2 R5–7 and A3–4, TASK-003, design/notes.md server proof and architecture/wyrd-design.md 2413–2442. Primary owns selector execution. Source inspection here, no independent run or claim of GREEN. The packet reports declaration RED before the new passage flow.

| Scope | Producer, consumer and assertion | Proof |
|---|---|---|
| 2 · A3 direct page | Python integration/test_verifier_building_blocks.py 2129–2161 uses a fresh PDF marker, conftest.py 539–574 selects the actual tool ID with null quote. Checks two turns, page 2, displayed quote and retained equality. Existing 2270–2325 checks known original sentence via explicit read and nested defaults. | UNRESOLVED for execution, insufficient for remaining cases below |
| 2 · R5–6, A3 | Hosted tools.rs 264–267, 547–555, 853–891 → Vala blocks/tools.rs 464–516 → agent.rs 587–614, 827–855, 946–1019 → engine.rs 1891, 2081 | FAIL INV1 |
| 4 · R7, A4 custody | Hosted workspace.rs 1510–1544 and tools.rs 853–891, workspace/tests.rs 2078–2130, tools/pg_tests.rs 912 onward | FAIL INV2 |
| 4 · R7, A4 waits | Hosted evidence.rs 1229–1275, agent.rs 870 onward, engine.rs 2081 | FAIL INV3 |

## INV1 · EVIDENCE_GAP · selection across attempts and settlement

The direct happy path above would pass if only search populated passage text and settlement accepted any quote present anywhere on the page. The assertion compares two outputs of the same path and a marker, so a clipped short sentence containing that marker would also pass. The default explicit read control checks a different result. The script currently chooses full text or null. Vala tools.rs 1793–1843 distinguishes fresh collections. Python 1930–1960 and 2471–2480 replay old IDs under existing behavior. None drives a passage check across tenant or retry, or tests agreement of the two resolution sites. Correction skips PR references at agent.rs 985–990 and settlement separately receives retained extraction. A wrong-attempt selection or lost final validation could escape.

Use the known original sentence in the new assertion. Exercise delivered CSV and Unicode windows/continuation, nested calls and workspace-free exact opening through real issuance. Pair valid narrowing with repeated, projected, oversized null and unseen same-source text. Include stale views, foreign tenant and fresh retry attempts with a valid local control. Inspect correction index, no IDs/content, bounded repair and exhaustion without accepted data or abstention, and retained canonical output. Compare valid and mismatched retained PR extraction at final settlement without an earlier PR repair. Preserve operational failures as controls. Existing default fixtures can supply inputs.

## INV2 · EVIDENCE_GAP · charged lifetime and output expansion

The workspace test 2078–2130 asserts zero immediately after dropping workspace with the same reference collection still alive and reused. This measures the existing workspace charge. It cannot detect premature release of retained passage bytes. The open test measures returned IDs. Neither tests a selection clone surviving cancellation, nor over-limit repeated selection. An implementation charging only locator metadata, retaining early IDs from a refused multi-unit reply, or cloning all quotes before checking output capacity could pass. That permits uncharged evidence or excess allocation.

Add passage-mode ledger observations at these owners including workspace-free issuance. Check reservation before publication/copy with measured successful delivery, failed emission including later refusal, cancellation with a surviving reader, last drop and fresh retry. Confirm rejected IDs cannot resolve, shared allocations are charged once and baseline returns. Select one real valid ID enough times to exceed the output limit, observe copy/admission order at the consumer and include a fitting control. An eventual error alone cannot prove ordering.

## INV3 · EVIDENCE_GAP · incremental work

The Python request count observes model turns only. The explicit control also reads a second tool result. Neither counts grouped validation work. Hosted evidence.rs 1229–1275 groups located sources within one validation, so a separate fetch at automatic resolution before validation would pass both tests. Existing cold index controls do not compare equivalent selections through settlement.

Pair identical automatic and explicit selections on warm, cold and oversized sources through final validation. Require successful identical canonical results, complete observations of public HTTP, SQL/Bifrost, fetches, builds/extractions, waits and sequential waves including correction review and settlement. Demonstrate a positive cold lookup and reject missing samples. Inspect lock and blocking boundaries on those exercised paths. No paired resident benchmark is required here. TASK-004 owns it.
