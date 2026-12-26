# TASK-007 independent acceptance validation

**ACCEPTANCE_FIX_REQUIRED** for the combined proposal. All retained items concern missing observations in proposed scenarios. Revision 4 settles the behavior. No runtime defect or test-first violation is asserted.

Verified searc WORKING_TREE at `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`, binary HEAD diff SHA-256 `fa373e89138eca34caf498464606373e6bb6cd162cf695cab4e3e1e0b5d3be0c`, untracked manifest `67fd8352741b36d0046c8883cfca998b7bb8d980a55a06392a4efa9394729161` excluding this review directory and TASK-007 `61f713aae1cd80c56bad56c24260744b9ec2ec82d5d037e08cb84c4a2a8d0070`. Spec, notes and engine match plan pins. The overlay changes guidance and planning only. Rust paths start under `crates/vala/vala-bifrost-redux/src/vortex/`.

## Coverage decision

I reconstructed the four paths before consulting discovery. Under changes/spec-driven-development.md lines 359–378 and 511–539 each combined operation is new, TDD `NOT_APPLICABLE`. Existing text/acceptance.rs lines 98–390, 429 onward and variant/history/search_acceptance.rs lines 322–669, 832 onward exercise supplied scoring, parity, limits, distinct evaluation, candidate ownership, filters and literal matching. They remain preservation checks alongside detached parity. No baseline test delta, execution, benchmarks or candidate evidence. An executable result change would reopen baseline acceptance.

| Case | Source and adequacy | Decision |
|---|---|---|
| 1 | Bound log and custom columns through text/mod.rs lines 162–226 and text/column.rs value to Tokenizer, computed FieldStats and both E1 readers for 009. Split/reversed totals, repeated tf and service exclusion versus removal separate document and winner semantics. | FAIL · FIND-007-1, 2, 5 |
| 2 | Canonical occurrences and explicit sensitive callbacks feed one exact decoded set across regions before A2 eligibility for 012. Collision, resize, repeated forms, independent populations and provenance switches expose local or hash-only identity. | FAIL · FIND-007-2, 4, 5 |
| 3 | text/answer.rs lines 129–166 and borrowed records feed distinct field prefixes, interleaving, rounds and replay for 012. K+1 distinct predecessors in one field suffice even after cross-field collapse. Exhaustive order, hidden secondary matches, late failure and one extra identity test completeness. | FAIL · FIND-007-3, 6 |
| 4 | variant/history/search.rs lines 363–383, 620–642 and 1488–1499 supply winner iteration, merge, first range and comparison. Selected exact replay via text/mod.rs lines 112–128 and 194 recovers positive evidence for 012. Whole/split, distant terms, scalar reference and 23/22 bytes distinguish provenance, visibility and logical size. Seed near-limit input after the resetting entry check. | FAIL · shared reducer FIND-007-3, 6 and output FIND-007-5 |

Behavior covers the owner-local code and test rules, invariant covers shared work and lifetimes, and domain covers sensitive eligibility. No further specialist boundary appears. Pure in-memory operations leave authority, transport, actual encoding, terminal recovery and durable editions outside this task per REQ-016, TASK-009 lines 19 and 60 onward and TASK-012 lines 26–50. No cross-tier change, new service failure path or substantial new architecture requires additional review. Both repository gates and A-before-B integration remain production prerequisites.

## Validated findings

### FIND-007-1 · B1 CONFIRMED · EVIDENCE_GAP

REQ-005, 016 and TASK-007 lines 111–119, 145–152, 224–232. All nonempty ordinary inputs differ and the single token reaches text/eval.rs line 993. Applying agent deduplication to identical ordinary rows or losing expansion keys at finish could pass while changing 009 rarity or failing lookup at line 798. Distinct identities in case 3 do not establish counts. text/acceptance.rs lines 357–388 supplies frequencies directly.

Use one split and whole prefix query on both ordinary bindings. Put identical `aa ab` rows across partitions with `aa x` and `zz zz`. Require four documents, eight tokens and df 3 and 2 for aa and ab. Exact and indexed prefix a must agree on original evidence, ln(2) for both duplicates from ab, ln(5/3.5) for aa alone and no match for zz.

### FIND-007-2 · B2 REVISED · EVIDENCE_GAP

REQ-005, 006, 016 and TASK-007 lines 98–109, 288–292. Peeking at a statistics contribution before choosing filter can start unnecessary work despite zero construction, allocation and scoring. Direct unscored BatchText and Mode::Filter receive no statistics iterator. The term probe at text/stats.rs lines 76–79 cannot see a pull.

Count actual statistics partition visits independently from evaluation on the shared dispatch and any separate agent dispatch. Require zero for filter, each supplied partition once per field for rank, with matching filter truth. A statistics-only fault can also discriminate if available. Requiring a separate error stream would overprescribe the input shape. Failures in required evaluation inputs must still propagate.

### FIND-007-3 · B3 CONFIRMED · EVIDENCE_GAP

REQ-007, 012, 016 and TASK-007 lines 157–163, 251–278, 301–307. Answer truth rows and Candidates::iter feed a single row allowance. Generic exhaustion and aggregate visits cannot distinguish charging after identity collapse, resetting per group or charging again on replay. These permit excess execution or reject a complete selection.

Place M true candidates across sources with each source below M−1, M greater than K and the distinct count, and a final duplicate after fill. Require M consumed and complete success including replay at M. At M−1 require Resource at final ingestion with ample other grants, release and no partial groups. One shared control suffices across cases 3–4.

### FIND-007-4 · D1 CONFIRMED · EVIDENCE_GAP

REQ-016 lines 582–587, REQ-017 lines 604–614, 628–634, 649–652 and TASK-007 lines 121–137, 233–249. variant/history/occurrences.rs lines 400–409 carries enclosing field and kind separately. search.rs lines 190–211, 574–591 can suppress a nested response after field-only counting. The existing nested controls at search_acceptance.rs lines 359–394 check winners. The separate sensitive callback at search.rs lines 895–951 cannot establish nested exclusion. Equal red fox in both kinds masks premature kind filtering, while unique restricted text could alter visible rarity.

Keep the provenance switch. Add a unique nested green owl beside admitted text in the same history. With text-only supplied scope require counts, scores and evidence identical to removal. With both kinds explicitly supplied for that field and a text-only winner restriction require one additional document, two tokens, unchanged red df and the independently adjusted red score without tool evidence. Oracle still determines scope.

### FIND-007-5 · INV-1 CONFIRMED · EVIDENCE_GAP

REQ-006, 012, 016, architecture/bifrost-design.md lines 1597–1614 and TASK-007 lines 64–89, 275–300. variant/history/work.rs lines 47–89, 278–295, 367–371 owns private working memory and lends escapes. text/work.rs lines 482–533 accepts its own pool and ceiling. Equal independent ceilings can exceed the caller grant while both owners return to baseline. Table-only refusal and a logical byte failure with ample memory also miss early release of finalized counts or output storage.

Exercise the production grant binding with prior retained statistics and overlapping escaped history scratch. Each fits alone. Together they must fail before unfunded growth with the owning typed resource error and release to caller baseline. Require success with sufficient room. Observe pool charges for live finalized FieldStats and selected storage through last use and drop, preserving caller input charges. Leave the sharing mechanism open.

### FIND-007-6 · INV-2 CONFIRMED · EVIDENCE_GAP

REQ-012, 016 and TASK-007 lines 70–80, 158–163, 301–314. text/work.rs lines 737–815 relies on callers to respect room before advancing. A duplicate-heavy fold that polls only on insert or exit, replay skipping checks, or an entire keyless comparison before charging can all eventually report cancellation. Neither stats collisions nor isolated excerpt extraction reaches that comparator.

Measure actual intervals through exit in ingestion and replay with over 1,024 visits including duplicates, and inside a keyless tie exceeding 64 KiB of common prefix. Count both compared inputs. Arm after successful work and require interruption by the first applicable limit, no subsequent gathering, release and no partial result. Keep replay work separate from the row debit. Apply TASK-007 lines 326–332 to all retained refusal and interruption controls.

No additional blocker arose during validation.
