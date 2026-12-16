# TASK-003 invariant review · acceptance mode

**ACCEPTANCE_FIX_REQUIRED** for the deferred proof. The task settles local ownership, typed failure, accounting and result lifetime sufficiently for implementation. The findings below concern the tests only. No production A2 entry exists. RED remains deferred and no production behavior is inferred from the stand-in.

## Subject and execution

Wyrd HEAD 14178306f3bb19357a81c69aef962904a81cab11. Verified the four starting hashes in TASK-003 against /tmp/a2-baseline.CMg7HDsY, including the initial task and plan. Compared the tracked patch with git diff HEAD and checked the untracked list against actual files. Only plan status, task handoff, test declaration and two test sources changed. No production delta. SHA-256 values follow.

| Input | SHA-256 |
|---|---|
| Revision 3 spec | 387dcd445d02250be4043f1b1bfc93b748636cfec4aae293221ba39ddfeb9c10 |
| Task | 25d2327c92f57cc4e192dbd850b88a76df7ae9b8f9c2a6ef9cee919e1f31c59f |
| Plan | 0ca7f1fb64b3373101b8baf6d2218269483d366d12a3a1dcc69bac610d3925f7 |
| git diff HEAD | 3e24664cbfb8cd14c5691596e527feaafa334b570f261772d0d6f9941e5f9421 |
| git ls-files --others --exclude-standard excluding /review/, piped through xargs sha256sum then sha256sum | 435684e933d57292024ac7cd25d0682205ea1c17acebdc1ed7259616b50fdecb |
| history/mod.rs diff | 39b6253ae8f5078499b52ba00ebbdff258e08df1735029b032c5fa74014be284 |
| history/search_controls.rs | 62c688956d6319afcfffdacda40cdaed0d56b71d8b7cbb4fbbc53e0357011ea6 |
| tasks/acceptance/a2.rs | 6f7ee13877b0b313e8532a4a01be750994f3c29597b5f483e04c498efb3f2f35 |

Ran `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/vortex::(text|variant::history)::/)'` with 57/57 passing. Exact selection b180cd94-f727-44c1-b167-b5bcd8809af8 passed all three installed controls and history tests for escaped fallback lifetime, damaged endpoints and damaged text range. No benchmarks. Under REQ-016 and design/notes.md early ownership, this is batch composition only. The task's five exact search_acceptance selectors match the proposed history/search_acceptance.rs destination. Re-pin corrected proof and independently review it before implementation. At candidate review require all five and actual bypass controls, including the corrected failure branches.

## Invariant matrix

Paths below are relative to vortex/variant/history, vortex/text or the packet as indicated.

| Requirement and task case | Producer and assertion evidence | Proof |
|---|---|---|
| 016/018 case 1 occurrence and evaluation counts | search_controls.rs:68–191 projects OTLP spans, checks rejection and forces both forms. encode.rs:409 and mod.rs:121–159 preserve non-attribute columns, including traces/spans.rs:71–72 IDs. occurrences.rs:120–164,272–458 yields original coordinates. a2.rs:215–256,475–528 compares reader-derived byte sets to exact.rs:110–115 positive row counts. Controls distinguish traversal order and measured scoring. | PASS |
| 005/016 case 2 and case 3 scoring | eval.rs:223–225 meters real scored matches, stats.rs:76–92 rejects missing matched keys. a2.rs:609–898,925–966 compares split winners, scores and filter absence with positive ranked work and checks Invalid. | PASS |
| 018 case 1 loan and independent result | a2.rs:530–581 cannot create the asserted loan. | FAIL INV-1 |
| 016/017 case 3 interrupted merge and retry | a2.rs:1110–1211 checks typed cancellation, bounded intervals, release of both inputs and destination, then attempts reuse. | FAIL INV-2 |
| 016/018 case 3 required read and deadline failure | a2.rs:946–1106 covers setup cancellation, scoring interruption and missing statistics. It never injects a failing iterator item, history refusal or deadline. | FAIL INV-3 |
| 016/018 case 3 growth | a2.rs:970–1056 measures real peaks and refusals but cannot attribute them to all required storage. | FAIL INV-4 |
| 017 cases 1–3 identity | All rows share one trace, including split inputs. | FAIL INV-5 |

## Proposed findings for independent validation

**INV-1 · EVIDENCE_GAP · TASK-003 case 1, REQ-018.** a2.rs:532 contains literal UTF-8 é (bytes C3 A9), with no JSON escape in either role or content. json.rs:77–93 marks only a backslash escape. occurrences.rs:245–264 returns Loc::Input for plain bytes. After dropping the iterator the only possible retained read buffer here is empty (work.rs:239–257). The fallback assertion at 565–570 therefore rejects correct behavior and never tests escaped storage. Use raw JSON containing `\u00e9 needle`, verify the loan before reuse and release on reuse with a plain second input or drop. Require the second literal search to return all ten results before testing its ranges. The current all() accepts an empty result.

**INV-2 · EVIDENCE_GAP · TASK-003 case 3, REQ-016.** At a2.rs:1110–1149 left, right and the armed merge worker clone the same token via search_controls.rs:151–166. text/work.rs:553–565,684–701 cancels that token after one candidate. The next left search must fail at occurrences.rs:125 or text/work.rs:577–594. The successful merge, its release assertions and malformed-ID cases cannot run. Scope a fresh token to the interrupted operation and rebuild both works and the merge worker on a live token for retry. Keep the original release checks and ensure subsequent ID fixtures also use a live token.

**INV-3 · EVIDENCE_GAP · TASK-003 Reservations and failure, REQ-016/018.** Cancellation before canonical row zero (a2.rs:1058–1073) fails during setup. A consumer that discards Err items after setup can still pass and publish earlier matches on corrupt input. Use mod.rs:344 or 360 to damage a later committed row after a valid match and require History(Corrupt), no partial output, release and valid retry. Also force required fallback read refusal with a short HistoryWork grant and require History(Resource). All current deadlines are an hour away. The scored interruption at 1089 can fire entirely in E1 (eval.rs:225). A literal scan bypassing work checks would pass every short literal. Exercise a long literal input with the existing text/work.rs:657 expiry hook on input work and require positive progress, bounded intervals through exit, Search(Deadline) and release. A1/E1 tests alone cannot observe errors swallowed by the new consumer.

**INV-4 · EVIDENCE_GAP · TASK-003 case 3 and executable acceptance, allocation before admission.** text/work.rs:210–223,432–460 and probe.rs capacity_changed observe only participating buffers. search_controls.rs:307–379 demonstrates an explicitly reported uncovered growth and real E1 output refusal. a2.rs:970–1056 allows a charged lookup plus uncharged associations or winner strings. One extra charged buffer raises peak and growth counts, and the refusal can occur in E1 while that buffer is live. Ordinary Vec/String growth never calls the probe. A positive live balance also cannot establish coverage of winning bytes. Hold distinct texts fixed while growing occurrence count, then vary retained winning byte length at fixed winner count. Require attributable charged growth and live bytes covering retained payload, with refusal before the affected growth and a control bypassing that charge. Use existing work observations at real growth sites and verify their coverage at candidate review.

**INV-5 · EVIDENCE_GAP · REQ-017 trace/span pair, TASK-003 reduction.** search_controls.rs:38–55 supplies one trace and a2.rs:56–77 assumes that constant for every candidate. Reduction or merge keyed by span ID alone passes even though two traces can share a span ID. Use two projected traces sharing one span ID with different evidence, compare by both IDs, and require both winners together and across a merge. This also detects reading the first row's trace for every occurrence.
