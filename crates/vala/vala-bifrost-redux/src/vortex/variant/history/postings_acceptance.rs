//! Acceptance journeys and functional complexity controls for detached history
//! postings (`EncodedHistoryText` / `ReopenedHistoryTextIndex`).

use std::collections::BTreeSet;
use std::ops::Range;
use std::time::{Duration, Instant};

use arrow::record_batch::RecordBatch;
use tokio_util::sync::CancellationToken;

use super::archive::UnrelatedColumns;
use super::postings::{
    EncodedHistoryText, HistoryTextOptIn, HistoryTextSection, ReopenedHistoryTextIndex,
};
use super::search::{CandidateError, Field, Mode, PartKind, SearchRequest};
use super::search_acceptance::{Won, won};
use super::search_controls::{
    Form, assert_admitted_before_growth, encode as encode_region_form, history, message, observed,
    project, read_work, row, text_part, text_work, tool_part,
};
use super::{EncodedHistory, HistoryWork, ReopenedHistory};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::tables::traces::default_span_history_binding;
use crate::vortex::text::{
    FieldStats, Predicate, PreparedText, SearchError, TextWork, WorkUnit,
    exercise_diagnostic_operations_for_test, observe_diagnostic_operations_for_test,
};

/// Builds a canonical repeated-prompt batch (`AB`, `ABC`, `ABD`, `BD`, `ABB`, `ABBB`,
/// internal endpoints, retries, and mixed roles/tool parts) with optional extra retries at fixed
/// unique text.
fn repeated_prompt_batch(extra_retries: usize) -> RecordBatch {
    let a = message(Some("system"), vec![text_part("alpha common prompt")]);
    let b = message(Some("user"), vec![text_part("bravo shared context")]);
    let c = message(Some("assistant"), vec![text_part("charlie rare terminal")]);
    let d = message(Some("assistant"), vec![text_part("delta branch branch")]);
    let b_tool = message(
        Some("tool"),
        vec![tool_part(serde_json::json!([text_part(
            "bravo shared context"
        )]))],
    );

    let mut rows = vec![
        // Row 0: AB (internal endpoint on prefix B)
        row(0, Some(history(&[a.clone(), b.clone()])), None),
        // Row 1: ABC (rare final C)
        row(1, Some(history(&[a.clone(), b.clone(), c])), None),
        // Row 2: ABD
        row(2, Some(history(&[a.clone(), b.clone(), d.clone()])), None),
        // Row 3: BD (separate root B)
        row(3, Some(history(&[b.clone(), d])), None),
        // Row 4: ABB
        row(4, Some(history(&[a.clone(), b.clone(), b.clone()])), None),
        // Row 5: ABBB (3 distinct B positions inside one span)
        row(
            5,
            Some(history(&[a.clone(), b.clone(), b.clone(), b.clone()])),
            Some(history(&[b_tool])),
        ),
        // Row 6: retry of AB (same prefix, internal endpoint)
        row(6, Some(history(&[a.clone(), b.clone()])), None),
        // Row 7: retry of ABBB
        row(
            7,
            Some(history(&[a.clone(), b.clone(), b.clone(), b.clone()])),
            None,
        ),
    ];
    for extra in 0..extra_retries {
        let span_idx = 8 + extra;
        rows.push(row(
            span_idx,
            Some(history(&[a.clone(), b.clone(), b.clone(), b.clone()])),
            None,
        ));
    }
    project(&rows)
}

/// Computes `FieldStats` strictly over distinct unique texts (`alpha`, `bravo`, `charlie`,
/// `delta`) for deterministic ranked parity tests.
///
/// # Panics
///
/// Panics if the fixed fixture stats fail `FieldStats::try_new`.
fn repeated_prompt_stats() -> FieldStats {
    FieldStats::try_new(
        4,
        12,
        &[
            ("alpha", 1),
            ("branch", 1),
            ("bravo", 1),
            ("charlie", 1),
            ("common", 1),
            ("context", 1),
            ("delta", 1),
            ("prompt", 1),
            ("rare", 1),
            ("shared", 1),
            ("terminal", 1),
        ],
    )
    .expect("valid field stats")
}

/// Canonical A1 pre-reduction occurrence key for multiset comparison.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OccKey {
    /// Original batch row index.
    pub(super) row: usize,
    /// Attribute field name.
    pub(super) field: &'static str,
    /// Optional message role.
    pub(super) role: Option<String>,
    /// Part kind name.
    pub(super) kind: &'static str,
    /// Zero-based message ordinal.
    pub(super) message: usize,
    /// Zero-based part ordinal.
    pub(super) part: usize,
    /// First positive match byte range in decoded text.
    pub(super) range: Option<(usize, usize)>,
}

/// Runs the independent canonical A1 (`occurrences.rs`) walk over canonical `batch` input + exact
/// predicate filter and collects `(visible_span_membership, occurrence_multiset)` before A2 reduction.
///
/// # Panics
///
/// Panics if canonical encoding, occurrence streaming, or exact text evaluation fails.
pub(super) fn canonical_a1_oracle(
    batch: &RecordBatch,
    visible: Option<&[bool]>,
    field: Field,
    roles: &[&str],
    kinds: &[PartKind],
    predicate: Predicate<'_>,
    token: &CancellationToken,
) -> (BTreeSet<usize>, Vec<OccKey>) {
    let canonical_region = encode_region_form(batch, Form::Fallback, token);
    let mut hwork = read_work(token);
    let mut twork = text_work(64 << 20, token);
    let wanted_field = match field {
        Field::Input => "gen_ai.input.messages",
        Field::Output => "gen_ai.output.messages",
        Field::SystemInstructions => "gen_ai.system_instructions",
        Field::ToolCallArguments => "gen_ai.tool.call.arguments",
        Field::ToolCallResult => "gen_ai.tool.call.result",
        Field::RetrievalDocuments => "gen_ai.retrieval.documents",
    };
    let mut items = Vec::new();
    for occ in canonical_region
        .occurrences(&mut hwork)
        .expect("canonical A1 walk")
    {
        let occ = occ.expect("occurrence");
        if occ.field != wanted_field {
            continue;
        }
        if let Some(vis) = visible
            && !vis[occ.row]
        {
            continue;
        }
        let kind_ok = if kinds.is_empty() {
            occ.kind == "text"
        } else {
            kinds.iter().any(|k| match k {
                PartKind::Text => occ.kind == "text",
                PartKind::ToolResponse => occ.kind == "tool_call_response",
            })
        };
        if !kind_ok {
            continue;
        }
        if !roles.is_empty() && !occ.role.is_some_and(|r| roles.contains(&r)) {
            continue;
        }
        items.push((
            occ.row,
            occ.field,
            occ.role.map(str::to_owned),
            occ.kind,
            occ.message,
            occ.part,
            occ.text.to_owned(),
        ));
    }
    let prepared = PreparedText::prepare(predicate, false, &mut twork).expect("prepare");
    let texts: Vec<&str> = items.iter().map(|i| i.6.as_str()).collect();
    let answer = prepared
        .bind_strs(&texts)
        .expect("bind")
        .exact(None, &mut twork)
        .expect("exact");
    let mut membership = BTreeSet::new();
    let mut multiset = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if answer.truth()[idx] == Some(true) {
            membership.insert(item.0);
            let range = answer.source_ranges(idx).first().map(|r| (r.start, r.end));
            multiset.push(OccKey {
                row: item.0,
                field: item.1,
                role: item.2.clone(),
                kind: item.3,
                message: item.4,
                part: item.5,
                range,
            });
        }
    }
    multiset.sort();
    (membership, multiset)
}

/// Proves structural reverse mapping reuses the prefix tree across
/// retries, deduplicates repeated prefix occurrences, and holds analyzed token
/// and byte counts strictly fixed across additional retries.
///
/// # Panics
///
/// Panics if prefix-tree sharing, occurrence spans, or fixed token/byte bounds regress.
#[test]
fn repeated_prompt_prefix_tree_reverse_map_and_fixed_tokens() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let batch_small = repeated_prompt_batch(0);
    let batch_retries = repeated_prompt_batch(48);

    let encode_and_inspect = |batch: &RecordBatch| {
        let mut hwork = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
        let archive = EncodedHistory::encode(batch, &binding, &mut hwork).expect("encode archive");
        let raw_history = archive.into_raw_bytes();
        let reopened_history =
            ReopenedHistory::open(&raw_history, &binding, &mut hwork).expect("reopen history");
        assert_eq!(reopened_history.region_count(), 1);
        assert_eq!(reopened_history.canonical_count(), 0);

        let mut twork = text_work(64 << 20, &token);
        let index = EncodedHistoryText::encode(&reopened_history, &mut hwork, &mut twork)
            .expect("encode postings");
        let obs = observed(&twork).clone();
        assert_admitted_before_growth(&obs);
        (raw_history, index.into_raw_bytes(), obs)
    };

    let (raw_hist_small, raw_idx_small, obs_small) = encode_and_inspect(&batch_small);
    let (raw_hist_retries, _raw_idx_retries, obs_retries) = encode_and_inspect(&batch_retries);

    // Increasing retries at fixed unique text within the region keeps analyzed token count,
    // bytes, and unique rows strictly fixed while logical occurrences scale linearly.
    assert!(obs_small.analyzed_tokens > 0);
    assert_eq!(obs_small.analyzed_tokens, obs_retries.analyzed_tokens);
    assert_eq!(obs_small.analyzed_bytes, obs_retries.analyzed_bytes);
    assert_eq!(obs_small.analyzed_rows, obs_retries.analyzed_rows);

    let mut h_count = read_work(&token);
    let reopened_small =
        ReopenedHistory::open(&raw_hist_small, &binding, &mut h_count).expect("reopen small");
    let reopened_retries =
        ReopenedHistory::open(&raw_hist_retries, &binding, &mut h_count).expect("reopen retries");
    let logical_occs_small = reopened_small.occurrences(&mut h_count).unwrap().count();
    let logical_occs_retries = reopened_retries.occurrences(&mut h_count).unwrap().count();
    assert_eq!(logical_occs_retries - logical_occs_small, 48 * 4);

    // Drop all builders and inspect reopened archive + reverse map directly for B and rare final C.
    let mut hwork = read_work(&token);
    let reopened =
        ReopenedHistory::open(&raw_hist_small, &binding, &mut hwork).expect("reopen history");
    let mut open_work = text_work(64 << 20, &token);
    let idx = ReopenedHistoryTextIndex::open_archive(
        &raw_idx_small,
        &binding,
        reopened.containing_field_id(),
        &mut open_work,
    )
    .expect("reopen index");

    let dir = idx.region_dir_entry(0, &mut open_work).expect("dir 0");
    // Only 4 distinct texts (A, B, C, D — Output B tool text shares slot B!).
    assert_eq!(dir.slot_count, 4);

    let text_idx = idx
        .open_region_text_index(&dir, &mut open_work)
        .expect("open region text index");
    let prep_b =
        PreparedText::prepare(Predicate::Token("bravo"), false, &mut open_work).expect("prep B");
    let prep_c =
        PreparedText::prepare(Predicate::Token("charlie"), false, &mut open_work).expect("prep C");
    let matches_b = text_idx
        .evaluate_sparse(&prep_b, None, true, &mut open_work, |_, _| Ok(true))
        .expect("eval B");
    let matches_c = text_idx
        .evaluate_sparse(&prep_c, None, true, &mut open_work, |_, _| Ok(true))
        .expect("eval C");

    assert_eq!(matches_b.len(), 1);
    assert_eq!(matches_c.len(), 1);

    // Inspect reverse mapping for C: 1 structural occurrence whose [ep_lo, ep_hi) covers row 1 only.
    let span_c = idx
        .slot_span(
            dir.slot_start,
            dir.slot_count,
            matches_c[0].slot,
            &mut open_work,
        )
        .expect("span C");
    assert_eq!(span_c.occ_len, 1);
    let mut c_rows = Vec::new();
    idx.visit_slot_occurrences(&dir, span_c, &mut open_work, |open_work, occ| {
        let interval = idx.node_interval(&dir, occ.node_id, open_work)?;
        idx.visit_node_endpoints(&dir, interval, open_work, |_, ep| {
            c_rows.push((ep.row, ep.field));
            Ok(true)
        })?;
        Ok(true)
    })
    .expect("visit C");
    assert_eq!(c_rows.len(), 1);
    assert_eq!(c_rows[0].0, 1);

    // Inspect reverse mapping for B: default index excludes Output tool B (4 structural nodes:
    // AB's internal B, ABB's B2, ABBB's B3, BD's root B); opt-in nested_tool_response includes
    // all 5 nodes WITHOUT repeating rows/retries per occurrence.
    let span_b = idx
        .slot_span(
            dir.slot_start,
            dir.slot_count,
            matches_b[0].slot,
            &mut open_work,
        )
        .expect("span B");
    assert_eq!(span_b.occ_len, 4);

    let mut opt_twork = text_work(64 << 20, &token);
    let opt_index = EncodedHistoryText::encode_with(
        &reopened,
        HistoryTextOptIn::none().with_nested_tool_response(true),
        &mut hwork,
        &mut opt_twork,
    )
    .expect("encode opt-in postings");
    let opt_raw = opt_index.into_raw_bytes();
    let opt_idx = ReopenedHistoryTextIndex::open_archive(
        &opt_raw,
        &binding,
        reopened.containing_field_id(),
        &mut open_work,
    )
    .expect("open opt-in idx");
    let opt_dir = opt_idx
        .region_dir_entry(0, &mut open_work)
        .expect("opt dir");
    let opt_text_idx = opt_idx
        .open_region_text_index(&opt_dir, &mut open_work)
        .expect("open opt region text");
    let opt_matches_b = opt_text_idx
        .evaluate_sparse(&prep_b, None, true, &mut open_work, |_, _| Ok(true))
        .expect("eval opt B");
    assert_eq!(opt_matches_b.len(), 1);
    let opt_span_b = opt_idx
        .slot_span(
            opt_dir.slot_start,
            opt_dir.slot_count,
            opt_matches_b[0].slot,
            &mut open_work,
        )
        .expect("opt span B");
    assert_eq!(opt_span_b.occ_len, 5);

    let mut total_b_eps = 0usize;
    let mut saw_internal_ab_interval = false;
    opt_idx
        .visit_slot_occurrences(&opt_dir, opt_span_b, &mut open_work, |open_work, occ| {
            let interval = opt_idx.node_interval(&opt_dir, occ.node_id, open_work)?;
            let mut rows_in_interval = BTreeSet::new();
            opt_idx.visit_node_endpoints(&opt_dir, interval, open_work, |_, ep| {
                rows_in_interval.insert(ep.row);
                total_b_eps += 1;
                Ok(true)
            })?;
            if interval.message == 1
                && rows_in_interval.contains(&0)
                && rows_in_interval.contains(&1)
            {
                assert!(rows_in_interval.contains(&6));
                assert!(rows_in_interval.contains(&5));
                assert!(rows_in_interval.contains(&7));
                saw_internal_ab_interval = true;
            }
            Ok(true)
        })
        .expect("visit opt B");
    assert!(saw_internal_ab_interval);
    assert!(total_b_eps > 8);
}

/// Proves parity against the independent canonical occurrence oracle and existing
/// canonical A2 history search across filter, phrase, boolean, visibility, role,
/// part-kind, BM25 ranking, and lazy single-part excerpt selection.
///
/// # Panics
///
/// Panics if any membership, multiset, rank score, tie-break, or excerpt differs.
#[test]
fn detached_postings_match_canonical_rank_filter_and_excerpt_parity() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let batch = repeated_prompt_batch(0);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let mut hwork = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let archive = EncodedHistory::encode(&batch, &binding, &mut hwork).expect("encode archive");
    let raw_archive = archive.into_raw_bytes();
    let reopened =
        ReopenedHistory::open(&raw_archive, &binding, &mut hwork).expect("reopen history");
    let mut twork = text_work(64 << 20, &token);
    let encoded_idx =
        EncodedHistoryText::encode(&reopened, &mut hwork, &mut twork).expect("encode index");
    let raw_idx = encoded_idx.into_raw_bytes();
    let idx = ReopenedHistoryTextIndex::open_archive(
        &raw_idx,
        &binding,
        reopened.containing_field_id(),
        &mut twork,
    )
    .expect("reopen index");

    // Partial visibility: hide row 6 (retry of AB) while keeping row 5 (ABBB) visible.
    let visible = vec![true, true, true, true, true, true, false, true];

    // 1. Pre-reduction A1 parity against independent canonical A1 (occurrences.rs) walk.
    let pred_b = Predicate::Token("bravo");
    let req_b_filter = SearchRequest {
        field: Field::Input,
        roles: &[],
        kinds: &[],
        mode: Mode::Filter(Predicate::Token("bravo")),
    };
    let expanded = idx
        .collect_visible_occurrences(
            &reopened,
            Some(&visible),
            req_b_filter,
            &mut hwork,
            &mut twork,
        )
        .expect("collect visible occurrences");

    let span_membership: BTreeSet<usize> = expanded.iter().map(|o| o.row).collect();
    let mut posted_multiset: Vec<OccKey> = expanded
        .iter()
        .map(|o| {
            let role = idx
                .role_str(o.role_base, o.role_count, o.role_id, &mut twork)
                .unwrap()
                .as_str()
                .map(str::to_owned);
            OccKey {
                row: o.row,
                field: "gen_ai.input.messages",
                role,
                kind: match o.kind {
                    PartKind::Text => "text",
                    PartKind::ToolResponse => "tool_call_response",
                },
                message: o.message,
                part: o.part,
                range: o.range,
            }
        })
        .collect();
    posted_multiset.sort();

    let (oracle_membership, oracle_multiset) = canonical_a1_oracle(
        &batch,
        Some(&visible),
        Field::Input,
        &[],
        &[],
        pred_b,
        &token,
    );
    assert_eq!(span_membership, oracle_membership);
    assert_eq!(posted_multiset, oracle_multiset);
    assert!(span_membership.contains(&5));
    let abbb_b_msgs: Vec<usize> = expanded
        .iter()
        .filter(|o| o.row == 5)
        .map(|o| o.message)
        .collect();
    assert_eq!(abbb_b_msgs, vec![1, 2, 3]);

    // 2. A2 parity across Filter, Rank, Role-filter, Output ToolResponse, and Literal against
    // HistoryRegion::search(Form::Fallback) on canonical input with identical stats.
    let canonical_region = encode_region_form(&batch, Form::Fallback, &token);
    let stats = repeated_prompt_stats();

    let run_pair = |field: Field,
                    roles: &'static [&'static str],
                    kinds: &'static [PartKind],
                    token_opt: Option<&'static str>,
                    use_stats: Option<&FieldStats>,
                    lit: &'static str|
     -> (Vec<Won>, Vec<Won>) {
        let build_mode = || match (token_opt, use_stats) {
            (Some(tok), Some(s)) => Mode::Rank(Predicate::Token(tok), s),
            (Some(tok), None) => Mode::Filter(Predicate::Token(tok)),
            (None, _) => Mode::Literal(lit),
        };
        let mut h1 = read_work(&token);
        let mut t1 = text_work(64 << 20, &token);
        let c_posted = idx
            .search_history(
                &reopened,
                &unrelated,
                None,
                SearchRequest {
                    field,
                    roles,
                    kinds,
                    mode: build_mode(),
                },
                &mut h1,
                &mut t1,
            )
            .expect("posted search");
        let won_posted = won(&c_posted);
        drop(c_posted);
        assert_eq!(t1.held_bytes(), 0);
        assert_eq!(h1.held_bytes(), 0);
        if use_stats.is_none() {
            let obs = observed(&t1);
            assert_eq!(obs.scored_candidates, 0);
            assert_eq!(obs.frequency_reads, 0);
            assert_eq!(obs.length_reads, 0);
        }

        let mut h2 = read_work(&token);
        let mut t2 = text_work(64 << 20, &token);
        let c_exact = canonical_region
            .search(
                SearchRequest {
                    field,
                    roles,
                    kinds,
                    mode: build_mode(),
                },
                &mut h2,
                &mut t2,
            )
            .expect("canonical A2 search");
        (won_posted, won(&c_exact))
    };

    let (p_b_filter, e_b_filter) = run_pair(Field::Input, &[], &[], Some("bravo"), None, "");
    assert_eq!(p_b_filter, e_b_filter);

    let (p_b_rank, e_b_rank) = run_pair(Field::Input, &[], &[], Some("bravo"), Some(&stats), "");
    assert_eq!(p_b_rank, e_b_rank);
    assert!(p_b_rank.iter().all(|w| w.score.is_some()));

    let (p_c_rank, e_c_rank) = run_pair(Field::Input, &[], &[], Some("charlie"), Some(&stats), "");
    assert_eq!(p_c_rank, e_c_rank);
    assert_eq!(p_c_rank.len(), 1);

    let (p_tool, e_tool) = run_pair(
        Field::Output,
        &["tool"],
        &[PartKind::ToolResponse],
        Some("bravo"),
        None,
        "",
    );
    assert_eq!(p_tool, e_tool);
    assert_eq!(p_tool.len(), 1);
    assert_eq!(p_tool[0].kind, PartKind::ToolResponse);

    let (p_lit, e_lit) = run_pair(Field::Input, &[], &[], None, None, "rare terminal");
    assert_eq!(p_lit, e_lit);

    // 3. Deferred FieldStats: rank Any(["charlie", "xray"]) when "xray" exists ONLY in Output.
    let xray_batch = project(&[
        row(
            0,
            Some(history(&[message(
                Some("user"),
                vec![text_part("charlie rare terminal")],
            )])),
            None,
        ),
        row(
            1,
            None,
            Some(history(&[message(
                Some("assistant"),
                vec![text_part("xray output only")],
            )])),
        ),
    ]);
    let xray_unrelated = UnrelatedColumns::from_batch_without(&xray_batch, &binding).unwrap();
    let xray_arch = EncodedHistory::encode(&xray_batch, &binding, &mut hwork)
        .unwrap()
        .into_raw_bytes();
    let xray_reopened = ReopenedHistory::open(&xray_arch, &binding, &mut hwork).unwrap();
    let xray_idx_bytes = EncodedHistoryText::encode(&xray_reopened, &mut hwork, &mut twork)
        .unwrap()
        .into_raw_bytes();
    let xray_idx = ReopenedHistoryTextIndex::open_archive(
        &xray_idx_bytes,
        &binding,
        xray_reopened.containing_field_id(),
        &mut twork,
    )
    .unwrap();
    let charlie_only_stats =
        FieldStats::try_new(1, 3, &[("charlie", 1), ("rare", 1), ("terminal", 1)]).unwrap();
    let ranked = xray_idx
        .search_history(
            &xray_reopened,
            &xray_unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(Predicate::Any(&["charlie", "xray"], 1), &charlie_only_stats),
            },
            &mut hwork,
            &mut twork,
        )
        .expect("deferred FieldStats skips output-only xray");
    assert_eq!(ranked.len(), 1);

    // Omitting "charlie" (eligible visible match) MUST fail!
    let empty_stats = FieldStats::try_new(0, 0, &[]).unwrap();
    let err = xray_idx
        .search_history(
            &xray_reopened,
            &xray_unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(Predicate::Token("charlie"), &empty_stats),
            },
            &mut hwork,
            &mut twork,
        )
        .expect_err("missing stats for eligible match must fail");
    assert!(matches!(err, CandidateError::Search(_)));
}

/// Builds an archive split across many sealed regions (`>= min_regions`) placing rare final
/// `"charlie"` only in the final row/region.
///
/// # Panics
///
/// Panics if OTLP projection or history/text encoding fails.
fn multi_region_archive(
    row_count: usize,
    region_grant: usize,
    min_regions: usize,
) -> (RecordBatch, Vec<u8>, Vec<u8>) {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let mut rows = Vec::with_capacity(row_count);
    for i in 0..row_count {
        let msg = if i + 1 == row_count {
            format!("common prefix row{i} charlie")
        } else {
            format!("common prefix row{i} filler")
        };
        rows.push(row(
            i,
            Some(history(&[message(Some("user"), vec![text_part(&msg)])])),
            None,
        ));
    }
    let batch = project(&rows);
    let mut hwork = HistoryWork::observed_with(region_grant, 64 << 20, token.clone());
    let archive =
        EncodedHistory::encode(&batch, &binding, &mut hwork).expect("encode multi-region");
    let raw_archive = archive.into_raw_bytes();
    let mut read_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let reopened = ReopenedHistory::open(&raw_archive, &binding, &mut read_hw).expect("reopen");
    assert!(
        reopened.region_count() >= min_regions,
        "expected >= {min_regions} regions, got {}",
        reopened.region_count()
    );
    let mut twork = text_work(64 << 20, &token);
    let idx = EncodedHistoryText::encode(&reopened, &mut read_hw, &mut twork).expect("encode idx");
    (batch, raw_archive, idx.into_raw_bytes())
}

/// Proves O(1) index reopening, zero diagnostic operations when diagnostics are
/// disabled, zero reads on missing terms, selective reverse-page reads for rare
/// terms, and corruption isolation across paged sections (`> 128` regions).
///
/// # Panics
///
/// Panics if complexity bounds, disabled-diagnostics isolation, or CRC checks fail.
#[test]
fn detached_open_complexity_selective_reads_and_page_corruption() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    let (_b2, arch2, idx2) = multi_region_archive(2, 64 << 20, 1);
    let (b130, arch130, idx130) = multi_region_archive(260, 1_536, 129);

    // 1. O(1) open(): identical zero allocations and zero reads for 2 vs 260 rows / 129+ regions.
    let mut hwork = read_work(&token);
    let r2 = ReopenedHistory::open(&arch2, &binding, &mut hwork).unwrap();
    let r130 = ReopenedHistory::open(&arch130, &binding, &mut hwork).unwrap();
    assert!(r130.region_count() > 128);

    let mut t2 = text_work(64 << 20, &token);
    let (open_res2, allocs2) = count_thread_allocations(|| {
        ReopenedHistoryTextIndex::open_archive(&idx2, &binding, r2.containing_field_id(), &mut t2)
    });
    let opened2 = open_res2.unwrap();
    let obs2 = observed(&t2);
    assert_eq!(allocs2, 0);
    assert_eq!(obs2.admissions, 0);
    assert_eq!(obs2.growths, 0);
    assert_eq!(obs2.peak_bytes, 0);

    let mut t130 = text_work(64 << 20, &token);
    let (open_res130, allocs130) = count_thread_allocations(|| {
        ReopenedHistoryTextIndex::open_archive(
            &idx130,
            &binding,
            r130.containing_field_id(),
            &mut t130,
        )
    });
    let opened130 = open_res130.unwrap();
    let obs130 = observed(&t130);
    assert_eq!(allocs130, 0);
    assert_eq!(obs130.admissions, 0);
    assert_eq!(obs130.growths, 0);
    assert_eq!(obs130.peak_bytes, 0);
    assert_eq!(opened2.row_count(), 2);
    assert_eq!(opened130.row_count(), 260);

    // 2. Disabled diagnostics run cleanly with zero diagnostic primitives or extra allocations.
    let control_diag =
        observe_diagnostic_operations_for_test(exercise_diagnostic_operations_for_test);
    assert!(control_diag.updates > 0 && control_diag.locks > 0 && control_diag.clock_reads > 0);

    let unrelated130 = UnrelatedColumns::from_batch_without(&b130, &binding).unwrap();
    let token_req = |tok| SearchRequest {
        field: Field::Input,
        roles: &[],
        kinds: &[],
        mode: Mode::Filter(Predicate::Token(tok)),
    };
    let deterministic_pool = || {
        std::sync::Arc::new(datafusion::execution::memory_pool::FairSpillPool::new(
            64 << 20,
        )) as std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>
    };
    let mut enabled_tw = TextWork::new(
        deterministic_pool(),
        64 << 20,
        token.clone(),
        Instant::now() + Duration::from_secs(3600),
    )
    .with_observations();
    let mut enabled_res = None;
    let mut enabled_allocs = 0;
    let enabled_diag = observe_diagnostic_operations_for_test(|| {
        let (out, allocs) = count_thread_allocations(|| {
            opened130
                .search_history(
                    &r130,
                    &unrelated130,
                    None,
                    token_req("charlie"),
                    &mut hwork,
                    &mut enabled_tw,
                )
                .unwrap()
        });
        enabled_res = Some(out);
        enabled_allocs = allocs;
    });
    assert_eq!(enabled_res.unwrap().len(), 1);
    assert!(enabled_diag.updates > 0);
    let obs_enabled = observed(&enabled_tw);
    assert!(obs_enabled.history_slot_pages > 0 && obs_enabled.history_occurrences_expanded > 0);

    let mut disabled_tw = TextWork::new(
        deterministic_pool(),
        64 << 20,
        token.clone(),
        Instant::now() + Duration::from_secs(3600),
    );
    let mut disabled_res = None;
    let mut disabled_allocs = 0;
    let disabled_diag = observe_diagnostic_operations_for_test(|| {
        let (out, allocs) = count_thread_allocations(|| {
            opened130
                .search_history(
                    &r130,
                    &unrelated130,
                    None,
                    token_req("charlie"),
                    &mut hwork,
                    &mut disabled_tw,
                )
                .unwrap()
        });
        disabled_res = Some(out);
        disabled_allocs = allocs;
    });
    assert_eq!(disabled_res.unwrap().len(), 1);
    assert!(disabled_tw.observations().is_none());
    assert_eq!(
        (
            disabled_diag.updates,
            disabled_diag.locks,
            disabled_diag.clock_reads,
        ),
        (0, 0, 0)
    );
    assert!(disabled_allocs <= enabled_allocs);

    // 3. Missing term performs ZERO postings/positions/reverse-map reads and zero expansions.
    let mut t_miss = TextWork::new(
        deterministic_pool(),
        64 << 20,
        token.clone(),
        Instant::now() + Duration::from_secs(3600),
    )
    .with_observations();
    let mut miss_res = None;
    let mut miss_allocs = 0;
    let miss_diag = observe_diagnostic_operations_for_test(|| {
        let (out, allocs) = count_thread_allocations(|| {
            opened130
                .search_history(
                    &r130,
                    &unrelated130,
                    None,
                    token_req("nonexistentterm"),
                    &mut hwork,
                    &mut disabled_tw,
                )
                .unwrap()
        });
        miss_res = Some(out);
        miss_allocs = allocs;
    });
    assert!(miss_res.unwrap().is_empty());
    assert_eq!(
        (miss_diag.updates, miss_diag.locks, miss_diag.clock_reads),
        (0, 0, 0)
    );
    let (miss_res, enabled_miss_allocs) = count_thread_allocations(|| {
        opened130
            .search_history(
                &r130,
                &unrelated130,
                None,
                token_req("nonexistentterm"),
                &mut hwork,
                &mut t_miss,
            )
            .expect("missing term")
    });
    assert!(miss_allocs <= enabled_miss_allocs);
    assert!(miss_res.is_empty());
    let obs_miss = observed(&t_miss);
    assert_eq!(obs_miss.postings_read, 0);
    assert_eq!(obs_miss.positions_read, 0);
    assert_eq!(obs_miss.length_reads, 0);
    assert_eq!(obs_miss.frequency_reads, 0);
    assert_eq!(obs_miss.history_slot_pages, 0);
    assert_eq!(obs_miss.history_occ_pages, 0);
    assert_eq!(obs_miss.history_node_pages, 0);
    assert_eq!(obs_miss.history_endpoint_pages, 0);
    assert_eq!(obs_miss.history_role_pages, 0);
    assert_eq!(obs_miss.history_slot_expansions, 0);
    assert_eq!(obs_miss.history_occurrences_expanded, 0);
    assert_eq!(obs_miss.history_excerpt_reads, 0);

    // 4. Rare final C reads ONLY its matching slot, posting block, and required reverse pages.
    let mut t_rare = text_work(64 << 20, &token);
    let rare_res = opened130
        .search_history(
            &r130,
            &unrelated130,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("charlie")),
            },
            &mut hwork,
            &mut t_rare,
        )
        .expect("rare final C");
    assert_eq!(rare_res.len(), 1);
    let obs_rare = observed(&t_rare);
    assert_eq!(obs_rare.history_slot_expansions, 1);
    assert_eq!(obs_rare.history_occurrences_expanded, 1);
    assert_eq!(obs_rare.history_excerpt_reads, 1);
    assert_eq!(obs_rare.history_slot_pages, 2);
    assert_eq!(obs_rare.history_occ_pages, 2);
    assert_eq!(obs_rare.history_node_pages, 2);
    assert_eq!(obs_rare.history_endpoint_pages, 1);
    assert_eq!(obs_rare.postings_read, 1);

    // 5. Region-directory page corruption isolation (>128 regions -> 2 RegionDir pages):
    // corrupting page 1 leaves page 0 directory access intact while failing page 1 reads terminally.
    let enc_130 = EncodedHistoryText::encode(&r130, &mut hwork, &mut t130).unwrap();
    let dir_range = enc_130
        .section_range(HistoryTextSection::RegionDir)
        .expect("region dir range");
    let mut bad_dir = enc_130.into_raw_bytes();
    let dir_p0_bytes = 128 * 64 + 4;
    assert!(dir_range.len() > dir_p0_bytes + 8);
    bad_dir[dir_range.start + dir_p0_bytes + 1] ^= 0xff;

    let mut dir_tw = text_work(64 << 20, &token);
    let reopened_bad_dir = ReopenedHistoryTextIndex::open_archive(
        &bad_dir,
        &binding,
        r130.containing_field_id(),
        &mut dir_tw,
    )
    .expect("open does not read RegionDir pages");
    // Region 0 on page 0 stays readable and untouched.
    assert!(reopened_bad_dir.region_dir_entry(0, &mut dir_tw).is_ok());
    // Consuming Region 128 on corrupted page 1 (or running search_history) fails terminally.
    assert!(matches!(
        reopened_bad_dir.region_dir_entry(128, &mut dir_tw),
        Err(SearchError::Corrupt { .. })
    ));
    let fail_dir_search = reopened_bad_dir
        .search_history(
            &r130,
            &unrelated130,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("charlie")),
            },
            &mut hwork,
            &mut dir_tw,
        )
        .expect_err("consumed dir page 1 fails");
    assert!(matches!(
        fail_dir_search,
        CandidateError::Search(SearchError::Corrupt { .. })
    ));
    assert_eq!(dir_tw.held_bytes(), 0);

    // 6. Reverse-map SlotOccurrences page corruption isolation: corrupting page 1 does NOT break
    // a query consuming only page 0, while querying page 1 fails terminally with 0 held bytes.
    let mut many_rows = Vec::with_capacity(140);
    for i in 0..140 {
        let marker = if i == 0 {
            "pagezero uniquealpha".to_owned()
        } else if i == 139 {
            "pageone uniquebeta".to_owned()
        } else {
            format!("middle filler row{i}")
        };
        many_rows.push(row(
            i,
            Some(history(&[message(Some("user"), vec![text_part(&marker)])])),
            None,
        ));
    }
    let many_batch = project(&many_rows);
    let many_unrelated = UnrelatedColumns::from_batch_without(&many_batch, &binding).unwrap();
    let mut big_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let many_arch = EncodedHistory::encode(&many_batch, &binding, &mut big_hw)
        .unwrap()
        .into_raw_bytes();
    let many_reopened = ReopenedHistory::open(&many_arch, &binding, &mut big_hw).unwrap();
    assert_eq!(many_reopened.region_count(), 1);
    let mut enc_tw = text_work(64 << 20, &token);
    let many_enc = EncodedHistoryText::encode(&many_reopened, &mut big_hw, &mut enc_tw).unwrap();
    let occ_range: Range<usize> = many_enc
        .section_range(HistoryTextSection::SlotOccurrences)
        .expect("occ range");
    let mut corrupted = many_enc.into_raw_bytes();
    let page0_bytes = 128 * 21 + 4;
    assert!(occ_range.len() > page0_bytes + 8);
    corrupted[occ_range.start + page0_bytes + 1] ^= 0xff;

    let mut corrupt_tw = text_work(64 << 20, &token);
    let reopened_corrupt = ReopenedHistoryTextIndex::open_archive(
        &corrupted,
        &binding,
        many_reopened.containing_field_id(),
        &mut corrupt_tw,
    )
    .expect("open succeeds without reading corrupted page 1");
    let ok_p0 = reopened_corrupt
        .search_history(
            &many_reopened,
            &many_unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("uniquealpha")),
            },
            &mut hwork,
            &mut corrupt_tw,
        )
        .expect("unrelated page 0 query succeeds");
    assert_eq!(ok_p0.len(), 1);
    drop(ok_p0);
    let fail_p1 = reopened_corrupt
        .search_history(
            &many_reopened,
            &many_unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("uniquebeta")),
            },
            &mut hwork,
            &mut corrupt_tw,
        )
        .expect_err("consumed corrupted page 1 must fail");
    assert!(matches!(
        fail_p1,
        CandidateError::Search(SearchError::Corrupt { .. })
    ));
    assert_eq!(corrupt_tw.held_bytes(), 0);
}

/// Proves bounded-memory refusal, cancellation/deadline bounds (`<= 8,192`) inside
/// dense hidden endpoint scans, canonical fallback parity, and clean reservation release.
///
/// # Panics
///
/// Panics if budget refusal, interruption bounds, fallback parity, or held-byte release fails.
#[test]
fn budget_refusal_cancellation_dense_endpoints_and_canonical_fallback() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let batch = repeated_prompt_batch(0);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    // 1. Canonical fallback parity + literal fallback held_bytes == 0.
    let mut canon_hw = HistoryWork::observed_with(128, 64 << 20, token.clone());
    let canon_arch = EncodedHistory::encode(&batch, &binding, &mut canon_hw)
        .unwrap()
        .into_raw_bytes();
    let mut read_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let canon_reopened = ReopenedHistory::open(&canon_arch, &binding, &mut read_hw).unwrap();
    assert_eq!(canon_reopened.region_count(), 0);
    assert_eq!(canon_reopened.canonical_count(), batch.num_rows());

    let mut tw = text_work(64 << 20, &token);
    let canon_idx_bytes = EncodedHistoryText::encode(&canon_reopened, &mut read_hw, &mut tw)
        .expect("encode canonical fallback")
        .into_raw_bytes();
    let canon_idx = ReopenedHistoryTextIndex::open_archive(
        &canon_idx_bytes,
        &binding,
        canon_reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();
    assert!(canon_idx.has_canonical());
    let canon_hits = canon_idx
        .search_history(
            &canon_reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("charlie")),
            },
            &mut read_hw,
            &mut tw,
        )
        .unwrap();
    assert_eq!(canon_hits.len(), 1);
    drop(canon_hits);
    assert_eq!(tw.held_bytes(), 0);

    // Literal fallback must release all scratch and HistoryWork escapes on exit.
    let lit_hits = canon_idx
        .search_history(
            &canon_reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Literal("rare terminal"),
            },
            &mut read_hw,
            &mut tw,
        )
        .unwrap();
    assert_eq!(lit_hits.len(), 1);
    drop(lit_hits);
    assert_eq!(tw.held_bytes(), 0);
    assert_eq!(read_hw.held_bytes(), 0);

    // 2. Output budget refusal on encode_optional returns Ok(None) with 0 held bytes.
    let mut sealed_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let sealed_arch = EncodedHistory::encode(&batch, &binding, &mut sealed_hw)
        .unwrap()
        .into_raw_bytes();
    let sealed_reopened = ReopenedHistory::open(&sealed_arch, &binding, &mut read_hw).unwrap();

    let mut refused_tw = text_work(64 << 20, &token);
    refused_tw.refuse_next_output_reservation_for_test();
    let opt = EncodedHistoryText::encode_optional(&sealed_reopened, &mut read_hw, &mut refused_tw)
        .expect("encode_optional catches resource refusal");
    assert!(opt.is_none());
    assert_eq!(refused_tw.held_bytes(), 0);
    assert_admitted_before_growth(observed(&refused_tw));

    // Tiny scratch budget on required encode fails with Resource and 0 held bytes.
    let mut tiny_tw = text_work(128, &token);
    let err = EncodedHistoryText::encode(&sealed_reopened, &mut read_hw, &mut tiny_tw)
        .expect_err("tiny grant refuses");
    assert!(matches!(
        err,
        CandidateError::Search(SearchError::Resource { .. })
    ));
    assert_eq!(tiny_tw.held_bytes(), 0);

    // 3. Cancellation and deadline recovery inside dense hidden endpoint interval (> 8,192 rows).
    let shared_msg = message(Some("user"), vec![text_part("densehidden shared")]);
    let dense_rows: Vec<_> = (0..9_000)
        .map(|i| row(i, Some(history(std::slice::from_ref(&shared_msg))), None))
        .collect();
    let dense_batch = project(&dense_rows);
    let dense_unrelated = UnrelatedColumns::from_batch_without(&dense_batch, &binding).unwrap();
    let dense_arch = EncodedHistory::encode(&dense_batch, &binding, &mut sealed_hw)
        .unwrap()
        .into_raw_bytes();
    let dense_reopened = ReopenedHistory::open(&dense_arch, &binding, &mut read_hw).unwrap();
    let dense_idx_bytes = EncodedHistoryText::encode(&dense_reopened, &mut read_hw, &mut tw)
        .unwrap()
        .into_raw_bytes();
    let dense_idx = ReopenedHistoryTextIndex::open_archive(
        &dense_idx_bytes,
        &binding,
        dense_reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();
    let all_hidden = vec![false; dense_batch.num_rows()];

    for deadline in [false, true] {
        let loop_token = CancellationToken::new();
        let mut w = text_work(64 << 20, &loop_token);
        if deadline {
            w.expire_after_first_unit_for_test(WorkUnit::Postings);
        } else {
            w.cancel_after_first_unit_for_test(WorkUnit::Postings);
        }
        let err = dense_idx
            .search_history(
                &dense_reopened,
                &dense_unrelated,
                Some(&all_hidden),
                SearchRequest {
                    field: Field::Input,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("densehidden")),
                },
                &mut read_hw,
                &mut w,
            )
            .expect_err("dense hidden endpoints must stop at WorkUnit::Postings");
        if deadline {
            assert!(matches!(
                err,
                CandidateError::Search(SearchError::Deadline { .. })
            ));
        } else {
            assert!(matches!(
                err,
                CandidateError::Search(SearchError::Cancelled { .. })
            ));
        }
        let intervals = observed(&w).intervals_including_exit(WorkUnit::Postings);
        assert!(!intervals.is_empty());
        assert!(intervals.iter().all(|&d| d <= WorkUnit::Postings.limit()));
        assert_eq!(w.held_bytes(), 0);
    }

    // Standard entry cancellation + expired deadline + clean subsequent recovery.
    let idx_bytes = EncodedHistoryText::encode(&sealed_reopened, &mut read_hw, &mut tw)
        .unwrap()
        .into_raw_bytes();
    let idx = ReopenedHistoryTextIndex::open_archive(
        &idx_bytes,
        &binding,
        sealed_reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let mut cancel_tw = text_work(64 << 20, &cancelled);
    let cancel_err = idx
        .search_history(
            &sealed_reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("bravo")),
            },
            &mut read_hw,
            &mut cancel_tw,
        )
        .expect_err("cancelled");
    assert!(matches!(
        cancel_err,
        CandidateError::Search(SearchError::Cancelled { .. })
    ));
    assert_eq!(cancel_tw.held_bytes(), 0);

    let mut expired_tw = TextWork::new(
        crate::resources::bounded_memory_pool(64 << 20),
        64 << 20,
        CancellationToken::new(),
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("past deadline"),
    );
    let deadline_err = idx
        .search_history(
            &sealed_reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("bravo")),
            },
            &mut read_hw,
            &mut expired_tw,
        )
        .expect_err("expired deadline");
    assert!(matches!(
        deadline_err,
        CandidateError::Search(SearchError::Deadline { .. })
    ));
    assert_eq!(expired_tw.held_bytes(), 0);

    let recovered = idx
        .search_history(
            &sealed_reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("bravo")),
            },
            &mut read_hw,
            &mut tw,
        )
        .expect("subsequent search recovers");
    assert!(!recovered.is_empty());
}

/// Verifies successful end-to-end history indexing and search over a >64 KiB
/// cross-page role and a >64 KiB multi-byte excerpt where `'é'` (`0xC3 0xA9`)
/// straddles the 4,096-byte page boundary, preserving exact UTF-8 output and
/// bounded `InputBytes` checks across all pages.
///
/// # Panics
///
/// Panics if cross-page multi-byte UTF-8 roles or >64 KiB excerpts fail to
/// materialize identically or leak held reservations.
#[test]
fn cross_page_multibyte_role_and_excerpt_over_64kib_succeed_with_bounded_checks() {
    use super::sensitive_acceptance::{kv_str, otlp_span, project_otlp_spans};
    use wyrd_spec::vala::trace::attributes::GEN_AI_TOOL_CALL_ARGUMENTS;

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    // Subtract each token prefix's exact byte length from 4095 so `'é'` (`0xC3 0xA9`) literally
    // straddles the 4,096-byte page boundary (bytes 4095..4097), followed by enough ASCII bytes to
    // exceed 64 KiB.
    let big_role = format!("{}é{}", "r".repeat(4095), "b".repeat(66_000));
    let input_prefix = "multibytehit ";
    let big_input_text = format!(
        "{input_prefix}{}é{}",
        "x".repeat(4095 - input_prefix.len()),
        "y".repeat(66_000)
    );
    let sens_prefix = "multibytesens ";
    let big_sens_text = format!(
        "{sens_prefix}{}é{}",
        "s".repeat(4095 - sens_prefix.len()),
        "z".repeat(66_000)
    );
    assert_eq!(&big_role.as_bytes()[4095..4097], &[0xC3, 0xA9]);
    assert_eq!(&big_input_text.as_bytes()[4095..4097], &[0xC3, 0xA9]);
    assert_eq!(&big_sens_text.as_bytes()[4095..4097], &[0xC3, 0xA9]);
    let sens_json = format!(
        r#"[{{"role":"{big_role}","parts":[{{"type":"text","content":"{big_sens_text}"}}]}}]"#
    );

    let batch = project_otlp_spans(vec![otlp_span(
        0,
        vec![
            kv_str(
                super::search_controls::INPUT,
                &history(&[message(Some(&big_role), vec![text_part(&big_input_text)])]),
            ),
            kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &sens_json),
        ],
    )]);

    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .expect("encode history")
        .into_raw_bytes();
    let mut read_hw = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut read_hw).expect("reopen");
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let mut enc_tw = text_work(64 << 20, &token);
    let encoded_idx = EncodedHistoryText::encode_with(
        &reopened,
        HistoryTextOptIn::all(),
        &mut read_hw,
        &mut enc_tw,
    )
    .expect("encode text index");
    let role_bytes_range = encoded_idx
        .section_range(HistoryTextSection::RoleBytes)
        .expect("role bytes range");
    let idx_bytes = encoded_idx.into_raw_bytes();
    assert_eq!(
        idx_bytes[role_bytes_range.start + 4095],
        0xC3,
        "serialized RoleBytes must place UTF-8 lead 0xC3 at end of page 0 (byte 4095)"
    );
    assert_eq!(
        idx_bytes[role_bytes_range.start + 4100],
        0xA9,
        "serialized RoleBytes must place continuation 0xA9 at start of page 1 (byte 4100 after page-0 CRC32C)"
    );
    let idx = ReopenedHistoryTextIndex::open_archive(
        &idx_bytes,
        &binding,
        reopened.containing_field_id(),
        &mut enc_tw,
    )
    .expect("open text index");

    let mut search_tw = text_work(64 << 20, &token);
    let input_res = idx
        .search_history(
            &reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[&big_role],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("multibytehit")),
            },
            &mut read_hw,
            &mut search_tw,
        )
        .expect("cross-page >64 KiB role & input excerpt succeed");
    let input_won = won(&input_res);
    assert_eq!(input_won.len(), 1);
    assert_eq!(input_won[0].role.as_deref(), Some(big_role.as_str()));
    assert_eq!(input_won[0].text, big_input_text);
    drop(input_res);

    let sens_res = idx
        .search_history(
            &reopened,
            &unrelated,
            None,
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[&big_role],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("multibytesens")),
            },
            &mut read_hw,
            &mut search_tw,
        )
        .expect("cross-page >64 KiB role & sensitive excerpt succeed");
    let sens_won = won(&sens_res);
    assert_eq!(sens_won.len(), 1);
    assert_eq!(sens_won[0].role.as_deref(), Some(big_role.as_str()));
    assert_eq!(sens_won[0].text, big_sens_text);
    drop(sens_res);

    let obs = observed(&search_tw);
    assert!(obs.completed_units(WorkUnit::InputBytes) > WorkUnit::InputBytes.limit());
    assert!(
        obs.intervals_including_exit(WorkUnit::InputBytes)
            .iter()
            .all(|&d| d <= WorkUnit::InputBytes.limit())
    );
    assert_eq!(search_tw.held_bytes(), 0);
    drop(reopened);
    assert_eq!(enc_tw.held_bytes(), 0);
    assert_eq!(read_hw.held_bytes(), 0);
}

/// Verifies that shared sensitive scope discovery visits only scopes represented in
/// `sensitive_shared_spans` rather than scanning every ordinary region in the archive.
///
/// # Panics
///
/// Panics if multi-region growth fails or causes shared-scope discovery to open unrelated ordinary
/// regions or grow `history_slot_pages` beyond O(represented_scopes * log S).
#[test]
fn shared_sensitive_scope_discovery_scales_with_represented_scopes_not_ordinary_regions() {
    use super::sensitive_acceptance::{kv_str, otlp_span, project_otlp_spans};
    use wyrd_spec::vala::trace::attributes::GEN_AI_TOOL_CALL_ARGUMENTS;

    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let make_row = |i: usize, with_shared: bool| {
        let mut kvs = vec![kv_str(
            super::search_controls::INPUT,
            &history(&[message(
                Some("user"),
                vec![text_part(&if with_shared {
                    format!("sharedscope needle {i:0400}")
                } else {
                    format!("ordonly r{i} {i:0400}")
                })],
            )]),
        )];
        if with_shared {
            kvs.push(kv_str(
                GEN_AI_TOOL_CALL_ARGUMENTS,
                &format!("sharedscope needle {i:0400}"),
            ));
        }
        otlp_span(i, kvs)
    };

    let probe_batch = project_otlp_spans(vec![make_row(0, true), make_row(1, false)]);
    let mut probe_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let _probe = EncodedHistory::encode(&probe_batch, &binding, &mut probe_hw).unwrap();
    let region_grant = probe_hw.observations().unwrap().peak_bytes + 512;

    let run = |row_count: usize| {
        let spans: Vec<_> = (0..row_count).map(|i| make_row(i, i == 0)).collect();
        let batch = project_otlp_spans(spans);
        let mut enc_hw = HistoryWork::observed_with(region_grant, 64 << 20, token.clone());
        let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
            .unwrap()
            .into_raw_bytes();
        let mut rh = read_work(&token);
        let reopened = ReopenedHistory::open(&arch, &binding, &mut rh).unwrap();
        let unrel = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();
        let regions = reopened.region_count();
        let mut enc_tw = text_work(64 << 20, &token);
        let wyhx = EncodedHistoryText::encode_with(
            &reopened,
            HistoryTextOptIn::all(),
            &mut rh,
            &mut enc_tw,
        )
        .unwrap()
        .into_raw_bytes();
        let idx = ReopenedHistoryTextIndex::open_archive(
            &wyhx,
            &binding,
            reopened.containing_field_id(),
            &mut enc_tw,
        )
        .unwrap();
        let mut s_tw = text_work(64 << 20, &token);
        let found = idx
            .search_history(
                &reopened,
                &unrel,
                None,
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("needle")),
                },
                &mut rh,
                &mut s_tw,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        let obs = observed(&s_tw);
        (
            regions,
            obs.history_text_index_opens,
            obs.history_slot_pages,
        )
    };

    let (small_regions, small_opens, small_pages) = run(8);
    let (large_regions, large_opens, large_pages) = run(128);
    assert!(small_regions >= 2 && large_regions >= small_regions * 8);
    assert_eq!(large_opens, small_opens);
    assert!(
        large_pages <= small_pages + 2,
        "shared scope discovery probed too many pages across {large_regions} ordinary regions: small={small_pages}, large={large_pages}"
    );
}
