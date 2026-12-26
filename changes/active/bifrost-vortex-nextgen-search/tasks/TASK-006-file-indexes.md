---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-002, REQ-003, REQ-004, REQ-005, REQ-009, REQ-012, REQ-013, REQ-016, REQ-017, REQ-018, REQ-019, REQ-022]
depends_on: [TASK-001]
---

# Encode and reopen text, identifier and shared-content indexes

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#file-local-indexes-e3-a3-and-t1)

New component under REQ-016. TDD `NOT_APPLICABLE`. Use supplied inputs only. No production registration, integration, catalog reads or benchmark runs.

Start cases 1–4 at `a90a6e71888a05543da10dd83d91fe22a952835d`.
Cases 1–2 deliver the posting reader over 001. Cases 3–4 use existing
span batches independently. Cases 5–6 require the first reader, 003
occurrences and reopened 005 histories. All three layouts hand their
bytes and readers to 008 without selecting production policy.

Review cases 5–6 separately once the real posting reader is available.
Pin that revision with the [005 history evidence](TASK-005-history-bytes.md#verification).
Use `archive.rs` in the history module to open the sealed `EncodedHistory`
bytes with `ReopenedHistory::open` and the retained binding. Inspect
region endpoints, parent links and part targets on this reopened history.

## From ordered rows to matching coordinates

Extend `crates/vala/vala-bifrost-redux/src/vortex/text`.
TASK-001 supplies `BatchText::bind/build/exact/indexed`, `Postings`,
`PostingReader::next_block`, `Answer` and `TextWork`. Reuse
`analyzer.rs` and [the pinned profile](../design/tokenization.md).
Encode supplied final row coordinates with field ID, analyzer revision,
coverage, sorted terms, compressed matching IDs and independently readable
frequencies, lengths and positions. Bind the reader to supplied immutable
ranges. Keep original values separately available for exact fallback
and excerpts. Use the same task-001 predicate bindings and `FieldStats`
for the canonical and encoded controls. Do not keep decoded bodies
reachable from the range reader to make the selective cases pass.
No second tokenizer, file registration or full object writer.

## From ordered span keys to visible rows

In `crates/vala/vala-bifrost-redux/src` use `tables/traces/spans.rs`
including its nested link targets. Use
`tables/traces/input.rs::TraceInput` and batches from `tables/traces/projection.rs::project_resource_spans`.
Reuse `vortex/bloom` for possible-file pruning where applicable.
Bloom membership alone cannot return exact rows. Under `vortex`, encode
separately addressable local row lookups for scalar owning trace keys,
repeated incoming targets from links and recorded conversation IDs.
Resolve key shape once. Preserve full binary identity, nulls, final row
order and service/time layout. Keep relationship expansion outside key
comparison. Take supplied visible selections and grants. No tenant
discovery, cross-file pointers, global directory or lexical analysis.

## From unique text to distinct span candidates

Connect TASK-005 reopened histories to the posting ranges from cases 1–2 in
`crates/vala/vala-bifrost-redux/src/vortex/variant/history`. Use A1's
`occurrences.rs` walk and A2's `search.rs` for exhaustive reference
and candidate semantics. The caller supplies visibility, opted-in fields,
role restrictions, finite grants and complete statistics when scoring.
Supplied visibility and logical-field membership constrain which matching
slots may consult field statistics before scoring, without duplicating
shared text across fields in the region's index.
Use ordered endpoint intervals for each matching prefix node, including
internal endpoints and retries. Merge overlapping intervals only for
membership. Preserve ordinals, part kind, original ranges and distinct
row occurrences. No per-term expansion to stored descendant lists.

A2 currently recognizes input/output and text/nested tool responses.
Use supplied trace-owner field selections for additional eligible text
from `crates/wyrd-spec/src/vala/trace/gen_ai_span.rs::GenAiSpanRecord`
(system instructions, tool arguments and results, retrieved documents).
Supply ordinary exact values for unsupported storage shapes. Keep typed
classification through matching. Never tokenize JSON syntax, unknown
parts or external reference targets. 011 binds actual managed policy
and 012 exposes explicit selection. Preserve existing A2 defaults.

## Acceptance in order

1. **Find and count (002, 003, 009, 013, 016).** In `text/acceptance.rs`
   start with real log and differently named UTF-8 batches in final order.
   Include null, tokenless and duplicate rows, reordered rows, short tails
   and gaps. Discard builder and in-memory postings. Reopen the bytes and
   check membership, positions and original offsets against E1 exact and
   independent labels. Include PAYMENT_FAILED, case expansion, composed
   accents, long tokens, wildcard, fuzzy and Boolean cases from E1. Place
   a phrase across a block boundary and a false match across rows. Track
   actual reads. A covered term count must read IDs without decoding
   bodies. For the matching covered phrase observe positive position
   reads and zero original body decodes. Force exact evaluation on the
   same rows and require identical answers with positive body decodes.
   Supply intact postings for an incompatible field ID or analyzer
   revision that lack a known canonical match. Observe exact work and
   recovery of that match with the same coordinates as the exact control.

2. **Score and recover (005, 009, 012, 016).** Read lengths and frequencies
   for supplied field statistics. Confirm unrounded scores match E1,
   changed rarity changes scores, and filters do no scoring. Refuse scratch
   and finalization before bytes escape. Check no partial field coverage.
   Reopen the positive phrase from case 1 after replacing a position it
   consumes with an impossible value while keeping its enclosing range
   readable. Separately damage a required range. Each must fail the read
   and release grants without fallback, partial output or empty success.
   Cancel during long input and dense posting traversal under REQ-012.
   Verify release and successful subsequent work. Record actual reads.
   Oracle allocation and payload probes remain due at integration.

3. **Locate a trace (016, 019, 022).** Reopen the encoded ranges without
   builder state. Compare row coordinates with full equality on two hourly
   batches including trace IDs differing at the last byte. Verify metadata
   selection does not decode message bodies. Reject damaged required
   ranges. With absent coverage, exercise the exact input and compare.
4. **Follow a link or a conversation (012, 016, 019, 022).** In the first
   hourly batch give a visible U span duplicate links to T. Give W a
   single link to T on a hidden span. In the second hour include visible
   unlinked spans of U and W. V links only to U. Reopen both batches
   and apply visibility before deriving linking trace IDs. Resolve the
   visible direct owners across both hours. Compare file-local row
   coordinates with a direct exact walk in service/time order. Require
   all visible T and U rows including the unlinked U sibling. Exclude
   every W and V row, including W's visible sibling. Duplicate witnesses
   must not duplicate output. Separately check conversation equality on
   turns crossing midnight with a retry and a missing ID. Missing IDs
   must not form a group. Observe full-key checks and real lookup ranges.
   Force budget refusal and cancellation before growth, then demonstrate
   release. No partial successful selection.

5. **Repeated prompt (005, 009, 016–018).** Seal AB, ABC, ABD, BD, ABB
   and ABBB with retries in one region. Drop builders. Query B and the
   rare final C from reopened postings. Inspect the sealed reverse mapping
   for both terms. Verify ordered endpoint intervals, including internal
   endpoints and retries, with no serialized descendant lists per term or
   repeated part. Check actual postings and analyzer token counts. Increase
   retries at fixed unique text within the region. Indexed token work must
   stay fixed as logical occurrences grow.

   Before A2 reduction compare visible span membership and the complete
   occurrence multiset with the independent canonical A1 walk. Overlapping
   B intervals must include ABBB once for membership and preserve all
   three B positions. Compare row, field, role, kind, message and part
   ordinals and original ranges. Then compare hits, winning coordinates,
   original excerpts and scores to A2 on canonical input using the same
   supplied statistics. Verify no scores on filters.

6. **Restricted evidence (004, 009, 012, 016–018).** Use the same text
   at an earlier disallowed role and a later allowed role in one span.
   Give a second span only disallowed occurrences. Include a hidden row
   and a nested tool result with that text. With fixed supplied statistics
   apply the role and part-kind restrictions to each occurrence before
   choosing winners. Compare the authorized canonical walk with both
   exact and reopened posting paths. Only the later eligible occurrence
   wins. Check its role, kind and both ordinals. Exclude the second span
   and hidden row. The nested result must retain tool classification.
   Run both phrase and all-terms requests on terms split across parts.
   Neither may match. Put the terms together in one eligible part as
   the positive control for both.

   Within one admitted region place `alpha` in both visible input and
   visible output, `beta` in visible output only, and `gamma` in hidden
   input only. Rank the input field with `Any(["alpha", "beta", "gamma"], 1)`
   using complete authorized input statistics containing `alpha` alone.
   Require exact and reopened ranked agreement on the visible `alpha`
   winner, coordinates and score without demanding frequencies for
   hidden-only `gamma` or unrelated-field `beta`. Verify shared `alpha`
   retains both field memberships while indexed once per analyzer per
   region, and verify that omitting a frequency for an eligible matching
   key still fails as an error.

   Supply independently labeled system instructions, tool arguments,
   standalone and nested tool results, and retrieved documents. For each
   use a distinct marker absent from ordinary message text. Verify no
   sensitive-only postings in the default input/output index. Explicit
   authorized selection before opt-in must find each marker through
   exact evaluation. Rebuild with opt-in and require identical answers
   with observed posting reads only for eligible selections. Trace each
   marker from its actual posting through occurrence expansion to the
   winning coordinates. A discarded posting read followed by an exact
   scan cannot establish this path. Default searches must still exclude
   these markers. Recognizable text in an unsupported storage shape
   remains an exact match. Unknown parts and
   external reference targets must produce no inferred hits.

   Refuse optional index output and check exact parity. Separately force
   corruption and cancellation and require terminal errors without
   partial success. Verify released reservations on each path.

## Hot-path complexity and integrity controls

Opening an immutable file-local index performs bounded framing and range
binding independent of row, region, term, node and occurrence counts. It does
not enumerate records, decode bodies, parse JSON, extract sensitive values,
reconstruct source ownership or checksum unbounded ranges.

Covered selective searches read only the metadata, posting and reverse-map
blocks necessary to establish their answer, validating consumed blocks lazily
(per-block/page CRC32C and range bounds) before trusting them. Semantic
completeness is established during construction and through independent
canonical acceptance controls; ordinary reads never replay the source archive
to establish writer correctness.

Verify with functional work counters (no benchmarks):
- Growing unrelated regions, rows or directory keys keeps `open()` operations
  and scratch constant (Cases 1–6).
- Missing terms perform zero source decodes and zero occurrence expansion.
- Rare final `C` reads only its matching posting and required reverse ranges.
- Adding retries at fixed unique text keeps analyzed token counts fixed.
- Growing unrelated sensitive content performs zero sensitive extraction during
  covered reopen and search.
- Corrupting a consumed directory page, posting block or reverse block fails
  terminally with zero partial output and released reservations; corrupting an
  unrelated untouched block leaves unrelated selective queries selective while
  failing a query that consumes it.

## Verification

Use inline Rust owner tests in `vala-bifrost-redux` with real Arrow inputs
and caller-owned grants. Follow the [component lane](../plan.md#component-lane).
Repeat E1 phrase, supplied statistics and bounded work controls for cases
1–2, trace projection and key extraction checks for 3–4, and 005 detached
recovery, occurrence labels and A2 restriction controls for 5–6. Record
selectors and results on the numbered cases when implemented.

### Implementation evidence (`6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`)

- **Base revision:** `a90a6e71888a05543da10dd83d91fe22a952835d`
- **Candidate revision:** `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`
- **Linear commit chain (`a90a6e7188..6ddd2ebe11`):**
  1. `51cb735003` — `feat(bifrost): implement detached file-local text posting index and range reader` (Cases 1–2)
  2. `998d2caf9d` — `feat(bifrost): implement file-local exact span identifier, link, and conversation lookups` (Cases 3–4)
  3. `ac3d006f26` — `perf(bifrost): make identity index open O(1) with lazy page CRC32C and borrowed Bloom` (Cases 3–4 hot-path controls)
  4. `deceae2547` — `feat(bifrost): add sparse slot evaluation and lazy per-block CRC32C to detached text index` (Cases 1–2 hot-path controls)
  5. `077e6ae5cd` — `feat(bifrost): implement O(1)-open detached history text posting index for Case 5` (Case 5 + lazy 64-term dictionary page CRC32C)
  6. `4d0bdf41ad` — `feat(bifrost): implement Case 6 restricted evidence, authorized stats isolation, and opt-in sensitive fields` (Case 6)
  7. `b2903fee9a` — `fix(bifrost): harden file-local index integrity, type-owned invariants, and metered bounds` (closes `FIND-006-7, 9, 10, 11, 13, 14` and 5-Why structural ownership fixes)
  8. `6ddd2ebe11` — `fix(bifrost): complete metered identity/text UTF-8, ChargedString candidates, and history acceptance controls` (closes `FIND-006-8, 12, 15`, removes task-numbered test identifiers, and makes allocation comparison pool deterministic)
- **Acceptance review history (reported separately from behavioral verification):**
  - **Cases 1–4:** `ACCEPTANCE_READY` prior to implementation ([task-006-acceptance-02/verdict.md](../review/task-006-acceptance-02/verdict.md), TDD `NOT_APPLICABLE`).
  - **Cases 5–6 (late independent acceptance disclosed):** Prior pre-implementation acceptance review (`review-cases56-acceptance-01`, `ACCEPTANCE_FIX_REQUIRED`) cleared Case 5 and identified one Case 6 scenario gap (Alpha/Beta/Gamma authorized `FieldStats` isolation on shared postings). That Case 6 scoring control and `## Hot-path complexity and integrity controls` were added to this task file and `design/notes.md` before the clean-sheet Case 5 and Case 6 re-implementations, and independent integrated candidate review confirmed late acceptance for Cases 5–6 as `ACCEPTANCE_READY` at scenario level (TDD `NOT_APPLICABLE`).
- **Cases 1–2 selectors (`crates/vala/vala-bifrost-redux/src/vortex/text/{detached_acceptance.rs,detached_regressions.rs,analyzer.rs}`):**
  - `vortex::text::acceptance::detached_acceptance::detached_find_and_count_matches_exact_with_selective_reads` — PASS
  - `vortex::text::acceptance::detached_acceptance::detached_scoring_corruption_and_bounded_work_recovery` — PASS
  - `vortex::text::acceptance::detached_acceptance::detached_open_and_sparse_evaluation_complexity_controls` — PASS
  - `vortex::text::acceptance::detached_acceptance::detached_sparse_deferred_field_stats_and_error_recovery` — PASS
  - `vortex::text::acceptance::detached_acceptance::cold_detached_text_open_performs_zero_heap_allocations` — PASS
  - `vortex::text::acceptance::detached_acceptance::header_nulls_and_offset_table_integrity_and_bounded_crc_controls` — PASS
  - `vortex::text::acceptance::detached_acceptance::variable_length_crc_and_dictionary_key_utf8_observe_cumulative_and_large_cancellation` — PASS
  - `vortex::text::acceptance::detached_regressions::detached_dictionary_page_crc32c_detects_bitflip_and_isolates_pages` — PASS
  - `vortex::text::acceptance::detached_regressions::detached_dictionary_rejects_duplicate_reversed_and_invalid_utf8_keys` — PASS
  - `vortex::text::acceptance::detached_regressions::detached_phrase_rejects_impossible_position_below_global_max` — PASS
  - `vortex::text::acceptance::detached_regressions::detached_posting_reader_rejects_null_row_id` — PASS
  - `vortex::text::acceptance::detached_regressions::detached_prefix_expansion_enforces_terms_work_bound` — PASS
  - `vortex::text::analyzer::tests::zero_alloc_fold_char_root_matches_icu_full_case_folding` — PASS
- **Cases 3–4 selectors (`crates/vala/vala-bifrost-redux/src/vortex/identity/{acceptance.rs,regressions.rs}`):**
  - `vortex::identity::acceptance::locate_trace_across_two_hours_with_last_byte_parity_and_metadata_only_reads` — PASS
  - `vortex::identity::acceptance::follow_direct_links_and_midnight_conversations_with_visibility_first_and_work_bounds` — PASS
  - `vortex::identity::acceptance::binding_field_id_rename_and_all_null_column_semantics` — PASS
  - `vortex::identity::acceptance::dense_and_large_repeated_traversal_work_limits_and_metadata_admission` — PASS
  - `vortex::identity::acceptance::detached_handoff_avoids_copying` — PASS
  - `vortex::identity::acceptance::stamped_exact_miss_avoids_schema_scratch` — PASS
  - `vortex::identity::acceptance::memory_admission_bounds_live_bloom_allocations` — PASS
  - `vortex::identity::acceptance::memory_admission_bounds_live_metadata_allocations` — PASS
  - `vortex::identity::acceptance::memory_admission_bounds_decoded_json_body_allocations` — PASS
  - `vortex::identity::acceptance::hit_count_does_not_add_per_hit_polling_with_spare_capacity` — PASS
  - `vortex::identity::regressions::open_complexity_and_allocations_are_constant_across_directory_sizes` — PASS
  - `vortex::identity::regressions::missing_and_present_lookups_probe_only_logarithmic_pages_and_single_bloom_page` — PASS
  - `vortex::identity::regressions::lazy_page_corruption_fails_consumed_and_tolerates_untouched_pages` — PASS
  - `vortex::identity::regressions::oversized_metadata_rejects_before_crc_in_constant_time` — PASS
  - `vortex::identity::regressions::multipage_variable_length_conversation_id_boundary_lookups` — PASS
  - `vortex::identity::regressions::encoding_and_negative_lookup_many_meter_work_units_under_cancellation` — PASS
  - `vortex::identity::regressions::corrupt_directory_offset_table_and_bounded_crc_cancellation` — PASS
  - `vortex::identity::regressions::directory_crc_and_utf8_key_validation_cancel_across_64kib_boundary` — PASS
  - `vortex::identity::regressions::decoded_singleton_json_objects_bounded_within_admitted_grant` — PASS
  - `vortex::identity::regressions::disabled_and_enabled_identity_diagnostics_observe_real_work_units` — PASS
- **Case 5 selectors (`crates/vala/vala-bifrost-redux/src/vortex/variant/history/postings_acceptance.rs`):**
  - `vortex::variant::history::postings_acceptance::repeated_prompt_prefix_tree_reverse_map_and_fixed_tokens` — PASS
  - `vortex::variant::history::postings_acceptance::detached_postings_match_canonical_rank_filter_and_excerpt_parity` — PASS
  - `vortex::variant::history::postings_acceptance::detached_open_complexity_selective_reads_and_page_corruption` — PASS
  - `vortex::variant::history::postings_acceptance::budget_refusal_cancellation_dense_endpoints_and_canonical_fallback` — PASS
  - `vortex::variant::history::postings_acceptance::cross_page_multibyte_role_and_excerpt_over_64kib_succeed_with_bounded_checks` — PASS
  - `vortex::variant::history::postings_acceptance::shared_sensitive_scope_discovery_scales_with_represented_scopes_not_ordinary_regions` — PASS
- **Case 6 selectors (`crates/vala/vala-bifrost-redux/src/vortex/variant/history/{sensitive_acceptance.rs,sensitive.rs}`):**
  - `vortex::variant::history::sensitive_acceptance::occurrence_restrictions_and_cross_part_rejection` — PASS
  - `vortex::variant::history::sensitive_acceptance::authorized_field_stats_isolation_without_posting_duplication` — PASS
  - `vortex::variant::history::sensitive_acceptance::sensitive_fields_opt_in_shapes_sibling_identity_and_exclusions` — PASS
  - `vortex::variant::history::sensitive_acceptance::sensitive_open_complexity_metering_corruption_and_refusal` — PASS
  - `vortex::variant::history::sensitive_acceptance::sibling_array_tie_order_preserved_with_hidden_row_present_or_absent` — PASS
  - `vortex::variant::history::sensitive_acceptance::identical_text_shared_across_ordinary_and_standalone_without_double_analysis` — PASS
  - `vortex::variant::history::sensitive_acceptance::bounded_json_string_unescape_and_native_role_metering_cancellation` — PASS
  - `vortex::variant::history::sensitive_acceptance::shared_table_growth_raw_escape_metering_and_emission_cancellation` — PASS
  - `vortex::variant::history::sensitive::tests::unescape_raw_metered_enforces_raw_byte_budget_and_output_parity` — PASS
- **Commands executed on `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`:**
  1. `PAGER=cat mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text::(acceptance::detached_|analyzer::tests::zero_alloc_)|identity::(acceptance|regressions)::|variant::history::(postings_acceptance|sensitive_acceptance|sensitive::tests)::)/)' --no-capture` — `48 tests run: 48 passed, 2009 skipped` (run ID `9eec27fe-6334-455b-9a13-390402375df2`, 1.655s)
  2. `PAGER=cat mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|identity|bloom|variant::history)::|tables::traces::|vortex::tests::/)' --no-capture` — `210 tests run: 210 passed, 1847 skipped` (run ID `b1315b7a-da4c-4498-a33e-179152d036f6`, 14.220s; includes extracted `vortex::tests::*`)
  3. `mise run fmt:check` — exit 0
  4. `mise run lints` — exit 0 (`--workspace --all-features --all-targets -- -D warnings` and `-p wyrd-server --bin wyrd-server -- -D warnings`)
  5. `mise exec -- cargo doc --no-deps --document-private-items -p vala-bifrost-redux` — exit 0 (0 warnings in new/changed items)
  6. `mise exec -- git diff --check a90a6e71888a05543da10dd83d91fe22a952835d..HEAD -- crates/` — exit 0
  7. Line-count check across every `.rs` file in `crates/vala/vala-bifrost-redux/src/vortex` and `src/tables/traces` (including touched `vortex/mod.rs` split to `2,469` lines + `vortex/tests.rs`): max `2,490 / 2,500` lines (`history/format.rs` 2,490; `vortex/mod.rs` 2,469; `identity/acceptance.rs` 2,429; `sensitive_acceptance.rs` 2,414; `history/archive.rs` 2,157; `detached_acceptance.rs` 2,150; `postings.rs` 2,146; note `mise run lint:bifrost:file-lines` currently fails only on the user's concurrent external sibling `wyrd-vortex` fork checkout revision mismatch, which is outside this worktree).
- **Non-goals preserved:** No production registration, no catalog reads, no Oracle SQL integration, no managed schema or WAL changes, no wire contract changes, and no timing benchmarks run.
