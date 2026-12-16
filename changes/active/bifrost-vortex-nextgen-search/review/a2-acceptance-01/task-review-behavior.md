# TASK-003 A2 behavior review · acceptance mode

**ACCEPTANCE_FIX_REQUIRED** pending independent validation. The behavioral handoff is implementable. The proposed proof would reject correct fallback behavior and permit material mistakes. No production assessment or authorization to implement.

## Subject and scope

One Wyrd root at HEAD `14178306f3bb19357a81c69aef962904a81cab11`. Verified all four starting SHA-256 values in TASK-003 lines 132–137 against `/tmp/a2-baseline.CMg7HDsY`. Compared the saved tracked diff to the current HEAD diff outside plan and history/mod.rs, inspected both deltas and compared the saved plan and task. All prior untracked hashes match except the revised task. Only the two Rust test files were added. The prior unrelated dirty files remain unchanged. No nested rules in the touched trees. No gated writer, registration, dependency, wait, scheduler, public surface or production delta. No benchmark.

Rechecked SHA-256 values, excluding review outputs from the untracked manifest.

| Input | SHA-256 |
|---|---|
| git diff HEAD | 3e24664cbfb8cd14c5691596e527feaafa334b570f261772d0d6f9941e5f9421 |
| git ls-files --others --exclude-standard, excluding /review/, piped through xargs sha256sum | 435684e933d57292024ac7cd25d0682205ea1c17acebdc1ed7259616b50fdecb |
| approved spec revision 3 | 387dcd445d02250be4043f1b1bfc93b748636cfec4aae293221ba39ddfeb9c10 |
| plan | 0ca7f1fb64b3373101b8baf6d2218269483d366d12a3a1dcc69bac610d3925f7 |
| TASK-003-a2.md | 25d2327c92f57cc4e192dbd850b88a76df7ae9b8f9c2a6ef9cee919e1f31c59f |
| history/mod.rs diff | 39b6253ae8f5078499b52ba00ebbdff258e08df1735029b032c5fa74014be284 |
| history/search_controls.rs | 62c688956d6319afcfffdacda40cdaed0d56b71d8b7cbb4fbbc53e0357011ea6 |
| tasks/acceptance/a2.rs | 6f7ee13877b0b313e8532a4a01be750994f3c29597b5f483e04c498efb3f2f35 |

## Handoff reconstructed before assessing tests

Applied AGENTS, changes/spec-driven-development.md implementation readiness and executable acceptance, maintainer style, TESTING.md and the Bifrost redesign boundary. Plan phase 1, design/notes.md early ownership and design/engine.md field statistics agree with REQ-016. A3 owns authorization, distributed statistics, limits and integrated discovery. A2 operates on one authorized batch and field.

1. Trace projection stores fixed binary IDs (tables/traces/spans.rs 71–72) and Variant attributes. HistoryRegion::encode retains schema and ordered non-attribute handles (history/mod.rs 114–177). Resolve by name with the omitted column accounted for, use original occurrence row, require valid widths and values. Reconstructing a second batch is unnecessary.
2. HistoryRegion::occurrences (occurrences.rs 120–166, 272–464) prepares canonical rows eagerly, walks committed nodes lazily and yields fallible items. Keep field, recorded role, kind, message and part per eligible occurrence. Preserve nested order. Intern exact decoded bytes only after selection. A normalized key cannot stand in for original evidence. Loan lifetime follows HistoryWork, including escaped text.
3. Extend TextColumn at its owner and share BatchText::bind profile, entry check and Query compilation (text/mod.rs 75–86). One borrowed distinct slice goes through exact.rs 99–143. Body decodes and analyzed rows count non-null inputs there. Evaluator::row sorts positive evidence, records scored candidates only for true ranked rows and sums contributions (eval.rs 170–230). FieldStats::score validates matched frequencies (stats.rs 76 onward). Answer truth, first range and optional score remain independent, including true with an empty sum. Literal uses decoded bytes directly.
4. Select maximum unrounded score then earliest coordinates per field and binary trace/span pair. Preserve owned winning evidence through work reuse. Apply that comparison to same-request partial winners, keeping all spans. Caller supplies separate bounded grants and one token. Propagate errors from setup, items and evaluation. No alternate population, public API or persistence decision is needed. Separate invariant review owns detailed grant, cancellation, lifecycle and merge assessment.

## Proof matrix

PASS here means fit for deferred execution or verified existing controls. Paths below use A for tasks/acceptance/a2.rs and C for history/search_controls.rs.

| Scope | Evidence and discriminating observation | Result |
|---|---|---|
| 016 boundary, handoff | Real OTLP projection checked for row count and rejects, C 68–105, A1 encoding C 143–160, cfg(test) only. C 255–305 confirms opposite message order and stable nested order. | PASS |
| 1 · 016/017/018 membership and provenance | A 181–215, 259–472 compare complete winners, input/output, missing roles, explicit nested results including a user role, phrase and conjunction isolation. Pair identity and per-occurrence selection gaps B2/B3. | FAIL |
| 1 · distinct evaluation | A 217–256, 475–527 compare a separate real reader census with fresh exact counters, 61/241 occurrences, 7/7 evaluations then 8/9 and 2/3 hits. C 307–382 verifies positive and silent probes. Per-occurrence analysis or normalized-key dedup fails. | PASS |
| 1 · literal and escaped retention | A 273–285, 322–334, 530–582, 831–851. B1/B4. | FAIL |
| 2 · 005/016/017 scoring | A 609–898, C 384 onward. Fixed parts and swapped supplied df distinguish local scores. Independent log values, reversed splits, equal scores, stronger excluded role, byte-distinct equal keys, separate output population, negative-only witness within mixed OR and nested ties. A 126–137 rejects missing scores and NaN. Repetition within one span remains untested, B3. | FAIL |
| 3 · 005/016/017 filter and missing statistics | A 915–963 uses a population whose ranked winners coincide with earliest hits, positive ranked count, zero filter scores and matched missing frequency, invalid empty literal and retry. C 307–382 verifies the producer. | PASS |
| 3 · 016/018 failure propagation | A 1058–1076 covers canonical setup cancellation and 1166–1213 covers malformed span IDs. No lazy item failure reaches search, B5. | FAIL |
| 3 · refusal, interruptions and merge | A 964–1165 measures direct and combined peaks, refuses lesser grants, retries and injects candidate cancellation. TextWork::advance fires through the supplied token (work.rs 553–590, 684–703). Merge interruption uses the same token as the later retry, which remains cancelled. See separate invariant review for disposition and coverage. | UNRESOLVED |

## Proposed findings

**B1 · INCORRECT acceptance fixture · case 1, REQ-018.** A 532 contains actual bytes C3 A9 for é in the raw JSON, with no escape anywhere. tables/signal.rs 332,497 passes the string through. history/json.rs 80–93 marks only backslash escapes. occurrences.rs 245–260 returns Loc::Input without growing the loan. Once the iterator drops, a correct fallback search leaves zero read bytes, contradicting A 565–569. Use a literal JSON escape such as `\u00e9` in the raw string, confirm the actual loan as in history/tests.rs 783 onward and retain the decoded 3..9 assertion across reuse and drop. A 563–564 also accepts zero literal hits via all on an empty iterator. Compare the ten full literal winners with range 0..2.

**B2 · EVIDENCE_GAP · cases 1–2, REQ-017.** C 38–55 assigns one trace throughout. A 44–76 asserts a constant trace and orders by span alone. A reducer keyed solely by span ID can return the first trace and silently erase another trace's matching span, including across partial inputs. Use two projected traces sharing an eight-byte span ID, distinct evidence, and compare both binary pairs and winners in one batch and across a merge. Carry trace through the comparator. A span-only reduction must lose a required row.

**B3 · EVIDENCE_GAP · cases 1–2, REQ-005/016/017/018.** A 181–215, 502–525 and 653–680 repeat bytes across spans with the same role and kind. A 685–715 uses different strings for the competing roles. A map retaining one role/kind per text slot can leak or suppress membership. Summing repeated copies of the same text within one span also passes. Put identical decoded bytes in ordinary and tool parts under different recorded roles and repeat an eligible ordinary part in that span. Check the restricted winners and absence for a mismatched role/kind pair in both forms, one evaluation for the shared bytes, and the original single-part score and earliest provenance despite repetition.

**B4 · EVIDENCE_GAP · case 1, TASK-003 literal mode and REQ-017.** Every positive literal is a whole word occurring once within the winning text. Empty input is the only invalid literal control. A case-insensitive substring scan, whole-word scan or last substring search can satisfy the zero-analysis check and current results. Use a mixed-case decoy followed by two exact embedded matches in one decoded part, assert the first exact byte range, and check a case-only miss with no analysis or score.

**B5 · EVIDENCE_GAP · case 3, REQ-018 corruption and TASK-003 lines 76–77,125–128.** A 1058–1076 interrupts before canonical preparation completes. A 1166 onward damages IDs alone. An adapter that propagates setup errors then flattens Result items can return a successful prefix after a damaged committed endpoint. history/tests.rs 732–755 establishes A1's own error only. Damage a later committed row via damage_endpoints_for_test after a known matching row, establish the reader yields success then Corrupt, require CandidateError::History(HistoryError::Corrupt) through search, check release and retry an intact region.

## Verification and deferral

Ran TASK-003's exact installed selector under mise, nextest 25adceb1-4d77-4a68-b84c-c4cc2b162b97, all three passed. Plan component selector passed 57/57. Exact A1 escaped fallback and damaged endpoint controls passed 2/2 in 0aa41d56-618a-4360-a2b9-00ceaed8af2e. These establish producer behavior only.

No search module exists. TDD NOT_APPLICABLE under the new-entry exception. No behavioral RED or A2 runtime result claimed. Return corrections to acceptance author, repin and independently review. At candidate review install the approved source as history/search_acceptance.rs under cfg(test), verify hashes, require all five equality-selected journeys in TASK-003 lines 217–225 and demonstrate the shortcut controls. Confirm actual single A1 consumption and shared E1 binding in source. A separate reader census and row counters alone cannot establish exactly one binding. Repeat the component selection. No review of integration or candidate implementation performed.
