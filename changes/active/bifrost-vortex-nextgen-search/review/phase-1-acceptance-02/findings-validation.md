# Independent acceptance validation, remediation 1

Approved SPEC-bifrost-vortex-search-engine revision 3. This reviews the fitness of the acceptance tests only. [Attempt 1](../phase-1-acceptance-01/verdict.md) released none of these cases.

| Scope | Verdict | Coverage |
|---|---|---|
| TASK-001 E1 cases 1–5 | ACCEPTANCE_READY | REQ-002, 003, 005, 012, 016 |
| TASK-002 A1 cases 1–3 | ACCEPTANCE_FIX_REQUIRED | REQ-016, 018 |
| TASK-004 L1 case 1 | ACCEPTANCE_READY | REQ-003, 016, 020 |

## Source identity and review boundary

Wyrd WORKING_TREE at `b6ed5d2af6a4bffbeb230ac196076a2b34bc7547`. I verified all entries of the archived prior untracked manifest against `/tmp/search-proof-LUu4bDb8/untracked.tgz` and compared the six revised paths with that source. The prior tracked patch and untracked content manifest excluding packet review outputs reproduce the [first review](../phase-1-acceptance-01/findings-validation.md). The only tracked delta between attempts is unrelated ClickBench output. No crate or dependency changes accompanied the revised tests. The opening diff against HEAD matches `review-start.patch`. The final diff hash changed to `f1cb02f54a7db47a283de656058186c828ba59af706796d4367ac114228a2fff` solely from the concurrent ClickBench result, outside the reviewed subject. The current six files match `candidate.tar` and the individual hashes in `candidate.sha256`.

| Current input | SHA-256 |
|---|---|
| Spec | `1cccd42576bf301795ee24b326a960f0a035bc0497b4d8d24d1c688e3d680c64` |
| Binary diff | `a36da72434413fad93aa64f41422fb0ba6830b55f0c6794e14e4ed62709115a4` |
| Sorted untracked content manifest excluding packet review outputs | `afff5f7d021624ac4f58c6b8d3edc78cc199e8ab5fbb27e2e7370e093e9cdc72` |
| Six-file candidate manifest | `6b0ab5388ab855286727baf7f93d1d58cd82ec249ae9c6328468fe4f3c03408a` |
| E1 source | `66e78992e0960d4ef7c834b81d4033dbf9efbb03c151218192130edc1d9b6625` |
| A1 source | `2df516ec973ca8f53d5ae0e5ff2e4748055d65a602d769a0053aa7421d60ed41` |
| L1 source | `0685aa4906cffa81af3aa4963cc6125be3dfb885698555b9648da180e71aaca4` |

I applied the root and benchmark instructions, executable acceptance, integrity and TDD rules, named-test and maintainer guidance and Bifrost's Variant, admission and resource invariants. The prior behavior and invariant reviews remain applicable to unchanged fixtures and owners. No new service, tenant, persistent state, scheduler, SDK or integrated worker boundary needs specialist review. A2, L1 case 2, integrated execution and performance remain outside this decision.

## E1 closure

The log projector in `vala-bifrost-redux/src/tables/logs/projection.rs` at 120, 391 and 501 supplies the string body. The custom column sits beside a decoy. Both paths must expose actual matching evidence to future A2 and L1 callers. Locations below refer to [e1.rs](../../tasks/acceptance/e1.rs).

- **FIND-001-1 closed.** Lines 181–239 build once for seed, drop that binding, then request a new token and prefix. The full and eight-term paths check every row, position and source range through t2050. Multiple expansion batches, actual posting and position reads, zero row analysis and body decodes exclude a truncated or scan-only answer. A competing reservation fills the remaining grant before typed refusal and successful reuse.
- **FIND-001-2 closed.** Lines 262–384 check each evaluator both with and without scoring. The independent values follow REQ-005, including ln(1.6) versus ln(4), zero on a negation-only match and absent scores for nulls and misses. Varying length and frequency changes the BM25 denominator. Swapping the explicit term on the tied row distinguishes byte-order selection and double counting. Each filter has its own zero scoring check.
- **FIND-001-3 closed.** Lines 387–578 inject cancellation and deadline expiry during work, including construction and exact analysis of a 140,000-byte token. They account for intervals through exit in all four dimensions. Equal-width scans and equal-frequency intersections change the number of hits and compare actual chunks, polls and synchronizations. Lines 596–652 independently observe diagnostic primitives with positive controls and require no disabled updates, locks or clock reads.
- **FIND-001-4 closed.** Lines 19–60, 123–138, 187–239 and 424–526 separate operation samples, require real admissions and growth, check an uncharged growth control and enforce a zero grant despite the one-byte floor in `resources/oracle_lease.rs` at 1299–1309. Corruption, interruption and a refused output reservation restore live balances. Successful reuse and final drops check release.
- **FIND-001-5 closed.** Lines 581–652 reject an unchanged-length interior duplicate and verify every ordinal at both sizes while decoding. The existing synchronous thread allocator in `oracle/fused/test_support.rs` at 629–650 and 697–700 counts allocations, zeroed allocations and reallocations. The positive control precedes the zero-allocation window.

## A1 closure

The span projector in `tables/traces/projection.rs` at 97, 357–390 and 545 retains attributes in Variant. The logical comparator uses `wyrd-queue/src/variant.rs` at 490 and compares the remaining Arrow columns directly. A2 depends on the occurrence stream independently of full reconstruction. Locations below refer to [a1.rs](../../tasks/acceptance/a1.rs).

- **FIND-002-1 closed.** Lines 19–246 compare the full multiset of row, field, optional role, kind, message, part and decoded text. The same row carries input and output. Multiple parts, missing roles, native and escaped values, repeated B, collision handling and scalar and nested tool responses distinguish omissions, duplicate ordinary tool text and fixed coordinates.
- **FIND-002-2 REVISED, open · EVIDENCE_GAP · REQ-016/018, case 3.** Lines 260–338 and 372–435 establish separate fit, one attributed retry in an empty region, reachable local chains, preserved AB, staging before final refusal, no partial references and full fallback occurrence and reconstruction parity. One admission gap remains, [independently confirmed](fallback-validation.md). On the oversized 2,048-part canonical JSON fallback, lines 280–287 clear occurrence observations after checking only the final balance. Temporary uncharged scratch could be released before exit and every tuple could be correct. The later decode check cannot see that growth. Apply the existing `accounting(&read, 32 << 20, false)` immediately after `check_labels` before reset. Include occurrence scratch in the task's capacity probe contract. Demonstrate failure on an uncharged temporary growth during that traversal once executable. Preserve allocation-free readers and the separate decode assertions. This is the sole remaining gap shared with FIND-002-3.
- **FIND-002-3 closed for encoding and required decode.** Lines 249–258 and 372–474 check peak, ordering, uncharged growth sensitivity and live fallback release. A competing claim leaves one byte below a measured successful read. Typed refusal restores the occupied balance. Corruption and subsequent successful decode use the same reader and return to zero.
- **FIND-002-4 closed.** Lines 340–369 compare the complete projected 8,192-part history with interruption after one real part. The test requires positive work strictly below completion, typed cancellation and zero retained bytes. No additional polling bound is imposed.

## Execution and history

**FIND-004-1 closed.** In [test_query_map.py](../../../../../benchmarks/searchbench/test_query_map.py) lines 143–158 the recursive checker requires actual integers for numeric values in predicates, severity, windows and limits before equality. Lines 248 onward show that Q13 false and the rounded Q73 endpoints would compare equal and that both fail this check. The prior mapping expectations are unchanged. I rechecked the pinned upstream SQL hash and reran the exact three-node pytest selection in [TASK-004](../../tasks/TASK-004-l1.md). Both controls passed. The artifact assertion failed at line 237 because queries.json is absent. This is valid pre-implementation RED. Complete row comparison and duplicate-ID, Q24 and Q73 artifact mutations remain due. SDK Ruff lint and format checks passed.

Both deferred Rust sources passed Rustfmt checking. I matched all five and three test names to the exact nextest selections and proposed destinations under `vortex/text/acceptance.rs` and `vortex/variant/history/acceptance.rs`. Neither module exists. RED remains deferred and TDD is `NOT_APPLICABLE` for those eight cases. No Rust runtime or compilation claim follows. Require unchanged installation verified by byte comparison, actual selection counts, source checks of probe producers and demonstrated failure controls at first execution and candidate review. No benchmark was run.

