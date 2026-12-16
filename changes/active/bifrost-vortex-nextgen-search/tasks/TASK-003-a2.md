---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 3
requirements: [REQ-005, REQ-016, REQ-017, REQ-018]
depends_on: [TASK-001, TASK-002]
---

# A2 — Reduce matching content to span candidates

A caller receives the winning evidence for each matching span and logical
field even when histories repeat. This consumes the actual [E1](TASK-001-e1.md)
matcher and [A1](TASK-002-a1.md) occurrence iterator. See [content identity](../spec.md#req-017--agent-content-search)
and [production boundaries](../design/notes.md#early-ownership-and-exclusions).

## Review scope

**New capability. TDD `NOT_APPLICABLE`.** At
`14178306f3bb19357a81c69aef962904a81cab11`, E1 and A1 have passed review.
Neither exposes a way to search a history and return span candidates.
All three scenarios below exercise that new operation. Existing Arrow text
search and history reads must keep their behavior.

Under [executable acceptance](../../../spec-driven-development.md#executable-acceptance),
review the scenarios and implementation handoff before production edits.
The implementer writes tests alongside A2. The [first review](../review/a2-acceptance-01/verdict.md)
concerned an earlier test proposal. Its [findings](../review/a2-acceptance-01/findings-validation.md)
inform the cases below. The earlier [draft](acceptance/a2.rs) and existing
component controls are available for reuse. They neither prescribe A2's
private API nor prove that the joined operation works.

## Ownership and implementation

The proposed implementation below connects the existing components under
[REQ-016](../spec.md#req-016--independent-components-and-integration).
Paths are relative to `crates/vala/vala-bifrost-redux/src/vortex/`.
Keep the new entry point internal. A3 owns distributed statistics, access
decisions, interleaving, limits, excerpts and public discovery.

### Call and inputs

Declare `search` from `variant/history/mod.rs`. In `variant/history/search.rs`
add an internal method on `HistoryRegion` with this proposed shape.
Private names and result accessors are implementation choices. `CandidateError` preserves the two typed errors below.

```rust
fn search(
    &self,
    request: SearchRequest<'_>,
    history: &mut HistoryWork,
    text: &mut TextWork,
) -> Result<Candidates, CandidateError>
```

One call searches one logical field of one authorized batch. The caller
supplies the same field request and statistical population to all splits.
A request selects an input or output history, optional role and part-kind
restrictions, and exactly one mode.

- Lexical filter takes an E1 `Predicate` with no statistics.
- Lexical ranking requires that predicate and the authorized field's
  `&FieldStats`. Never estimate frequencies from eligible rows. Pass
  matched-key validation through E1 even on a split.
- Literal takes a nonempty original string. Find the first case-sensitive
  substring in decoded text. No analysis or scoring. Reject empty input.

Use distinct request variants so a missing population cannot turn a
ranked request into a filter. A1 supplies message text and nested tool
responses. Default selection admits ordinary text only. A tool response
requires explicit selection regardless of the containing role. Apply
each role restriction to the recorded role. A missing role cannot satisfy
a specified role. Keep system instructions, tool arguments and retrieved
documents outside this message-only adapter until A3 supplies those inputs.

### Evaluate and reduce

1. Resolve `trace_id` and `span_id` once through the retained schema and
   `Columns::iter`, accounting for the omitted attributes column. Require
   the canonical 16- and 8-byte binary IDs from `../tables/traces/spans.rs`.
   Use the occurrence's original row on both paths. Return typed input
   failure for absent, null or wrong-width IDs. Never decode a second
   span batch just to read IDs.
2. Consume `HistoryRegion::occurrences` once, propagating setup and item
   errors. Filter each occurrence before recording membership. Intern
   eligible decoded UTF-8 by exact bytes for this call, verifying hash
   collisions. Keep borrowed text once and a compact association from
   each eligible occurrence to its text slot and original coordinates.
   Include canonical fallback. Equal normalized keys do not imply equal
   bytes. Repeated text still contributes every eligible span.
3. In `text/column.rs` extend `TextColumn` with a borrowed slice of
   distinct strings. In `text/mod.rs` share profile validation and query
   compilation between the Arrow and borrowed inputs. Expose only the
   borrowed binding needed by this sibling. Bind once per lexical request
   and call `BatchText::exact` once on the distinct values. Keep
   `text/exact.rs` and `text/eval.rs` as the sole lexical evaluator.
   Move the predicate into binding once. Avoid per-part Arrow batches,
   posting rebuilds and predicate clones. Literal mode scans the same
   distinct values once under the work limits.
4. Join `Answer::truth`, `source_ranges` and optional `scores` back by
   slot. Membership follows truth. For lexical predicates retain the
   first positive range in decoded UTF-8 bytes when present. A true
   predicate with only a satisfied negative branch has no positive
   range and keeps its zero score in ranked mode (REQ-005). A literal
   hit always has a range and no score. A phrase cannot span parts.
   Reduce by (field, binary trace ID, binary span ID). Highest eligible
   score wins. For equal scores or unscored matches choose earliest
   message then part. For tied texts within one recorded part,
   retain A1's nested response order. A1 can visit later messages first,
   so compare the original ordinals before using that order. Carry the winning role, coordinates, range,
   text and optional score together.
5. Use the same comparison to merge partial winners for the same request
   across inputs. For the split fixture, use two projections of the same
   trace and span. Keep the losing part in its original slot in one input
   and the winner in its original slot in the other. Preserve omitted slots
   with nonmatching parts so neither ordinal is renumbered. Never sum
   repeated scores, compare across fields or truncate local candidates.
   A3 consumes complete field-local results.

### Reservations and failure

The caller provides bounded `HistoryWork` for A1 reads and `TextWork` for
E1 and reduction, with one cancellation token and disjoint portions of
the caller's grant. Reuse the E1 deadline and work checks. Do not give
both owners the full allowance. Charge lookup storage, associations,
scratch and winner growth before allocation through the existing work
accounting. Keep this accounting inside its owning module and expose only
the operations needed by the sibling. Do not start another pool per part.

Borrow occurrence text through reduction. Before reusing history work,
retain the winning text and role in charged result storage independent
of the iterator and its escaped-text buffer. Copy only winning bytes.
Drop temporaries before return. Release result charges on drop. Preserve
A1's loan lifetime until its work is reused or dropped. Propagate typed
`HistoryError` and `SearchError` causes, including failed admission,
damaged references, incomplete statistics, cancellation and deadline.
Discard the whole partial result on error, including a failed merge.
Never retry required work as a successful empty filter.

## Acceptance in order

The caller supplies an authorized span batch projected from OTLP by
`tables::traces::project_resource_spans`. Encode it with A1 and search the
resulting region. Check both committed histories and forced canonical fallback
where applicable. Confirm which form A1 actually produced. Use real E1 answers
and real A1 occurrences throughout. Compare evidence by field and binary ID
pair, independent of output order.

### 1. Find eligible evidence in every span · REQ-016, REQ-017, REQ-018

- Repeat one captured input in ten spans. Give one span three hits. Expect
  ten winners with the original IDs, field, recorded role, kind, message,
  part, decoded text and byte range. Check the output field independently.
  Reuse one span ID across two traces with different evidence and reverse
  row order. Both pairs must survive filtering, literal search and ranking.
- Put identical bytes in ordinary text and nested tool responses across
  user, assistant, tool and missing roles. Check default selection, explicit
  kinds, combined kinds and role restrictions. A mismatched combination
  yields nothing. A shared text slot cannot confer another occurrence's
  eligibility. Break ties by recorded coordinates, including two tied
  nested texts in one part. Neither a phrase nor an all-terms predicate
  can combine evidence from separate parts.
- In `NEEDLE xneedley zneedle`, literal `needle` returns `8..14`. A case-only
  mismatch and a substring split across parts miss. Observe zero analysis
  and scoring. Store `é` as a JSON escape in `é needle`. Prove the fallback
  read lent decoded bytes, then reuse or drop the read work. The winner
  still owns its role and text. Literal `é` spans `0..2` and lexical
  `needle` spans `3..9` in the decoded string.
- Increase eligible occurrences while keeping their distinct bytes fixed.
  Count occurrences at A1 and evaluations at E1's exact reader. The former
  grows while the latter equals the positive distinct count in both runs.
  Adding `STRASSE` alongside `Straße` increases evaluations by one despite
  equal normalized keys. Reject absent samples. This catches both repeated
  evaluation and accidental collapse of span membership.

  **Evidence (Scenario 1 — PASS, `WORKING_TREE` on `14178306f3bb19357a81c69aef962904a81cab11`):**
  - `vortex::variant::history::search_acceptance::find_eligible_occurrence`: 10 spans repeating `captured` (plus span 4 third hit), `Field::Output`, default vs `PartKind::ToolResponse`, role filters (`user`, `assistant`, `tool`, missing `None`), cross-part `Phrase("red fox")` and `All(&["red", "fox"])` misses, literal `needle`/`second`/`nested`, `scored_candidates == 0`, `analyzed_rows == 0` in literal mode and `> 0` in lexical mode, both `Form::Committed` and `Form::Fallback`.
  - `vortex::variant::history::search_acceptance::keep_trace_and_span_pairs`: reuses `span_id(0)` across `trace_id(0)` and `trace_id(1)` across `[0, 1, 2]`, `[2, 1, 0]`, `[1, 0, 2]` row orderings in `Filter`, `Literal`, and `Rank`.
  - `vortex::variant::history::search_acceptance::judge_each_occurrence_of_shared_text`: identical `"shared needle"` bytes across `assistant`/`user`/`tool`/`None` roles and `Text`/`ToolResponse` kinds; verifies `analyzed_rows == distinct.len()` and `scored_candidates`, plus missing-role rejection under specified role filters.
  - `vortex::variant::history::search_acceptance::find_literal_bytes_exactly`: `"NEEDLE xneedley zneedle"` -> `Some(8..14)`, case-only miss, split-across-parts miss, `analyzed_rows == 0`, `scored_candidates == 0`.
  - `vortex::variant::history::search_acceptance::retain_winning_text`: JSON escape `\u00e9 needle`, verifies `HistoryWork::held_bytes() > 0` loan in `Form::Fallback`, loan release on reuse and drop (`pool.reserved() == 0`), owned role/text survival, literal `0..2` and lexical `3..9`.
  - `vortex::variant::history::search_acceptance::evaluate_each_distinct_text_once`: 10 vs 40 spans keeps `analyzed_rows == 7` while A1 occurrences grow `61 -> 241`; adding `"Straße"` (`8`) then `"STRASSE"` (`9`) increments evaluations by 1.

### 2. Rank and merge without history bias · REQ-005, REQ-016, REQ-017

- Search one span with equal-length parts `a` then `b` using an any-term
  predicate. With three documents, three tokens and document frequencies
  1 and 2 respectively, expect `a` at `ln(4/1.5)`. Swap frequencies with
  the batch fixed. Expect `b` at the same score. Equal frequencies select
  the earlier part. Check full provenance and the first positive E1 range.
- Compare unsplit results with two partial projections in both arrival
  orders, including a later winner, a tie and pairs present on only one
  side. Repeat with two traces sharing a span ID. Preserve original slots
  as described above. Repeated occurrences never add to the score. Exclude
  a higher scorer by role or kind without changing statistics. Check equal
  keys with distinct source bytes and a second field with its own population.
- For the internal predicate `a OR NOT b` on `c`, retain the true match at
  zero with no positive range. Run the same eligible search without ranking.
  Expect the same matching span pairs, no scores and zero scoring work on
  an E1 probe that observed positive work for ranked matches.

  **Evidence (Scenario 2 — PASS, `WORKING_TREE` on `14178306f3bb19357a81c69aef962904a81cab11`):**
  - `vortex::variant::history::search_acceptance::score_without_history_bias`: equal-length `"a"` and `"b"` with frequencies `(1, 2)`, `(2, 1)`, `(2, 2)` at `ln(4 / (df + 0.5))`; unsplit vs split merges in both arrival orders; 5-span repeat independence; excluded higher scorers by role and kind; `"Straße"` vs `"STRASSE"` tie-break; independent `Field::Output` population; `a OR NOT b` on `"c"` -> `score: Some(0.0), range: None`, plus filter parity matching the same span pairs with `score: None` and `scored_candidates == 0` while ranked observes `scored_candidates > 0`; `tie_history()` nested and cross-message ties across `Rank`/`Filter`/`Literal` and split merges in both arrival orders.
  - `vortex::variant::history::search_acceptance::keep_trace_and_span_pairs`: two traces sharing `span_id(0)` plus pairs present on only `left` and only `right` across `Rank` and `Filter` merges in both arrival orders, preserving original ordinals.

### 3. Fail atomically and release resources · REQ-005, REQ-016–018

- Reject an empty literal or missing matched-key frequency with E1's
  `Invalid` cause, including on a split. Missing, null or wrong-width trace
  or span IDs produce `HistoryError::Input`. Exercise setup refusal on
  required fallback scratch, cancellation during canonical reading and a
  damaged committed reference after valid items. Preserve A1's resource,
  cancellation and corruption causes. No failure may return a partial list.
- Hold distinct values and winners fixed while growing occurrence associations.
  Separately grow winner payloads at fixed count. Observe live reservations
  and actual capacity changes at their owners. Force refusal at candidate
  growth with enough space for evaluation alone. Verify admission precedes
  growth, refused growth never allocates and a known uncharged growth trips
  the measurement. Check scratch release separately from the live A1 loan
  and retained results. Aggregate peak or final balance alone cannot prove
  correct admission.
- Interrupt scored work and expire a deadline during a long literal scan
  with the hit at the end. Observe progress in the operation being tested,
  including the literal scan itself. Interrupt a merge after its first
  candidate. Use enough work to cross E1's input-byte and candidate check
  bounds. Require the typed interruption within the applicable bound and
  discard all partial output.
- On success verify positive live result charges across the owning grants,
  allowing a merge to retain an input reservation. After failure or result
  drop, release all operation charges except any outstanding history loan.
  Verify its release on reuse or drop. Retry with adequate resources and
  valid input, using a fresh live token after cancellation. Compare with
  uninterrupted results.

  **Evidence (Scenario 3 — PASS, `WORKING_TREE` on `14178306f3bb19357a81c69aef962904a81cab11`):**
  - `vortex::variant::history::search_tests::reject_missing_evidence`: empty literal (`SearchError::Invalid`), missing matched-key frequency including on a split (`SearchError::Invalid`), incompatible cross-field and cross-mode `Candidates::merge` (`SearchError::Invalid`), absent/null/wrong-width `span_id` and `trace_id` (`HistoryError::Input`), filter vs rank parity with `scored_candidates == 0` vs `> 0`, and work reuse.
  - `vortex::variant::history::search_tests::discard_results_on_failure`: canonical row cancellation (`HistoryError::Cancelled`), corrupt committed endpoint after valid items (`HistoryError::Corrupt`), short grants on canonical fallback (`HistoryError::Resource`), zero-grant `TextWork` refusal preserving escape loan, `WorkUnit::Candidates` cancellation inside `Mode::Rank` scoring (`1 <= scored_candidates <= 1024`, `scored_candidates < uninterrupted_scored`, all intervals `<= 1024`), `WorkUnit::InputBytes` deadline expiry inside `long_text()` literal scan (`done > 0 && done < whole`, all intervals `<= 65_536`), and retries with fresh tokens matching uninterrupted results.
  - `vortex::variant::history::search_tests::charge_every_candidate_growth`: association growth (`multiplied(1)` vs `multiplied(40)`), payload growth (`padded(8)` vs `padded(4000)`), refusals above evaluator peak (`alone_peak <= grant < long.peak`) and 1-byte-short claim, `unadmitted_growths == 0`, `refused_growths == 0`, `exercise_uncharged_growth_for_test` control, `refuse_next_output_reservation_for_test` output refusal control on both `Mode::Rank` and `Mode::Literal` (verifying `completed_units(WorkUnit::InputBytes) > 0`, `output_refusals == 1`, `refused_growths == 0`, `held_bytes() == 0`, retry succeeds), live output-only charges (`scratch_held_bytes() == 0 && output_held_bytes() == held_bytes() > 0`) across `Filter`/`Rank`/`Literal`, and full release on drop.
  - `vortex::variant::history::search_tests::merge_candidates_from_both_inputs`: consumes both inputs, interrupts both right-side and left-side-heavy merges at `WorkUnit::Candidates` within `1..=1024`, refuses candidate output growth via `refuse_next_output_reservation_for_test` after `4200` metered candidates (`output_refusals == 1`, `refused_growths == 0`, all pools 0, retry succeeds), meters all `4200` candidates across both inputs on success, retains output-only live charges (`scratch_held_bytes() == 0 && output_held_bytes() == held_bytes()`), and drops all pools to 0.
  - `vortex::variant::history::search_tests::bounded_work_in_reduction_and_multibyte_literal_scan`: verifies repeated single-text reduction across `2100` spans in `Filter` and `Literal` modes interrupts within `1..=1024` via `WorkUnit::Candidates`, and multi-byte UTF-8 characters straddling `WorkUnit::InputBytes.limit()` complete and expire cleanly without stalling.
  - `vortex::variant::history::search_tests::early_rejection_releases_prior_escape_loan`: verifies reusing `HistoryWork` with an active fallback escape loan on early rejections (empty literal, malformed IDs, cancelled `TextWork`, expired `TextWork`) releases the loan (`history.held_bytes() == 0`) while earlier `Candidates` keep their owned role and text bytes (RED `1d4554e6-1869-492e-ac12-7bd9c39d2fba` -> GREEN `5e3dc2a2-86dc-4d60-ac29-806c4966ab1d`).
  - `vortex::variant::history::search_tests::long_literal_pattern_stays_within_input_byte_bound`: verifies >70 KiB literal pattern with crossing hit and crossing miss via incremental KMP (`LiteralMatcher`) examines positive bounded windows (`1..=65_536`) per scan (`observe_max_literal_window_bytes_for_test`), interrupts via deadline during table build (`(1..=65_536).contains(&done)`, `done < needle.len()`, `max_build_window == 0`) and inside `find_first` (60 KiB pattern, `done > needle_60k.len()`, `1..=65_536` haystack window observed), cleans up to 0 held bytes, and matches exactly on retry (RED `1d4554e6-1869-492e-ac12-7bd9c39d2fba` -> GREEN `eacfb35b-fe41-4dc7-872c-e2c6b716b047`).
  - `vortex::text::work::tests::input_room_never_returns_below_scalar_after_early_check`: verifies `TextWork::input_room` never returns less than the scalar width after an early check even when an interruption is armed.
  - `vortex::text::work::tests::cross_work_charge_growth_is_rejected`: verifies `TextWork::grow` enforces `Arc::ptr_eq(&charge.held, &self.held)` so a `Charged` buffer can never grow under a different `TextWork`.

## Implementation evidence

Write focused in-crate tests beside `variant/history/search.rs` in
`vala-bifrost-redux`. Use the locked library nextest runner in
[TESTING.md](../../../../TESTING.md#named-tests). No external services are
needed. Record actual assertions, selectors, controls, results and tested
revision under each scenario as it is implemented. Rerun affected earlier
cases and the [text and history checks](../plan.md#component-verification).
Inspect the borrowed binding, work accounting and real consumer path.
Run applicable formatting and lint checks before candidate review.
A3 owns integrated cross-file and post-Forge equivalence.

### Verification record (`14178306f3bb19357a81c69aef962904a81cab11` + working tree)

- **Remediation RED baseline (before production fixes):** `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=vortex::variant::history::search_tests::early_rejection_releases_prior_escape_loan) | test(=vortex::variant::history::search_tests::long_literal_pattern_stays_within_input_byte_bound)' --no-capture` — Run ID `1d4554e6-1869-492e-ac12-7bd9c39d2fba`: **0 passed, 2 failed** (`early_rejection_releases_prior_escape_loan` retained 13 bytes on empty literal; `long_literal_pattern_stays_within_input_byte_bound` examined 135,536 > 65,536 bytes in one window).
- **Exact named A2 acceptance, control & remediation suite (GREEN):** `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=vortex::text::work::tests::cross_work_charge_growth_is_rejected) | test(=vortex::text::work::tests::input_room_never_returns_below_scalar_after_early_check) | test(=vortex::variant::history::search_acceptance::evaluate_each_distinct_text_once) | test(=vortex::variant::history::search_acceptance::find_eligible_occurrence) | test(=vortex::variant::history::search_acceptance::find_literal_bytes_exactly) | test(=vortex::variant::history::search_acceptance::judge_each_occurrence_of_shared_text) | test(=vortex::variant::history::search_acceptance::keep_trace_and_span_pairs) | test(=vortex::variant::history::search_acceptance::retain_winning_text) | test(=vortex::variant::history::search_acceptance::score_without_history_bias) | test(=vortex::variant::history::search_controls::history_escaped_loan_and_shared_bytes) | test(=vortex::variant::history::search_controls::history_failures_after_items_and_short_reads) | test(=vortex::variant::history::search_controls::history_order_and_forms) | test(=vortex::variant::history::search_controls::text_expected_evidence) | test(=vortex::variant::history::search_controls::text_long_value_interruption) | test(=vortex::variant::history::search_controls::text_probe_controls) | test(=vortex::variant::history::search_tests::bounded_work_in_reduction_and_multibyte_literal_scan) | test(=vortex::variant::history::search_tests::charge_every_candidate_growth) | test(=vortex::variant::history::search_tests::discard_results_on_failure) | test(=vortex::variant::history::search_tests::early_rejection_releases_prior_escape_loan) | test(=vortex::variant::history::search_tests::long_literal_pattern_stays_within_input_byte_bound) | test(=vortex::variant::history::search_tests::merge_candidates_from_both_inputs) | test(=vortex::variant::history::search_tests::reject_missing_evidence)' --no-capture` — Run ID `eacfb35b-fe41-4dc7-872c-e2c6b716b047`: **22 passed, 0 failed** (1,949 skipped).
- **Full component suite (GREEN):** `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)' --no-capture` — Run ID `f0f5730e-58c6-4b29-9101-bacfae4b8f2f`: **77 passed, 0 failed** (1,894 skipped), covering all text evaluator, history region, `search_controls`, `search_acceptance`, `search_tests`, and `text::work::tests` tests.
- **Format & whitespace:** `mise run fmt` (`cargo fmt --all`) and `git diff --check` — exited `0`.
- **Workspace lints:** `mise run lints` (`cargo clippy --locked --workspace --all-features --all-targets -- -D warnings` and `cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings`) — exited `0` with zero warnings and zero `#[allow]`.
- **Recorded interpretations & mechanical deviations:**
  - *Module visibility:* `HistoryRegion::search` and `vortex::variant::history::search` follow `vortex::text` and `vortex::variant::history::{encode, decode, occurrences}` with `pub` visibility on the internal `vala-bifrost-redux` crate boundary (`pub(crate)` fails `-D dead_code` under `mise run lints` without `#[allow]` before A3 wires Oracle callers), while `PreparedText` and `Charged`/`ChargeKind` remain `pub(in crate::vortex)` and `TextColumn::Borrowed`/`from_strs` remain `pub(super)` (`BatchText::bind_strs` removed after switching `history/search.rs` to `PreparedText`).
  - *Mechanical lint fix (`search_controls.rs`):* With coordinator approval, removed `clippy::unnecessary_wraps` `Option` wrappers on `history()`, `tie_history()`, `shared_history()` in `search_controls.rs` (and `parts()` in `search_acceptance.rs`) by returning `String` and wrapping `Some(...)` at callers, preserving every fixture value identically.
  - *Draft test alignment:* Fixed two assertions relative to the earlier draft `tasks/acceptance/a2.rs`: `judge_each_occurrence_of_shared_text` asserts `occurrences >= 3` (matching 1 occurrence per span for `assistant` and `tool` across 3 spans) and exercises missing-role occurrences sharing `SHARED` bytes; `score_without_history_bias` filter parity checks matching span pairs `[span_id(0), span_id(1)]` with `score: None` and `scored_candidates == 0` (matching REQ-005 / Scenario 2 since unscored tie-break selects earlier part `"c"` on span 1).

### Wave 2 remediation evidence (F4–F7)

- **F4 & F5 (`history/region.rs`, `history/occurrences.rs`, `history/mod.rs`, `history/json.rs`, `history/native.rs`):** See [TASK-002-a1.md](TASK-002-a1.md#remediation-evidence-f4-f5); `in_bounds_empty_endpoints_and_zero_depth_are_corrupt` and `missing_parts_preserves_siblings_and_ordinals` also exercise `HistoryRegion::search` directly.
- **F6 (`history/search.rs`, `text/mod.rs`):**
  - Prepared lexical modes via `PreparedText::prepare(predicate, scored, text)?` before `self.occurrences(history)?` (alongside empty-literal validation) and attached borrowed distinct texts via `prepared.bind_strs(distinct.as_slice())?`; removed unused `BatchText::bind_strs`.
  - With coordinator approval, updated `search_tests::discard_results_on_failure` so `Filter(Token("needle"))` with `text_work(0)` verifies pre-scan compile refusal releases the prior escape loan (`read.held_bytes() == 0`), while post-`occurrences` refusals on `Mode::Literal("needle")` (`text_work(0)`) and `Mode::Filter(Token("needle"))` (`refuse_next_output_reservation_for_test()`) preserve `read.held_bytes() == loan`.
  - **RED (`e10b34dc-b47b-4a92-96bf-eb927fb5bed9`):** `vortex::variant::history::search_tests::invalid_lexical_predicates_fail_before_reading_history` failed at `search_tests.rs:1200:9` (`invalid proximity zero-grant control` hit `HistoryError::Resource` inside `occurrences()` instead of `SearchError::Invalid`).
  - **GREEN (`f9b943db-13e6-48c3-a3ce-776ead5f1dd6`):** `invalid_lexical_predicates_fail_before_reading_history` (`0.029s`) and `discard_results_on_failure` (`0.185s`) passed, confirming zero history read activity (`peak_bytes == 0`) and `text.held_bytes() == 0`.
- **F7 (`history/search_acceptance.rs`, `history/search_tests.rs`):**
  - Added reversed two-trace filter merge (`merged(right_f, left_f, &token)`) to `keep_trace_and_span_pairs`, and empty-left, heavy-right (`0` left, `2100` right) merge cancellation to `merge_candidates_from_both_inputs`.
  - **GREEN (`f9b943db-13e6-48c3-a3ce-776ead5f1dd6`):** `keep_trace_and_span_pairs` (`0.047s`) and `merge_candidates_from_both_inputs` (`0.204s`) passed.
- **Wave 2 verification runs:**
  - **Exact named A2 + F4–F7 suite (`f9b943db-13e6-48c3-a3ce-776ead5f1dd6`):** **26 passed, 0 failed** (1,953 skipped) via `mise exec -- cargo nextest run --locked --show-progress=none --status-level=pass -p vala-bifrost-redux --lib -E 'test(=vortex::text::work::tests::cross_work_charge_growth_is_rejected) | test(=vortex::text::work::tests::input_room_never_returns_below_scalar_after_early_check) | test(=vortex::variant::history::json::tests::messages_and_parts_are_exact_ranges) | test(=vortex::variant::history::tests::in_bounds_empty_endpoints_and_zero_depth_are_corrupt) | test(=vortex::variant::history::tests::missing_parts_preserves_siblings_and_ordinals) | test(=vortex::variant::history::search_acceptance::evaluate_each_distinct_text_once) | test(=vortex::variant::history::search_acceptance::find_eligible_occurrence) | test(=vortex::variant::history::search_acceptance::find_literal_bytes_exactly) | test(=vortex::variant::history::search_acceptance::judge_each_occurrence_of_shared_text) | test(=vortex::variant::history::search_acceptance::keep_trace_and_span_pairs) | test(=vortex::variant::history::search_acceptance::retain_winning_text) | test(=vortex::variant::history::search_acceptance::score_without_history_bias) | test(=vortex::variant::history::search_controls::history_escaped_loan_and_shared_bytes) | test(=vortex::variant::history::search_controls::history_failures_after_items_and_short_reads) | test(=vortex::variant::history::search_controls::history_order_and_forms) | test(=vortex::variant::history::search_controls::text_expected_evidence) | test(=vortex::variant::history::search_controls::text_long_value_interruption) | test(=vortex::variant::history::search_controls::text_probe_controls) | test(=vortex::variant::history::search_tests::bounded_work_in_reduction_and_multibyte_literal_scan) | test(=vortex::variant::history::search_tests::charge_every_candidate_growth) | test(=vortex::variant::history::search_tests::discard_results_on_failure) | test(=vortex::variant::history::search_tests::early_rejection_releases_prior_escape_loan) | test(=vortex::variant::history::search_tests::invalid_lexical_predicates_fail_before_reading_history) | test(=vortex::variant::history::search_tests::long_literal_pattern_stays_within_input_byte_bound) | test(=vortex::variant::history::search_tests::merge_candidates_from_both_inputs) | test(=vortex::variant::history::search_tests::reject_missing_evidence)'`.
  - **Full component suite (`1313d696-959d-448b-94b8-5370d36792d4`):** **85 passed, 0 failed** (1,894 skipped) via `mise exec -- cargo nextest run --locked --show-progress=none --status-level=pass -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)'`.
  - **Format, diff, and lints:** `mise run fmt`, `git diff --check`, and `mise run lints` passed cleanly (exit 0).
