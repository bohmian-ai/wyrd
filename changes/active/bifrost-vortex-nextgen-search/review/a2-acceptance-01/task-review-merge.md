# TASK-003 A2 acceptance review — merge charge lifetime

**CONFIRMED with a precision correction.** MERGE-1 (INCORRECT acceptance assertion). Line 1159 requires a positive outstanding reservation specifically on the merge worker. This can force needless allocation or charge migration. It does not literally require an allocation. Neither the approved contract nor the task requires migration.

## Reviewed source

HEAD 14178306f3bb19357a81c69aef962904a81cab11 plus /tmp/a2-baseline.CMg7HDsY. Verified all four snapshot hashes and the declaration diff, installed controls and deferred source hashes at TASK-003 lines 133–144. The baseline untracked manifest differs only for the updated task. The only new non-review untracked files are the controls and deferred source. The tracked delta from the snapshot covers the plan and test declaration. Current tracked diff SHA-256 3e24664cbfb8cd14c5691596e527feaafa334b570f261772d0d6f9941e5f9421, task 25d2327c92f57cc4e192dbd850b88a76df7ae9b8f9c2a6ef9cee919e1f31c59f, deferred a2.rs 6f7ee13877b0b313e8532a4a01be750994f3c29597b5f483e04c498efb3f2f35.

| Authority | Source and observation | Readiness |
|---|---|---|
| Revision 3 REQ-016, REQ-017, plan A2, task 95–109 | a2.rs 174–179, 900–909, 1082–1085, 1111–1120, 1140–1158. Every left winner survives. | PASS for fixture |
| REQ-012, REQ-016, design/engine.md 192–195, task 111–127, 178–184, 261–263 | a2.rs 1159 rejects charged, in-place reduction. Lines 1137–1138 and 1160–1169 independently check cleanup. | FAIL for proof |

## Why reuse is valid

Both projections use trace [7; 16] and the same 2,100 distinct big-endian span IDs 1 through 2,100 (history/search_controls.rs 39–55, 69–100, tables/traces/projection.rs 360–361). The committed encoder preserves the two slots including the nonmatching zz (history/encode.rs 228–301, 349 onward, occurrences.rs 120, 397–398, 440). Each single user message has one matching text, left “a tN” at part 0 and right “a uN” at part 1. Exact analysis supplies length two and one occurrence of a on each side. Both use the same supplied statistics (text/exact.rs 126–138, eval.rs 555, stats.rs 76–102). Earliest part wins every tie.

A consuming merge can examine every right candidate, discard all losers and return the existing left storage intact. The two searches and merge use separate pools and held counters (search_controls.rs 167–175, text/work.rs 346–359). A Charge owns its reservation and shared counter through drop (text/work.rs 95–122, 311–316, 381–383). Moving the value preserves the original charge. No growth is necessary. The valid live tuple in worker, left, right order is (0, positive, 0). The history escape loan is separate (history/work.rs 239–256). A mandatory worker balance would reject this implementation even after full metering and cleanup.

## Exact proof to return to the acceptance author

Replace only the worker-specific positive condition with a positive combined live TextWork balance across left, right and worker above their clean baselines. Equivalently require at least one of the three held_bytes values to be positive. Preserve both positive pre-merge checks, the 2,100 left winners, zero on all three after drop and on cancellation, and separate history checks. Each grant is 64 MiB independently. No minimum worker bytes, exact capacity, or fixed ratio to pre-merge bytes follows. A positive aggregate proves some charge survives, not that every byte was admitted. Keep admission-before-growth checks for actual growth and reject any temporary charge surviving its use.

Keep candidate work independent of allocation. The full traversal considers 2,100 right candidates, one unit each. On the fresh interrupted worker injection follows unit one and cancellation must be observed within 1–1,024 completed units, including the exit interval (text/work.rs 52–56, 553–578). A reused left result still must process the right input.

Source only. No A2 entry exists. RED deferred, TDD NOT_APPLICABLE. Re-pin changed proof and independently review before installation. At candidate review run the task line 220 selector for vortex::variant::history::search_acceptance::reject_missing_evidence in history/search_acceptance.rs. Demonstrate that retained left charges with zero worker balance pass, premature release of all charges fails while live, and a leaked charge fails after drop. No production change follows from this finding.
