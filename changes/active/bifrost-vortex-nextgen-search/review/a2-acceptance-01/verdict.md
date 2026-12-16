# TASK-003 A2 · Acceptance mode · ACCEPTANCE_FIX_REQUIRED

**Hold all three scenarios before production edits.** The implementation handoff is sufficiently precise. The proposed tests reject valid behavior and leave material shortcuts undetected. Return [FIND-003-1 through FIND-003-9](findings-validation.md) to the acceptance author for the specific fixture, assertion and control corrections recorded there. No product decision or production fix is requested.

## Pinned subject

One Wyrd root, `/home/thorrester/orca/workspaces/wyrd/searc`, HEAD `14178306f3bb19357a81c69aef962904a81cab11` plus dirty starting snapshot `/tmp/a2-baseline.CMg7HDsY`. Approved SPEC-bifrost-vortex-search-engine revision 3. SHA-256 values follow.

| Source | Digest |
|---|---|
| Starting tracked | 7a2a627e2b2812c8cb6147ad415d9782caef864e1a46a08aee8e806fa210f7e5 |
| Starting untracked manifest | 62fd2923292bdb59006d4b708b209a9c773263fe78e7b427bde8fd95c03c515d |
| Starting TASK-003-a2.md | 964b247ea688c7193ea5c2bfb41c545284fd39b7df39f1965db3e6430595b79a |
| Starting plan.md | e14efdbd411cf386c317130e6bef1c662ba8fb49dc838b1d828116d3e7eacb80 |
| WORKING_TREE git diff HEAD | 3e24664cbfb8cd14c5691596e527feaafa334b570f261772d0d6f9941e5f9421 |
| Untracked manifest excluding /review/ | 435684e933d57292024ac7cd25d0682205ea1c17acebdc1ed7259616b50fdecb |
| spec.md | 387dcd445d02250be4043f1b1bfc93b748636cfec4aae293221ba39ddfeb9c10 |
| design/notes.md | 62e769dac1b26a2c9afc30eca3adcffe59acb5324937c6d1f33228ff4fbc8f0e |
| plan.md | 0ca7f1fb64b3373101b8baf6d2218269483d366d12a3a1dcc69bac610d3925f7 |
| tasks/TASK-003-a2.md | 25d2327c92f57cc4e192dbd850b88a76df7ae9b8f9c2a6ef9cee919e1f31c59f |
| history/mod.rs diff | 39b6253ae8f5078499b52ba00ebbdff258e08df1735029b032c5fa74014be284 |
| C · history/search_controls.rs | 62c688956d6319afcfffdacda40cdaed0d56b71d8b7cbb4fbbc53e0357011ea6 |
| A · tasks/acceptance/a2.rs | 6f7ee13877b0b313e8532a4a01be750994f3c29597b5f483e04c498efb3f2f35 |

Compared saved and live tracked patches outside plan and history/mod.rs, then inspected both deltas. Checked starting untracked hashes and names, compared saved task and plan. Only the task changed among prior untracked inputs. The additions outside review are A and C. Manifest digest uses git ls-files --others --exclude-standard in output order, excluding /review/, then xargs sha256sum and sha256sum. Plan status and task handoff changed. The only tracked crate edit registers C under cfg(test). No production, gated owner, dependency, platform or hot-path wait changes.

## Independent assignments and applicability

[Behavior](task-review-behavior.md) owned readiness, scenarios, fixtures, comparison, projection, E1 and A1 use, repository rules and remaining boundaries. [Invariant](task-review-invariant.md) covered loans, reservations, interruptions, failure cleanup and merge. A fresh ponytail reviewer reconstructed readiness before using the tests and validated both reports, coverage and exclusions. A separate [focused reviewer](task-review-merge.md) checked the newly raised merge ownership assertion. No author or implementer judgment substitutes for these checks.

No further repo or maintainer specialist was needed for two local test sources reusing existing owners. No shared service recovery, cross-tier behavior, security decision, concurrent service state or persistent format changes require system or domain review. The caller already supplies authorized data. Applied AGENTS, changes/spec-driven-development.md readiness, integrity and TDD rules, agent_docs/maintainer-style.md, TESTING.md and architecture/bifrost-design.md system and Variant boundaries. No narrower directory instructions apply. Plan phase 1 and design/notes.md early ownership leave distributed statistics, authorization, public discovery, interleaving, limits, writer, Oracle and Forge behind integration. No benchmark or candidate review.

## Readiness reconstructed from owners

One projected span enters tables/traces/projection.rs:97,360–390 with fixed 16/8-byte IDs (spans.rs:71–72) and Variant attributes. H means vortex/variant/history and T means vortex/text. H/encode.rs:349–415 and H/mod.rs:114–177 preserve schema and ordered handles excluding attributes. Resolve both IDs once and use original row coordinates. H/occurrences.rs:120–166,218–262,272–464 prepares canonical hits and walks committed histories lazily. Propagate both failure stages. Select field, role and kind per occurrence before exact-byte interning. Keep associations and recorded nested order through the read loan.

Extend T/column.rs and share T/mod.rs:75–86 binding for borrowed distinct texts. One exact call uses T/exact.rs:94–143 and T/eval.rs:170–230 with the supplied population only for rank. T/stats.rs:76–100 rejects missing matched keys. Join T/answer.rs:129–166 by slot using truth independently of positive evidence. Literal scans original decoded values directly. Reduce and merge by field and binary pair, best unrounded score then original ordinals. Keep owned charged winning evidence, discard partial output on any error and release temporaries. Distinct grants share one cancellation token per operation. Existing charge ownership permits moving a result. No material implementation choice remains open beyond equivalent private mechanics.

## Review matrix

PASS means adequate handoff or evidence for the stated subclaim. A rows assess deferred source only.

| Requirement / case | Location and discriminating proof | Result |
|---|---|---|
| 016, all · handoff and isolation | Call, lifecycle and error decisions above. C68–105,142–159 checks projection count, no rejects, committed presence or zero fallback references. | PASS |
| 016/017/018, 1 · occurrence selection | A260–472 compares complete evidence for roles including missing, tool opt-in inside user and tool messages, output, split phrase and conjunction, third-hit provenance. Shared-byte eligibility and pair identity remain open, FIND-003-2/3. | FAIL |
| 016/018, 1 · distinct evaluation | A218–255,475–527 independent reader census and fresh exact decode/analysis counts. 61/241 occurrences give 7/7 evaluations and 10/40 winners. Equal keys with different bytes move 8 to 9 evaluations and 2 to 3 winners. C307–382 verifies the producer and missing probe. | PASS |
| 017/018, 1 · literal and lifetime | A276–286,322–334,531–579,831–848. FIND-003-1/4. | FAIL |
| 005/016/017, 2 · supplied scores and ties | A126–142,630–653,682–895. Swapped and tied df, unsplit and reversed merges, excluded stronger role, equal keys, field swap, true zero without range, nested order. C255–305,384 onward establish traversal and independent logarithmic expectations. | PASS |
| 005/016/017, 2 · multiplicity and identity | A655–679 repeats across spans only. FIND-003-2/3. | FAIL |
| 005/016, 3 · unscored filter and invalid requests | A913–967 checks ranked positive and filter zero scoring, equality without scores, missing matched df and empty literal rejection, then reuse. | PASS |
| 016/018, 3 · typed failure | A1058–1109 exercises canonical setup cancellation and scored interruption with progress. A1171–1211 malformed span checks are unreachable after retry failure. FIND-003-5/6/7. | FAIL |
| 016/018, 3 · growth and recovery | A969–1056 refusal sweep, competing claim and retry lack attributable coverage. FIND-003-8. | FAIL |
| 016/017, 3 · consuming merge | A1111–1169 uses 2,100 pairs, positive progress, injection and intervals through exit. FIND-003-6/9. | FAIL |

## Execution and return

Validator reran `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E` with the exact three equality selectors in TASK-003 Installed controls, 3/3 passed in `17fd2096-6dbe-40b6-82ff-421989e48645`. The same command with the union of exact `vortex::variant::history::tests::` selectors for `escaped_fallback_text_lives_until_reuse_or_drop`, `damaged_endpoints_are_corrupt` and `damaged_text_range_is_corrupt` passed 3/3 in `389e12b0-7141-43f8-946d-1a84d68a833c`. The component expression `test(/vortex::(text|variant::history)::/)` passed 57/57 in `0bdb4f5d-6692-4748-aaba-67b67142a779`. These verify producers only. C shows explicitly reported uncovered growth and output refusal. Silent allocations remain invisible.

**TDD NOT_APPLICABLE, RED deferred.** H/search.rs does not exist. The reported throwaway stand-in establishes no behavior. No historical A2 RED, GREEN, late implementation or prior A2 acceptance is claimed. E1/A1 prior completion is predecessor context only.

Correct and re-pin the test-only submission, including task mappings and controls, for independent acceptance review before production. Once approved and executable, verify the newly accepted hash and install unchanged at H/search_acceptance.rs under cfg(test) after mod search. TASK-003 lines 217–222 select all five A functions exactly. Require all five, demonstrate each bypass control before GREEN, and rerun affected components. Inspect actual one-pass A1 consumption, collision-safe byte identity, shared single E1 bind and exact use, literal work and each growth site. A separate census and aggregate counters alone cannot establish those mechanisms.
