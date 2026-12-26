# TASK-005 independent validation · first acceptance

**ACCEPTANCE_FIX_REQUIRED** for cases 1 and 2 under approved revision 4. The storage and error decisions are settled. Both cases leave proof gaps. No implementation defect is asserted.

I verified searc WORKING_TREE at `d1799b41a48a895090f9a4d02b1d1b2d3a762a75`, binary diff SHA-256 `25eb9eab92c862113b0b5738face31eab26e422c35634c387ec4942f306c82f7`, sorted untracked manifest SHA-256 `d80c06cde0ec0ed02ac3294967af509e25e730eba0683c42f29d3589f0dd1df1` excluding this round, and TASK-005 SHA-256 `b50c168288d9a2810ef6e59b3096aabc9154d2564752bbaca8305aa89ace62cd`. The tracked diff and untracked tasks contain packet Markdown only.

## Independent reconstruction and scope

I traced the proposed path before relying on the discovery conclusions or A1 assertions. Paths below start at `crates/vala/vala-bifrost-redux/src` for tables and `vortex/variant/history` there for codec files. The governing references are spec.md REQ-012/016/018/022, design/notes.md:327–348, plan.md:36–73 and 178–190, Bifrost design “Variant shredding”, AGENTS, maintainer style, TESTING “Named tests” and the workflow rules on readiness, executable acceptance and integrity.

Case 1 starts with canonical Variant attributes from tables/traces/projection.rs:97 and tables/traces/spans.rs:84. The trace owner selects paths for logical input and output. The codec must carry the selected envelope and dictionary meaning across a real byte boundary. Today encode.rs:349–420 retains column handles and can retain the full source attribute buffers. Recovery at decode.rs:84–155 must instead receive the unrelated columns separately and reconstruct selected values from independent ranges. Dropping the source, checking independent typed and JSON originals, opaque content, tool classification, residuals, branch edges and retry positions covers those decisions. The remaining observations are FIND-005-1 and FIND-005-2.

Case 2 follows encode.rs:301–420 through sealing, a single empty-region retry after nonempty overflow, and canonical fallback on exhausted admission or refused finalization. The case and component lane cover peak work including finalization, independent regions, rollback, cancellation, required output refusal, corruption and positive controls. FIND-005-2 and FIND-005-3 cover the remaining reader observations.

The primary and domain reports cover the local ownership, persistent representation, caller grants and restricted field boundaries. No shared process lifecycle, production registration, cross-tier API or service recovery changes enter this slice. TASK-006:53 and 108–123 consumes reopened histories for lookup and postings. TASK-008:19–40 owns embedding and rollout. TASK-011:24–33 and 51–64 owns real writers, readers and rewrites. Independent expertise is sufficient for this scope.

The default A1 cases in acceptance.rs:19–75, 100–247 and 305–475 remain preservation evidence. TASK-002:19–30 records the historical report limitation. plan.md:23–34 reports earlier in-memory runs only. No independent byte entry point, test delta or candidate exists. TDD is NOT_APPLICABLE for both new paths. I did not run predecessor suites or benchmarks. Candidate execution remains due under the component lane.

## FIND-005-1 · EVIDENCE_GAP · case 1 · REQ-016 and REQ-018

**B1 CONFIRMED. D1 CONFIRMED.** TASK-005:49–63 checks prefix topology and residual bytes. In one region with A, AB, ABC, ABD, BD, AB and ABB, a serializer could copy B into the separate BD and ABB nodes. Parent edges, occurrences and decoded values would remain correct. The four-part check and forced comparisons in acceptance.rs:136–165 observe the local store built by encode.rs:240–257 and region.rs:470, before independent serialization. Fixed analyzer work in 006 cannot establish one stored copy per identical part as required by spec.md:657–662.

Extend the collision fixture to inspect actual sealed payload ranges and references. For identical-by-construction repetitions require four distinct stored parts, distinct colliding values preserved and every B position resolving to one B payload while retaining each occurrence.

## FIND-005-2 · EVIDENCE_GAP · cases 1 and 2 · REQ-018 and REQ-022

**B2 CONFIRMED. D2 CONFIRMED.** TASK-005:31–35, 50–58 and 65–68 allow isolated spellings and default-only fallback. A reader taking the first recognized key could expose an unselected value. A fallback reader using default keys could lose the selected text. Both could preserve raw attributes. plan.rs:184–213 currently fixes the selection, occurrences.rs:143 reselects canonical values, and :391 and :428 label the two paths separately. search.rs:36–43 and :118 filters on field identity. Spec.md:657–671 and 831–862 require retained selection, logical membership and exact eligible text.

Use distinguishable values at both candidate paths, bind each in turn and reopen earlier bytes with their own binding after the switch. Include a missing selected key with the other present. Exercise admitted and forced canonical reads. Preserve original spellings and restrictions and compare the full occurrence multiset against independent labels as in acceptance.rs:100–131, including row, logical input/output, role, kind, ordinals and decoded text. Exclude unselected occurrences. This needs no publication or ranking.

## FIND-005-3 · EVIDENCE_GAP · case 2 · REQ-012 and REQ-018

**D3 CONFIRMED.** TASK-005:39–43 and 61–70 permit exercising required output exhaustion during writing alone. work.rs:37–51 separates retained output from required working bytes. decode.rs:84–112 charges reconstruction to working bytes. A reader with uncharged growth or silent missing rows on refusal could pass ample-budget reopens. Eventual release alone also permits returning a charge while its output remains live. Spec.md:369–385 and 672–683 require admission before growth and required read failures. acceptance.rs:435–473 exercises this only on a local store.

Keep valid nonempty sealed bytes live with sufficient retained output. Independently deny required read work before growth, check an actual refusal, HistoryError::Resource, no partial result and release of temporary charges. Recover those same bytes with sufficient work. Observe a positive retained charge through the live owner's lifetime and return to baseline on drop. Preserve the separate required write check.
