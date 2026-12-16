---
id: TASK-001
kind: implementation
status: complete
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 3
requirements: [REQ-002, REQ-003, REQ-005, REQ-012, REQ-016]
depends_on: []
---

# E1 — Match and score a real text batch

A caller holding a final-order Arrow batch can search a log body or an
unrelated text field exactly and through positional postings. Both paths
return the same source evidence. This supplies A2 and L1 and, after G,
E2 and E3. See [early boundaries](../spec.md#req-016--independent-components-and-integration),
[analysis](../design/tokenization.md#analyzer) and [ranking](../design/engine.md#relevance-contract).

## Current status

Commit `ebf9a4376` added exact matching, postings and scoring in
`vortex/text`. Fixes continued through `d334dc944`. The initial acceptance
file matched [the reviewed source](acceptance/e1.rs) byte for byte.
Commit `563402f8a` changed the range assertion and unit binding.

The maintainer confirmed that this implementation passed review. The
commits above identify the available code. The original candidate report
and its exact tested revision are absent from this copy.

## Ownership and implementation

- Work from an isolated clean base. One integrator coordinates the module
  declaration in `crates/vala/vala-bifrost-redux/src/vortex/mod.rs` and
  dependency edits. Implement the shared component in `vortex/text/mod.rs`
  and focused children relative to that crate's `src/`. Bloom pruning cannot
  recover positions or frequencies. Keep the existing Bloom and Variant
  formats intact. No SQL registration, catalog access, worker changes,
  durable bytes, edition or user surface here.
- Reuse workspace normalization 0.1.25, add direct segmentation 1.13.3
  and ICU4X casemap 2.2.0 at the narrowest owning crate via workspace
  dependencies. Verify Unicode 17 default C/F mappings per the analyzer
  design. Preserve original UTF-8 byte ranges and zero-based token positions.
  Bind once with `BatchText::bind(&RecordBatch, &str, Predicate, &mut TextWork)`.
  A field refers to the selected column, never a log ordinal. Resolve
  duplicates, patterns and gaps before scanning. Keep SQL NULL distinct
  from present empty text. Preserve ordinary SQL string semantics.
- `build(&mut TextWork)` indexes the whole selected field in supplied order,
  independent of the query. `exact(Option<&FieldStats>, &mut TextWork)`
  and `indexed(&postings, Option<&FieldStats>, &mut TextWork)` return
  fallible row truth, matched positions and original ranges. None means
  filter-only. Use the supplied complete population for scoring. Preserve
  REQ-005 branch, expansion, repetition, tie and normalization rules.
  Return typed invalid, resource, corruption or cancellation errors to the
  caller. No truncated expansion or successful partial answer.
- Bind the finite caller grant to the existing memory reservation model
  (`src/resources/oracle_lease.rs`, `bounded_memory_pool` for tests).
  Charge before growth including compilation, scratch, output and
  finalization. Release scratch on every exit. Returned values retain their charges until dropped. No new resource owner or scheduler.
  Check cancellation and deadline at the first REQ-012 bound, even within
  a single token. Do not poll per hit. File reads and worker probes wait
  for E2/E3.
- The test-only `observed` constructor uses the same work path as
  `bounded`. Read operation-local events from actual scan, dictionary,
  positional decode, scorer, admission and allocation sites. Record true
  deltas through exit. Cancellation injection arms the existing check after
  first actual work in the selected dimension. Corrupt an actual stored
  position. No substitute evaluator, synthetic counters, shared mutable
  probe state or silent default on missing observations.

## Handoff to A2 and L1

In `vortex/text/mod.rs`, `BatchText` borrows the selected Arrow column
and owns the compiled query. Bind once for each predicate and batch.
Reuse the resulting `Postings` for other predicates on the same field and
row order. Keep the input alive through evaluation. The exact path in
`text/exact.rs` and the indexed path in `text/indexed.rs` share the
evaluator in `text/eval.rs`. Both return `Result<Answer, SearchError>`.

Use `Answer::truth` for membership, `positions` and `source_ranges` for
original evidence, and `scores` only for scored work. Preserve row indices
including nulls. `FieldStats::try_new` validates supplied counts. Never
derive rarity from a filtered batch. See `text/work.rs` for the shared
pool, per-operation ceiling, token and deadline. On failure release
only the failed operation's charges. A caller retaining a query, postings
or an answer must still see those bytes accounted for. Propagate the
original `SearchError`, including deadline and analyzer profile failures.
A2 needs borrowed decoded values. Its task describes the small extension
to the exact path. L1 uses the existing Arrow entry points unchanged.

## Acceptance in order

The [reviewed test source](acceptance/e1.rs) was installed at
`crates/vala/vala-bifrost-redux/src/vortex/text/acceptance.rs` under
`#[cfg(test)] mod acceptance;` in `vortex/text/mod.rs`. This is the
REQ-016 in-process production boundary. All five cases must be selected.

1. **Find original evidence (002/003/016).** `log_and_custom_phrase`
   (93–139, helpers 19–90) projects actual OTLP logs and compares a custom
   field beside a decoy. Require original offsets, positions, nulls, positive
   scan and posting work, corruption on a damaged position and release.
2. **Apply explicit predicates (002/003/016).** `predicate_matrix`
   (142–259) covers Unicode, long tokens, duplicate minima, pattern operands,
   near misses and invalid binds before any scan. Build for seed, then
   query t2050 and a prefix through that same index. Check every row and
   position, including the last eligible key, with and without an eight-term
   scratch limit. Require multiple real expansion batches under that limit.
   A scan, truncated answer or predicate-specific index fails. Exhaust the
   remaining pool, require typed refusal and retry after releasing the claim.
3. **Request ranking (005/016).** `supplied_statistics` (312–384,
   `ranking` at 262–309) pairs both readers and both scoring modes on log
   and custom batches. Check truth, evidence and independent BM25 values,
   including ln(1.6) versus ln(4), unsatisfied branches, absent versus zero,
   unequal lengths and repeated hits. Reverse the explicit overlap on a tied
   expansion so selecting the wrong key changes the sum. A frequency-blind
   scorer or scoring work during either filter must fail.
4. **Interrupt work (012/016).** `bounded_work` (424–578, helpers 387–421)
   arms cancellation and deterministic deadline expiry after the first
   actual unit in each dimension, including long-token build and scan.
   Check deltas through exit, typed outcomes and balance. Vary hit counts
   with equal chunks on scans and intersections. Require stable actual
   poll and synchronization counts. Contrast zero-grant regex refusal with
   admitted compilation, refuse later output growth with live reservations
   and rerun successfully under the same grant.
5. **Read admitted postings (012/016).** `posting_decode_cost` (596–652,
   `consecutive` at 581–593) checks every ordinal in nonempty blocks at
   both sizes inside the thread allocation probe. Duplicate an interior ID
   at unchanged length and first ID. Require a positive allocation control
   and zero allocations when disabled. Independently observe diagnostic
   updates, locks and clock reads around the real loop. Exercise all three
   primitive operations as controls and observe actual enabled updates.
   Repeat in the worker at integration.

**Probe contract for the corrected source.** These are local test seams.
Trace capacity changes independently of successful reservation calls.
Match each change to an earlier live charge covering it, including temporary
buffers. Count growth on a denied request separately. Exercise an isolated
real uncharged capacity change through that observer as a negative control.
Use the caller ceiling before the test pool's one-byte floor. Competing
claims occupy that same pool. Deny the actual output reservation once.
Limit only expansion scratch, never term eligibility. Reset samples without
resetting charges. Record actual work through exit and poll and synchronization
calls at their owners. Advance the test clock past the real deadline,
without sleeping or injecting a terminal result. Count diagnostic operations
at the primitive call sites even when no observations are returned. Keep
this independent probe allocation-free in the measured loop. When executable,
demonstrate that isolated last-term omission, IDF-only scoring, late checks,
per-hit polling and discarded disabled updates fail their respective cases.

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=vortex::text::acceptance::log_and_custom_phrase) | test(=vortex::text::acceptance::predicate_matrix) | test(=vortex::text::acceptance::supplied_statistics) | test(=vortex::text::acceptance::bounded_work) | test(=vortex::text::acceptance::posting_decode_cost)'
```

**Regression check at `14178306f`** — The exact selection above passed
all 5 cases in nextest run `6600b475-2965-4d87-a589-d3afa13428b5`.
All 26 tests in this component also passed in the
[combined run](../plan.md#component-verification).

**Baseline for 1–5.** The initial snapshot lacked a text module or entry point. RED deferred,
TDD `NOT_APPLICABLE` under [the new-capability rule](../../../spec-driven-development.md#tdd-execution).
First review SHA-256
`62297b44e8b25c9e1e21d4d9e6f838f5050701828fd1e86a109de43f74f10db6`.
After FIND-001-1 through FIND-001-5 the corrected source SHA-256 is
`66e78992e0960d4ef7c834b81d4033dbf9efbb03c151218192130edc1d9b6625`.

## Phase 1 source and handoff procedure

Use the [final acceptance verdict](../review/phase-1-acceptance-03/verdict.md)
for reviewed cases, source hashes and the original baseline. The original
spec SHA-256 was `1cccd42576bf301795ee24b326a960f0a035bc0497b4d8d24d1c688e3d680c64`.
The introduction omits the obsolete specification link. Requirements are unchanged.

The E1 and A1 sources under `tasks/acceptance/` preserve the original
acceptance inputs. The current status sections identify changes to the
installed tests. The maintainer confirmed both candidate passes.

For [A2](TASK-003-a2.md), obtain independent acceptance review of the new
operation’s scenarios before implementation. L1 case 2 still requires
independent acceptance review of its tests. Component results cannot certify integrated
callers or authorize benchmarks.

## Remediation evidence (F1–F3, fuzzy DP banding, F6 prep seam)

- **F1 (`text/analyzer.rs`, `Cargo.toml`, `crates/vala/vala-bifrost-redux/Cargo.toml`, `Cargo.lock`):**
  - Replaced `unicode_words()` fallback in `alphanumeric(c)` with `icu_properties::CodePointMapData::<GeneralCategory>::new().get(c)` (plus ASCII fast path `c.is_ascii_alphanumeric()`), admitting only `GeneralCategoryGroup::Letter` (`Lu | Ll | Lt | Lm | Lo`) and `GeneralCategory::DecimalNumber` (`Nd`). Added Unicode 17.0.0 `GeneralCategory` checks (`\u{A7CE}`, `\u{16EA0}`, `\u{0345}`, `\u{00B2}`, `\u{0660}`) to `check_profile()`, updated `reference()` in `analyzer::tests`, and consumed pending ASCII bytes before `self.emit()` in `Tokenizer::ascii`.
  - **RED (`17185144-49c4-4f4c-ad4a-32733c626637`):** `vortex::text::analyzer::tests::standalone_marks_and_nondecimal_numbers_are_excluded` failed at `analyzer.rs:1358:9` (`assertion failed: analyze("\u{0345}", WorkUnit::InputBytes.limit()).is_empty()`).
  - **GREEN (`a978edbe-e7ae-4990-a08b-25119909cdbb`):** `vortex::text::analyzer::tests::standalone_marks_and_nondecimal_numbers_are_excluded` passed (`0.033s`), verifying standalone `\u{0345}` and `\u{00B2}` yield 0 tokens, attached `α\u{0345}` yields `αι`, Arabic-Indic `٠١٢` yields `٠١٢`, and `BatchText::exact` / `BatchText::indexed` agree on membership, positions, and document lengths (`postings.length` and BM25 scores).
- **F2 (`text/index.rs`):**
  - Updated `Cursor::decode` to advance `self.next` only after `work.advance(WorkUnit::Postings, take)?` succeeds, and updated `PostingReader::next_block` so any decode error clears `self.cursor = None` and replaces `self.block` with an empty `Charged::new(self.work, ChargeKind::Scratch)` immediately.
  - **RED (`17185144-49c4-4f4c-ad4a-32733c626637`):** `vortex::text::index::tests::posting_reader_is_terminal_and_releases_block_on_decode_error` failed at `index.rs:524:13` (`assertion failed: matches!(reader.next_block(), Ok(None))`).
  - **GREEN (`a978edbe-e7ae-4990-a08b-25119909cdbb`):** `vortex::text::index::tests::posting_reader_is_terminal_and_releases_block_on_decode_error` passed (`0.038s`), verifying terminal `Ok(None)` and immediate `scratch_held_bytes() == 0` / `held_bytes() == 0` after cancellation, deadline expiry, and corruption.
- **F3 (`text/work.rs`):**
  - Updated `Charged::grow_to` to admit `wanted` bytes on top of `self.charge.bytes()` before `Vec::reserve_exact` and release the prior reservation via `TextWork::release` once reallocation finishes.
  - **RED (`17185144-49c4-4f4c-ad4a-32733c626637`):** `vortex::text::work::tests::grow_to_covers_moving_reallocation_peak` failed at `work.rs:878:14` (`128-byte grant cannot cover 64 + 128 moving peak: ()`).
  - **GREEN (`a978edbe-e7ae-4990-a08b-25119909cdbb`):** `vortex::text::work::tests::grow_to_covers_moving_reallocation_peak` passed (`0.033s`), verifying refusal under a 128-byte grant (`refused_growths == 0`, capacity `64`, `held_bytes() == 64`) and success under a 192-byte grant (`peak_bytes >= 192`, settled `held_bytes() == 128`).
- **Fuzzy DP banding & interruption (`text/pattern.rs`):**
  - Replaced unbanded $O(m \cdot n)$ DP in `within()` with diagonal-banded DP of width `2 * d + 1` (`O(d)` per scalar) and `work.consume_input(c.len_utf8())?` metering per scalar.
  - **RED (`a03bb924-46c5-408f-a40b-e09a193a923d`):** `vortex::text::pattern::tests::fuzzy_within_is_banded_and_interruptible` hung past 60s on the 70,000-scalar tokens under unbanded DP without input metering.
  - **GREEN (`a978edbe-e7ae-4990-a08b-25119909cdbb`):** `vortex::text::pattern::tests::fuzzy_within_is_banded_and_interruptible` passed in `0.169s`, covering distance 0–2 hits, distance 3 misses, 70,000-scalar direct and `BatchText::exact`/`indexed` runs, and cancellation/deadline interruption within `WorkUnit::InputBytes`.
- **F6 preparation seam (`text/mod.rs`):**
  - Added `pub(in crate::vortex) struct PreparedText` with `prepare(Predicate<'_>, bool, &mut TextWork)` (verifying profile, checking work, compiling `Query`, and calling `require_scorable`) and `bind_strs(&'a [&'a str])`, with `BatchText::bind` sharing the helper.
  - **GREEN (`a978edbe-e7ae-4990-a08b-25119909cdbb`, `8acd78ef-e0d6-486c-a12d-071de83489e2`):** `vortex::text::tests::prepared_text_validates_scoring_and_binds_borrowed_strs` passed (`0.032s` / `0.031s`).
- **R1 (`text/mod.rs`):**
  - Extracted `prepare_with` shared by `PreparedText::prepare` and `BatchText::bind`, restoring `verify_profile()? -> work.check()? -> TextColumn::resolve(batch, field)? -> Query::compile(&predicate, work)?` precedence on `BatchText::bind`.
  - **RED (`ea7bcb6c-d7a6-4422-a6a9-f7f30cbd9d60`):** `vortex::text::tests::batch_text_bind_rejects_missing_and_non_string_fields_before_compile` failed at `mod.rs:241:13` (`field missing got Err(Resource { ... })`).
  - **GREEN (`8acd78ef-e0d6-486c-a12d-071de83489e2`):** `batch_text_bind_rejects_missing_and_non_string_fields_before_compile` passed (`0.031s`), verifying `SearchError::Invalid` and `work.held_bytes() == 0` for missing and non-string fields under a 0-byte grant.
- **R2 (`text/index.rs`):**
  - Stored `block: Option<Charged<u32>>` in `PostingReader` (`None` for absent keys in `Postings::reader`, and cleared `self.cursor = None; self.block = None;` on both `Ok(None)` exhaustion and `Err` in `PostingReader::next_block`, avoiding any allocation inside `posting_decode_cost`).
  - **RED (`ea7bcb6c-d7a6-4422-a6a9-f7f30cbd9d60`):** `vortex::text::index::tests::posting_reader_releases_block_on_absent_and_exhausted_key` failed at `index.rs:563:9` (`left: 512, right: 0` for absent dictionary key).
  - **GREEN (`8acd78ef-e0d6-486c-a12d-071de83489e2`):** `posting_reader_releases_block_on_absent_and_exhausted_key` passed (`0.032s`), alongside `posting_decode_cost` (`0.113s`, 0 decode-loop allocations), and the full component suite (`87 passed, 0 failed`, `1894 skipped`) plus `mise run fmt`, `git diff --check`, and `mise run lints`.
