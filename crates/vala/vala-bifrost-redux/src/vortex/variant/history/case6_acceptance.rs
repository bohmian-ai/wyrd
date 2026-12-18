//! Case 6 acceptance journeys and hot-path complexity controls for occurrence-level
//! restrictions, authorized `FieldStats`, opt-in trace-owner sensitive fields, storage shapes,
//! sibling identity, strict exclusions, and bounded `WorkUnit::InputBytes` metering.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use arrow::record_batch::RecordBatch;
use tokio_util::sync::CancellationToken;

use super::archive::UnrelatedColumns;
use super::binding::{HistoryBinding, SensitiveField, SensitiveFieldBinding};
use super::postings::{
    EncodedHistoryText, HistoryTextOptIn, HistoryTextRanges, HistoryTextSection,
    ReopenedHistoryTextIndex,
};
use super::postings_acceptance::canonical_a1_oracle;
use super::search::{CandidateError, Field, Mode, PartKind, SearchRequest};
use super::search_acceptance::won;
use super::search_controls::{
    Form, encode as encode_region_form, history, message, observed, project, read_work, row,
    span_id, text_part, text_work, tool_part, trace_id,
};
use super::{EncodedHistory, HistoryRegion, HistoryWork, ReopenedHistory};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::tables::traces::default_span_history_binding;
use crate::vortex::text::{
    FieldStats, Predicate, PreparedText, SearchError, TextWork, WorkUnit,
    observe_diagnostic_operations_for_test,
};

/// Helper projecting spans with arbitrary OTLP `KeyValue` attributes via the shipped trace owner.
///
/// # Panics
///
/// Panics if OTLP span projection fails, row count mismatches, or any span is rejected.
fn project_otlp_spans(spans: Vec<wyrd_tonic::otlp::trace::v1::Span>) -> RecordBatch {
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans};
    let source = ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans,
            ..Default::default()
        }],
        ..Default::default()
    };
    let count = source.scope_spans[0].spans.len();
    let (batch, outcome) =
        crate::tables::traces::project_resource_spans(&[source], None, 64 << 20).expect("proj");
    assert_eq!(batch.num_rows(), count);
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// Helper constructing an OTLP string `KeyValue`.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP string attribute.
fn kv_str(key: &str, value: &str) -> wyrd_tonic::otlp::common::v1::KeyValue {
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value::Value};
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(value.to_owned())),
        }),
    }
}

/// Helper constructing an OTLP bytes `KeyValue`.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP bytes attribute.
fn kv_bytes(key: &str, value: &[u8]) -> wyrd_tonic::otlp::common::v1::KeyValue {
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value::Value};
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::BytesValue(value.to_vec())),
        }),
    }
}

/// Helper constructing an OTLP `KvlistValue` `KeyValue`.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP key-value list attribute.
fn kv_map(
    key: &str,
    entries: Vec<wyrd_tonic::otlp::common::v1::KeyValue>,
) -> wyrd_tonic::otlp::common::v1::KeyValue {
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, KeyValueList, any_value::Value};
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::KvlistValue(KeyValueList { values: entries })),
        }),
    }
}

/// Helper constructing an OTLP `ArrayValue` of string values.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP string array attribute.
fn kv_str_array(key: &str, items: &[&str]) -> wyrd_tonic::otlp::common::v1::KeyValue {
    use wyrd_tonic::otlp::common::v1::{AnyValue, ArrayValue, KeyValue, any_value::Value};
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::ArrayValue(ArrayValue {
                values: items
                    .iter()
                    .map(|s| AnyValue {
                        value: Some(Value::StringValue((*s).to_owned())),
                    })
                    .collect(),
            })),
        }),
    }
}

/// Helper constructing an OTLP `ArrayValue` of `KvlistValue` objects.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP object array attribute.
fn kv_map_array(
    key: &str,
    items: Vec<Vec<wyrd_tonic::otlp::common::v1::KeyValue>>,
) -> wyrd_tonic::otlp::common::v1::KeyValue {
    use wyrd_tonic::otlp::common::v1::{
        AnyValue, ArrayValue, KeyValue, KeyValueList, any_value::Value,
    };
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(Value::ArrayValue(ArrayValue {
                values: items
                    .into_iter()
                    .map(|entries| AnyValue {
                        value: Some(Value::KvlistValue(KeyValueList { values: entries })),
                    })
                    .collect(),
            })),
        }),
    }
}

/// Helper constructing a trace `Span` from row id and OTLP attributes.
///
/// # Panics
///
/// Never panics: constructs an in-memory OTLP trace span.
fn otlp_span(
    n: usize,
    attributes: Vec<wyrd_tonic::otlp::common::v1::KeyValue>,
) -> wyrd_tonic::otlp::trace::v1::Span {
    wyrd_tonic::otlp::trace::v1::Span {
        trace_id: trace_id(0).to_vec(),
        span_id: span_id(n).to_vec(),
        name: "chat".to_owned(),
        kind: 3,
        start_time_unix_nano: 1_700_000_000_000_000_000,
        end_time_unix_nano: 1_700_000_000_000_000_500,
        attributes,
        ..Default::default()
    }
}

/// Proves Case 6 occurrence-level role, part-kind, and visibility restriction plus split
/// phrase and all-terms cross-part rejection on both exact and reopened posting paths.
///
/// # Panics
///
/// Panics if disallowed/hidden occurrences leak, nested tool responses lose `ToolResponse`
/// classification, split cross-part clauses match, or exact/reopened/canonical results differ.
#[test]
fn case6_occurrence_restrictions_and_cross_part_rejection() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    let batch = project(&[
        // Row 0 (visible): earlier disallowed "user" + later allowed "assistant".
        row(
            0,
            Some(history(&[
                message(Some("user"), vec![text_part("shared target phrase")]),
                message(Some("assistant"), vec![text_part("shared target phrase")]),
            ])),
            None,
        ),
        // Row 1 (visible): disallowed "user" only.
        row(
            1,
            Some(history(&[message(
                Some("user"),
                vec![text_part("shared target phrase")],
            )])),
            None,
        ),
        // Row 2 (hidden): allowed "assistant" role, must be excluded via visible[2] = false.
        row(
            2,
            Some(history(&[message(
                Some("assistant"),
                vec![text_part("shared target phrase")],
            )])),
            None,
        ),
        // Row 3 (visible): nested tool response with same text.
        row(
            3,
            Some(history(&[message(
                Some("tool"),
                vec![tool_part(serde_json::json!([text_part(
                    "shared target phrase"
                )]))],
            )])),
            None,
        ),
        // Row 4 (visible): split across two parts inside one message (must NOT match phrase or All).
        row(
            4,
            Some(history(&[message(
                Some("assistant"),
                vec![text_part("splitleft"), text_part("splitright")],
            )])),
            None,
        ),
        // Row 5 (visible): positive control together in one eligible part.
        row(
            5,
            Some(history(&[message(
                Some("assistant"),
                vec![text_part("splitleft splitright")],
            )])),
            None,
        ),
    ]);
    let visible = [true, true, false, true, true, true];
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .unwrap()
        .into_raw_bytes();
    let mut read_hw = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut read_hw).unwrap();

    let mut tw = text_work(64 << 20, &token);
    let default_bytes = EncodedHistoryText::encode(&reopened, &mut read_hw, &mut tw)
        .unwrap()
        .into_raw_bytes();
    let default_idx = ReopenedHistoryTextIndex::open_archive(
        &default_bytes,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();

    let opt_bytes = EncodedHistoryText::encode_with(
        &reopened,
        HistoryTextOptIn::none().with_nested_tool_response(true),
        &mut read_hw,
        &mut tw,
    )
    .unwrap()
    .into_raw_bytes();
    let opt_idx = ReopenedHistoryTextIndex::open_archive(
        &opt_bytes,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();

    let stats = FieldStats::try_new(
        2,
        5,
        &[
            ("shared", 1),
            ("target", 1),
            ("phrase", 1),
            ("splitleft", 1),
            ("splitright", 1),
        ],
    )
    .unwrap();

    // 1. Authorized role "assistant" selects ONLY Row 0's later message 1, part 0.
    let (oracle_mem, oracle_multi) = canonical_a1_oracle(
        &batch,
        Some(&visible),
        Field::Input,
        &["assistant"],
        &[],
        Predicate::Phrase("shared target phrase"),
        &token,
    );
    assert_eq!(oracle_mem, BTreeSet::from([0]));
    assert_eq!(oracle_multi.len(), 1);
    assert_eq!(oracle_multi[0].role.as_deref(), Some("assistant"));
    assert_eq!(oracle_multi[0].message, 1);
    assert_eq!(oracle_multi[0].part, 0);

    for idx in [&default_idx, &opt_idx] {
        let mut h = read_work(&token);
        let mut t = text_work(64 << 20, &token);
        let c = idx
            .search_history(
                &reopened,
                &unrelated,
                Some(&visible),
                SearchRequest {
                    field: Field::Input,
                    roles: &["assistant"],
                    kinds: &[],
                    mode: Mode::Rank(Predicate::Phrase("shared target phrase"), &stats),
                },
                &mut h,
                &mut t,
            )
            .unwrap();
        let w = won(&c);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].span, span_id(0));
        assert_eq!(w[0].role.as_deref(), Some("assistant"));
        assert_eq!(w[0].kind, PartKind::Text);
        assert_eq!(w[0].message, 1);
        assert_eq!(w[0].part, 0);
        assert!(observed(&t).postings_read > 0);
    }

    // Exact path on visible-projected region yields identical winner & score.
    let visible_region = encode_region_form(
        &project(&[row(
            0,
            Some(history(&[
                message(Some("user"), vec![text_part("shared target phrase")]),
                message(Some("assistant"), vec![text_part("shared target phrase")]),
            ])),
            None,
        )]),
        Form::Fallback,
        &token,
    );
    let mut eh = read_work(&token);
    let mut et = text_work(64 << 20, &token);
    let exact_c = visible_region
        .search(
            SearchRequest {
                field: Field::Input,
                roles: &["assistant"],
                kinds: &[],
                mode: Mode::Rank(Predicate::Phrase("shared target phrase"), &stats),
            },
            &mut eh,
            &mut et,
        )
        .unwrap();
    let ew = won(&exact_c);
    assert_eq!(ew.len(), 1);
    assert_eq!(ew[0].role.as_deref(), Some("assistant"));
    assert_eq!(ew[0].message, 1);
    assert_eq!(ew[0].part, 0);

    // 2. Nested tool_call_response retains ToolResponse classification on exact, default (0 postings),
    // and opt-in (posting reads > 0) paths.
    let mut dh = read_work(&token);
    let mut dt = text_work(64 << 20, &token);
    let default_tool = default_idx
        .search_history(
            &reopened,
            &unrelated,
            Some(&visible),
            SearchRequest {
                field: Field::Input,
                roles: &["tool"],
                kinds: &[PartKind::ToolResponse],
                mode: Mode::Rank(Predicate::Token("shared"), &stats),
            },
            &mut dh,
            &mut dt,
        )
        .unwrap();
    assert_eq!(observed(&dt).postings_read, 0);
    let dtw = won(&default_tool);
    assert_eq!(dtw.len(), 1);
    assert_eq!(dtw[0].span, span_id(3));
    assert_eq!(dtw[0].kind, PartKind::ToolResponse);

    let mut oh = read_work(&token);
    let mut ot = text_work(64 << 20, &token);
    let opt_tool = opt_idx
        .search_history(
            &reopened,
            &unrelated,
            Some(&visible),
            SearchRequest {
                field: Field::Input,
                roles: &["tool"],
                kinds: &[PartKind::ToolResponse],
                mode: Mode::Rank(Predicate::Token("shared"), &stats),
            },
            &mut oh,
            &mut ot,
        )
        .unwrap();
    assert!(observed(&ot).postings_read > 0);
    assert_eq!(won(&opt_tool), dtw);

    // 2b. Missing FieldStats on exact-fallback path releases both HistoryWork escapes and TextWork.
    let empty_stats = FieldStats::try_new(1, 1, &[]).unwrap();
    let mut dh_err = read_work(&token);
    let mut dt_err = text_work(64 << 20, &token);
    let fallback_err = default_idx
        .search_history(
            &reopened,
            &unrelated,
            Some(&visible),
            SearchRequest {
                field: Field::Input,
                roles: &["tool"],
                kinds: &[PartKind::ToolResponse],
                mode: Mode::Rank(Predicate::Token("shared"), &empty_stats),
            },
            &mut dh_err,
            &mut dt_err,
        )
        .expect_err("missing frequency on exact fallback must fail");
    assert!(matches!(fallback_err, CandidateError::Search(_)));
    assert_eq!(dh_err.held_bytes(), 0);
    assert_eq!(dt_err.held_bytes(), 0);

    // 3. Split Phrase AND split All must NOT match Row 4; positive Row 5 MUST match both.
    let canonical = encode_region_form(&batch, Form::Fallback, &token);
    for pred in [
        Predicate::Phrase("splitleft splitright"),
        Predicate::All(&["splitleft", "splitright"]),
    ] {
        let mut h1 = read_work(&token);
        let mut t1 = text_work(64 << 20, &token);
        let idx_res = default_idx
            .search_history(
                &reopened,
                &unrelated,
                Some(&visible),
                SearchRequest {
                    field: Field::Input,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(pred.clone()),
                },
                &mut h1,
                &mut t1,
            )
            .unwrap();
        let iw = won(&idx_res);
        assert_eq!(iw.len(), 1);
        assert_eq!(iw[0].span, span_id(5));

        let mut h2 = read_work(&token);
        let mut t2 = text_work(64 << 20, &token);
        let ex_res = canonical
            .search(
                SearchRequest {
                    field: Field::Input,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(pred.clone()),
                },
                &mut h2,
                &mut t2,
            )
            .unwrap();
        assert_eq!(won(&ex_res), iw);
    }
}

/// Proves Case 6 authorized field statistics (`alpha`/`beta`/`gamma`): shared `alpha` is indexed
/// once per region while retaining both field memberships, hidden `gamma` and output-only `beta`
/// never cause `FieldStats` lookups on Input ranking, and missing eligible `alpha` stats fails.
///
/// # Panics
///
/// Panics if `beta`/`gamma` trigger missing-stats errors, shared `alpha` duplicates text slots,
/// or missing eligible stats silently succeeds.
#[test]
fn case6_authorized_field_stats_alpha_beta_gamma_without_duplication() {
    let token = CancellationToken::new();
    let binding = default_span_history_binding();
    let msg_alpha = message(Some("user"), vec![text_part("alpha shared")]);
    let msg_beta = message(Some("assistant"), vec![text_part("beta outputonly")]);
    let msg_gamma = message(Some("user"), vec![text_part("gamma hiddenonly")]);
    let msg_other = message(Some("user"), vec![text_part("unrelated")]);

    let batch = project(&[
        row(
            0,
            Some(history(std::slice::from_ref(&msg_alpha))),
            Some(history(std::slice::from_ref(&msg_alpha))),
        ),
        row(1, Some(history(&[msg_other])), Some(history(&[msg_beta]))),
        row(2, Some(history(&[msg_gamma])), None),
    ]);
    let visible = [true, true, false];
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .unwrap()
        .into_raw_bytes();
    let mut read_hw = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut read_hw).unwrap();
    assert_eq!(reopened.region_count(), 1);
    let mut tw = text_work(64 << 20, &token);
    let idx_bytes = EncodedHistoryText::encode(&reopened, &mut read_hw, &mut tw)
        .unwrap()
        .into_raw_bytes();
    let idx = ReopenedHistoryTextIndex::open_archive(
        &idx_bytes,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();

    // Shared "alpha shared" indexed ONCE per region (slot_count == 4 unique texts, not 5) while
    // retaining both Input and Output endpoints.
    let dir = idx.region_dir_entry(0, &mut tw).unwrap();
    assert_eq!(dir.slot_count, 4);
    let region_text_idx = idx.open_region_text_index(&dir, &mut tw).unwrap();
    let prep_alpha = PreparedText::prepare(Predicate::Token("alpha"), false, &mut tw).unwrap();
    let m_alpha = region_text_idx
        .evaluate_sparse(&prep_alpha, None, false, &mut tw, |_, _| Ok(true))
        .unwrap();
    assert_eq!(m_alpha.len(), 1);
    let alpha_span = idx
        .slot_span(dir.slot_start, dir.slot_count, m_alpha[0].slot, &mut tw)
        .unwrap();
    let mut alpha_fields = Vec::new();
    idx.visit_slot_occurrences(&dir, alpha_span, &mut tw, |w, occ| {
        let interval = idx.node_interval(&dir, occ.node_id, w)?;
        idx.visit_node_endpoints(&dir, interval, w, |_, ep| {
            alpha_fields.push((ep.row, ep.field));
            Ok(true)
        })?;
        Ok(true)
    })
    .unwrap();
    assert!(alpha_fields.contains(&(0, super::binding::LogicalField::Input)));
    assert!(alpha_fields.contains(&(0, super::binding::LogicalField::Output)));

    // Input stats with "alpha" ONLY (no "beta", no "gamma").
    let stats_alpha_only = FieldStats::try_new(1, 2, &[("alpha", 1)]).unwrap();
    let mut rh = read_work(&token);
    let mut rt = text_work(64 << 20, &token);
    let res = idx
        .search_history(
            &reopened,
            &unrelated,
            Some(&visible),
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(
                    Predicate::Any(&["alpha", "beta", "gamma"], 1),
                    &stats_alpha_only,
                ),
            },
            &mut rh,
            &mut rt,
        )
        .unwrap();
    let rw = won(&res);
    assert_eq!(rw.len(), 1);
    assert_eq!(rw[0].span, span_id(0));
    assert_eq!(rw[0].text, "alpha shared");
    assert_eq!(observed(&rt).frequency_reads, 1);

    // Exact authorized control on visible Input rows matches identically.
    let vis_batch = project(&[
        row(
            0,
            Some(history(std::slice::from_ref(&msg_alpha))),
            Some(history(std::slice::from_ref(&msg_alpha))),
        ),
        row(
            1,
            Some(history(&[message(
                Some("user"),
                vec![text_part("unrelated")],
            )])),
            Some(history(&[message(
                Some("assistant"),
                vec![text_part("beta outputonly")],
            )])),
        ),
    ]);
    let vis_region = encode_region_form(&vis_batch, Form::Fallback, &token);
    let mut eh = read_work(&token);
    let mut et = text_work(64 << 20, &token);
    let ex_res = vis_region
        .search(
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(
                    Predicate::Any(&["alpha", "beta", "gamma"], 1),
                    &stats_alpha_only,
                ),
            },
            &mut eh,
            &mut et,
        )
        .unwrap();
    assert_eq!(won(&ex_res), rw);

    // Omitting frequency for eligible "alpha" MUST still fail!
    let stats_missing_alpha = FieldStats::try_new(1, 2, &[("unrelated", 1)]).unwrap();
    let mut mh = read_work(&token);
    let mut mt = text_work(64 << 20, &token);
    let err = idx
        .search_history(
            &reopened,
            &unrelated,
            Some(&visible),
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(
                    Predicate::Any(&["alpha", "beta", "gamma"], 1),
                    &stats_missing_alpha,
                ),
            },
            &mut mh,
            &mut mt,
        )
        .expect_err("missing eligible alpha stats must fail");
    assert!(matches!(
        err,
        CandidateError::Search(SearchError::Invalid { .. })
    ));
    assert_eq!(mt.held_bytes(), 0);
}

/// Proves Case 6 opt-in trace-owner sensitive fields (`system_instructions`, `tool_call_arguments`,
/// standalone & nested `tool_call_result`, `retrieval_documents`), sibling identity & ordinals,
/// storage shapes (JSON, Native Kvlist, Binary UTF-8), strict exclusions, and coverage checks.
///
/// # Panics
///
/// Panics if default index contains sensitive postings, exact/reopened differ, sibling identity
/// swaps, or excluded shapes/external references match.
#[test]
fn case6_sensitive_fields_opt_in_shapes_sibling_identity_and_exclusions() {
    use wyrd_spec::vala::trace::attributes::{
        GEN_AI_RETRIEVAL_DOCUMENTS, GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
        GEN_AI_TOOL_CALL_RESULT,
    };

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    let batch = project_otlp_spans(vec![
        // Span 0: all 4 sensitive fields + nested tool_call_response + strict exclusions.
        otlp_span(
            0,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[
                        message(Some("user"), vec![text_part("ordinary input marker")]),
                        message(
                            Some("tool"),
                            vec![tool_part(serde_json::json!([text_part(
                                "nestedtoolmarker"
                            )]))],
                        ),
                    ]),
                ),
                kv_str(
                    GEN_AI_SYSTEM_INSTRUCTIONS,
                    r#"[{"role":"system","parts":[{"type":"text","content":"sysmarker payload"},{"type":"unknown_part","content":"unknownmarker"}]}]"#,
                ),
                kv_str(
                    GEN_AI_TOOL_CALL_ARGUMENTS,
                    r#"{"query":"argmarker payload","uri":"https://ext.example/arg-uri-secret"}"#,
                ),
                // Multi-string standalone tool result preserving sibling identity ("resalpha" vs "resbravo").
                kv_str(
                    GEN_AI_TOOL_CALL_RESULT,
                    r#"{"type":"tool_call_response","response":["resalpha","resbravo"]}"#,
                ),
                kv_str(
                    GEN_AI_RETRIEVAL_DOCUMENTS,
                    r#"[{"id":"doc-1","content":"retmarker chunk one","uri":"https://ext.example/ret-uri"},{"type":"external_reference","uri":"https://ext.example/extref","content":"extrefignored"}]"#,
                ),
            ],
        ),
        // Span 1: Native Variant KvlistValue multi-string tool result + Binary UTF-8 JSON.
        otlp_span(
            1,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[message(Some("user"), vec![text_part("span1 input")])]),
                ),
                kv_map(
                    GEN_AI_TOOL_CALL_RESULT,
                    vec![
                        kv_str("type", "tool_call_response"),
                        kv_str_array("response", &["nativealpha", "nativebravo"]),
                    ],
                ),
                kv_bytes(
                    GEN_AI_SYSTEM_INSTRUCTIONS,
                    br#"[{"type":"text","content":"binsysmarker"}]"#,
                ),
            ],
        ),
        // Span 2: Unicode-whitespace-prefixed external ref + malformed JSON + invalid UTF-8 binary (all 0 hits!).
        otlp_span(
            2,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[message(Some("user"), vec![text_part("span2 input")])]),
                ),
                kv_str(
                    GEN_AI_SYSTEM_INSTRUCTIONS,
                    "\u{00A0}{\"type\":\"external_reference\",\"uri\":\"https://ext.example/unicodews\"}",
                ),
                kv_str(
                    GEN_AI_TOOL_CALL_ARGUMENTS,
                    "{\"type\":\"text\",\"content\":\"malformedjsonsecret",
                ),
                kv_bytes(GEN_AI_TOOL_CALL_RESULT, b"\xff\xfe\xfdbadutf8secret"),
                kv_str(
                    GEN_AI_RETRIEVAL_DOCUMENTS,
                    "\u{2003}{\"ref\":\"s3://bucket/unicoderef\"}",
                ),
            ],
        ),
        // Span 3: Native KvlistValue typed response array holding nested object entries.
        otlp_span(
            3,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[message(Some("user"), vec![text_part("span3 input")])]),
                ),
                kv_map(
                    GEN_AI_TOOL_CALL_RESULT,
                    vec![
                        kv_str("type", "tool_call_response"),
                        kv_map_array(
                            "response",
                            vec![
                                vec![kv_str("content", "natobjalpha")],
                                vec![kv_str("content", "natobjbravo")],
                            ],
                        ),
                    ],
                ),
            ],
        ),
    ]);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .unwrap()
        .into_raw_bytes();
    let mut read_hw = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut read_hw).unwrap();
    let exact_region = HistoryRegion::encode(&batch, &mut enc_hw).unwrap();
    let mut tw = text_work(64 << 20, &token);

    // 1. Default WYHX archive has ZERO sensitive postings and EMPTY Section::Sensitive.
    let def_bytes = EncodedHistoryText::encode(&reopened, &mut read_hw, &mut tw)
        .unwrap()
        .into_raw_bytes();
    let def_ranges = HistoryTextRanges::from_archive(&def_bytes).unwrap();
    assert!(def_ranges.section(HistoryTextSection::Sensitive).is_empty());
    let def_idx = ReopenedHistoryTextIndex::open(
        def_ranges,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();
    assert_eq!(def_idx.opt_in(), HistoryTextOptIn::none());

    // Confirm RegionDir has zero postings for "nestedtoolmarker" in default index.
    let d0 = def_idx.region_dir_entry(0, &mut tw).unwrap();
    let r0_text = def_idx.open_region_text_index(&d0, &mut tw).unwrap();
    let prep_nested =
        PreparedText::prepare(Predicate::Token("nestedtoolmarker"), false, &mut tw).unwrap();
    assert!(
        r0_text
            .evaluate_sparse(&prep_nested, None, false, &mut tw, |_, _| Ok(true))
            .unwrap()
            .is_empty()
    );

    // 2. Opt-in WYHX archive covering nested tool + all 4 sensitive fields.
    let opt_bytes =
        EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::all(), &mut read_hw, &mut tw)
            .unwrap()
            .into_raw_bytes();
    let opt_ranges = HistoryTextRanges::from_archive(&opt_bytes).unwrap();
    assert!(!opt_ranges.section(HistoryTextSection::Sensitive).is_empty());
    let opt_idx = ReopenedHistoryTextIndex::open(
        opt_ranges,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();
    assert_eq!(opt_idx.opt_in(), HistoryTextOptIn::all());

    let stats = FieldStats::try_new(
        7,
        14,
        &[
            ("sysmarker", 1),
            ("binsysmarker", 1),
            ("argmarker", 1),
            ("resalpha", 1),
            ("resbravo", 1),
            ("nativealpha", 1),
            ("nativebravo", 1),
            ("natobjalpha", 1),
            ("natobjbravo", 1),
            ("retmarker", 1),
            ("nestedtoolmarker", 1),
        ],
    )
    .unwrap();

    // Default Input search (kinds: &[]) excludes ALL sensitive & nested tool markers even on opt-in archive.
    for marker in [
        "sysmarker",
        "argmarker",
        "resbravo",
        "nativebravo",
        "retmarker",
        "nestedtoolmarker",
    ] {
        let mut h = read_work(&token);
        let mut t = text_work(64 << 20, &token);
        let empty = opt_idx
            .search_history(
                &reopened,
                &unrelated,
                None,
                SearchRequest {
                    field: Field::Input,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token(marker)),
                },
                &mut h,
                &mut t,
            )
            .unwrap();
        assert!(empty.is_empty(), "default Input search leaked {marker}");
    }

    // Helper checking: Exact region == Pre-opt-in (0 postings) == Post-opt-in (postings > 0).
    let check_marker = |field: Field,
                        roles: &'static [&'static str],
                        kinds: &'static [PartKind],
                        tok: &'static str,
                        expected_span: usize,
                        expected_text: &'static str,
                        expected_kind: PartKind| {
        for scored in [false, true] {
            let mode = || {
                if scored {
                    Mode::Rank(Predicate::Token(tok), &stats)
                } else {
                    Mode::Filter(Predicate::Token(tok))
                }
            };
            let mut eh = read_work(&token);
            let mut et = text_work(64 << 20, &token);
            let ew = won(&exact_region
                .search(
                    SearchRequest {
                        field,
                        roles,
                        kinds,
                        mode: mode(),
                    },
                    &mut eh,
                    &mut et,
                )
                .unwrap());
            assert_eq!(ew.len(), 1, "exact {tok}");
            assert_eq!(ew[0].span, span_id(expected_span));
            assert_eq!(ew[0].text, expected_text);
            assert_eq!(ew[0].kind, expected_kind);

            let mut dh = read_work(&token);
            let mut dt = text_work(64 << 20, &token);
            let dw = won(&def_idx
                .search_history(
                    &reopened,
                    &unrelated,
                    None,
                    SearchRequest {
                        field,
                        roles,
                        kinds,
                        mode: mode(),
                    },
                    &mut dh,
                    &mut dt,
                )
                .unwrap());
            assert_eq!(dw, ew, "pre-opt-in parity {tok}");
            assert_eq!(observed(&dt).postings_read, 0);

            let mut oh = read_work(&token);
            let mut ot = text_work(64 << 20, &token);
            let ow = won(&opt_idx
                .search_history(
                    &reopened,
                    &unrelated,
                    None,
                    SearchRequest {
                        field,
                        roles,
                        kinds,
                        mode: mode(),
                    },
                    &mut oh,
                    &mut ot,
                )
                .unwrap());
            assert_eq!(ow, ew, "post-opt-in parity {tok}");
            let obs = observed(&ot);
            assert!(
                obs.postings_read > 0,
                "expected postings_read > 0 for {tok}"
            );
            assert!(obs.history_slot_expansions > 0);
            assert!(obs.history_occurrences_expanded > 0);
            assert_eq!(obs.history_excerpt_reads, 1);
        }
    };

    check_marker(
        Field::SystemInstructions,
        &["system"],
        &[],
        "sysmarker",
        0,
        "sysmarker payload",
        PartKind::Text,
    );
    check_marker(
        Field::SystemInstructions,
        &[],
        &[],
        "binsysmarker",
        1,
        "binsysmarker",
        PartKind::Text,
    );
    check_marker(
        Field::ToolCallArguments,
        &[],
        &[],
        "argmarker",
        0,
        "argmarker payload",
        PartKind::Text,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[],
        "resalpha",
        0,
        "resalpha",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[],
        "resbravo",
        0,
        "resbravo",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[PartKind::ToolResponse],
        "nativealpha",
        1,
        "nativealpha",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[PartKind::ToolResponse],
        "nativebravo",
        1,
        "nativebravo",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[PartKind::ToolResponse],
        "natobjalpha",
        3,
        "natobjalpha",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::ToolCallResult,
        &[],
        &[PartKind::ToolResponse],
        "natobjbravo",
        3,
        "natobjbravo",
        PartKind::ToolResponse,
    );
    check_marker(
        Field::RetrievalDocuments,
        &[],
        &[],
        "retmarker",
        0,
        "retmarker chunk one",
        PartKind::Text,
    );
    check_marker(
        Field::Input,
        &["tool"],
        &[PartKind::ToolResponse],
        "nestedtoolmarker",
        0,
        "nestedtoolmarker",
        PartKind::ToolResponse,
    );

    // Literal search on multi-string sibling ("resbravo", "nativebravo") preserves sibling identity!
    for (lit, exp_span, exp_txt) in [("sbrav", 0, "resbravo"), ("ivebrav", 1, "nativebravo")] {
        let mut h = read_work(&token);
        let mut t = text_work(64 << 20, &token);
        let lw = won(&opt_idx
            .search_history(
                &reopened,
                &unrelated,
                None,
                SearchRequest {
                    field: Field::ToolCallResult,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Literal(lit),
                },
                &mut h,
                &mut t,
            )
            .unwrap());
        assert_eq!(lw.len(), 1);
        assert_eq!(lw[0].span, span_id(exp_span));
        assert_eq!(lw[0].text, exp_txt);
        assert_eq!(lw[0].kind, PartKind::ToolResponse);
    }

    // Strict exclusions: JSON syntax, unknown parts, external refs (incl. Unicode WS), malformed JSON, bad UTF-8.
    for (field, forbidden) in [
        (Field::SystemInstructions, "unknownmarker"),
        (Field::SystemInstructions, "unicodews"),
        (Field::SystemInstructions, "type"),
        (Field::ToolCallArguments, "secret"),
        (Field::ToolCallArguments, "malformedjsonsecret"),
        (Field::ToolCallArguments, "query"),
        (Field::ToolCallResult, "badutf8secret"),
        (Field::RetrievalDocuments, "extrefignored"),
        (Field::RetrievalDocuments, "extref"),
        (Field::RetrievalDocuments, "unicoderef"),
        (Field::RetrievalDocuments, "content"),
    ] {
        for idx in [&def_idx, &opt_idx] {
            let mut h = read_work(&token);
            let mut t = text_work(64 << 20, &token);
            let zero = idx
                .search_history(
                    &reopened,
                    &unrelated,
                    None,
                    SearchRequest {
                        field,
                        roles: &[],
                        kinds: &[],
                        mode: Mode::Filter(Predicate::Token(forbidden)),
                    },
                    &mut h,
                    &mut t,
                )
                .unwrap();
            assert!(
                zero.is_empty(),
                "excluded token {forbidden} matched on {field:?}"
            );
        }
    }

    // Partial opt-in & path-change coverage isolation: SystemInstructions opted-in uses postings,
    // RetrievalDocuments not opted-in falls back cleanly to exact with 0 postings_read.
    let partial_bytes = EncodedHistoryText::encode_with(
        &reopened,
        HistoryTextOptIn::none().with_system_instructions(true),
        &mut read_hw,
        &mut tw,
    )
    .unwrap()
    .into_raw_bytes();
    let partial_idx = ReopenedHistoryTextIndex::open_archive(
        &partial_bytes,
        &binding,
        reopened.containing_field_id(),
        &mut tw,
    )
    .unwrap();
    let mut ph1 = read_work(&token);
    let mut pt1 = text_work(64 << 20, &token);
    assert_eq!(
        partial_idx
            .search_history(
                &reopened,
                &unrelated,
                None,
                SearchRequest {
                    field: Field::SystemInstructions,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("sysmarker")),
                },
                &mut ph1,
                &mut pt1,
            )
            .unwrap()
            .len(),
        1
    );
    assert!(observed(&pt1).postings_read > 0);
    let mut ph2 = read_work(&token);
    let mut pt2 = text_work(64 << 20, &token);
    assert_eq!(
        partial_idx
            .search_history(
                &reopened,
                &unrelated,
                None,
                SearchRequest {
                    field: Field::RetrievalDocuments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("retmarker")),
                },
                &mut ph2,
                &mut pt2,
            )
            .unwrap()
            .len(),
        1
    );
    assert_eq!(observed(&pt2).postings_read, 0);

    // Changing archived sensitive binding path routes cleanly to exact (0 postings_read) instead of wrong path.
    let alt_binding = HistoryBinding::new(
        binding.containing_field_id(),
        binding.containing_column(),
        binding.fields().to_vec(),
    )
    .unwrap()
    .with_sensitive_fields(vec![
        SensitiveFieldBinding::new(
            SensitiveField::SystemInstructions,
            vec!["custom.sys".to_owned()],
        )
        .unwrap(),
    ])
    .unwrap();
    let reopened_alt = ReopenedHistory::open(&arch, &alt_binding, &mut read_hw).unwrap();
    let mut ah = read_work(&token);
    let mut at = text_work(64 << 20, &token);
    assert!(
        opt_idx
            .search_history(
                &reopened_alt,
                &unrelated,
                None,
                SearchRequest {
                    field: Field::SystemInstructions,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("sysmarker")),
                },
                &mut ah,
                &mut at,
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(observed(&at).postings_read, 0);

    // Reversed posting-slot order must still preserve A2 sibling text_ordinal tie-breaking in both
    // JSON and Native KvlistValue shapes (Filter + equal-score Rank).
    for native in [false, true] {
        let rev_batch = project_otlp_spans(vec![
            otlp_span(
                0,
                vec![if native {
                    kv_map(
                        GEN_AI_TOOL_CALL_RESULT,
                        vec![
                            kv_str("type", "tool_call_response"),
                            kv_str_array("response", &["tiebravo tiecommon"]),
                        ],
                    )
                } else {
                    kv_str(
                        GEN_AI_TOOL_CALL_RESULT,
                        r#"{"type":"tool_call_response","response":["tiebravo tiecommon"]}"#,
                    )
                }],
            ),
            otlp_span(
                1,
                vec![if native {
                    kv_map(
                        GEN_AI_TOOL_CALL_RESULT,
                        vec![
                            kv_str("type", "tool_call_response"),
                            kv_str_array("response", &["tiealpha tiecommon", "tiebravo tiecommon"]),
                        ],
                    )
                } else {
                    kv_str(
                        GEN_AI_TOOL_CALL_RESULT,
                        r#"{"type":"tool_call_response","response":["tiealpha tiecommon","tiebravo tiecommon"]}"#,
                    )
                }],
            ),
        ]);
        let rev_unrel = UnrelatedColumns::from_batch_without(&rev_batch, &binding).unwrap();
        let mut r_enc = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
        let rev_arch = EncodedHistory::encode(&rev_batch, &binding, &mut r_enc)
            .unwrap()
            .into_raw_bytes();
        let mut r_rd = read_work(&token);
        let rev_reopened = ReopenedHistory::open(&rev_arch, &binding, &mut r_rd).unwrap();
        let rev_region = HistoryRegion::encode(&rev_batch, &mut r_enc).unwrap();
        let mut r_tw = text_work(64 << 20, &token);
        let rev_idx_bytes = EncodedHistoryText::encode_with(
            &rev_reopened,
            HistoryTextOptIn::all(),
            &mut r_rd,
            &mut r_tw,
        )
        .unwrap()
        .into_raw_bytes();
        let rev_idx = ReopenedHistoryTextIndex::open_archive(
            &rev_idx_bytes,
            &binding,
            rev_reopened.containing_field_id(),
            &mut r_tw,
        )
        .unwrap();
        let tie_stats = FieldStats::try_new(2, 4, &[("tiecommon", 2)]).unwrap();
        let vis_row1 = [false, true];
        for scored in [false, true] {
            let mode = || {
                if scored {
                    Mode::Rank(Predicate::Token("tiecommon"), &tie_stats)
                } else {
                    Mode::Filter(Predicate::Token("tiecommon"))
                }
            };
            let mut t_ex = text_work(64 << 20, &token);
            let ex = rev_region
                .search(
                    SearchRequest {
                        field: Field::ToolCallResult,
                        roles: &[],
                        kinds: &[PartKind::ToolResponse],
                        mode: mode(),
                    },
                    &mut r_rd,
                    &mut t_ex,
                )
                .unwrap();
            let ex_row1: Vec<_> = won(&ex)
                .into_iter()
                .filter(|w| w.span == span_id(1))
                .collect();
            assert_eq!(ex_row1.len(), 1);
            assert_eq!(ex_row1[0].text, "tiealpha tiecommon");

            let mut t_ix = text_work(64 << 20, &token);
            let ix = rev_idx
                .search_history(
                    &rev_reopened,
                    &rev_unrel,
                    Some(&vis_row1),
                    SearchRequest {
                        field: Field::ToolCallResult,
                        roles: &[],
                        kinds: &[PartKind::ToolResponse],
                        mode: mode(),
                    },
                    &mut r_rd,
                    &mut t_ix,
                )
                .unwrap();
            assert_eq!(won(&ix), ex_row1, "tie-break mismatch (native={native})");
        }
    }
}

/// Proves Case 6 hot-path complexity controls: growing unrelated sensitive content performs zero
/// sensitive work during `open()` and covered Input search, `WorkUnit::InputBytes` stays bounded
/// (`<= 64 KiB`) across large leading Unicode whitespace and skipped strings, refused optional
/// encode preserves exact parity and zero leaks, and corruption/cancellation/disabled diagnostics
/// behave cleanly.
///
/// # Panics
///
/// Panics if `open()` allocates, `WorkUnit::InputBytes` exceeds `65_536`, corruption/refusal
/// leaks reservations, or disabled diagnostics record updates.
#[test]
fn case6_complexity_controls_metering_corruption_and_refusal() {
    use wyrd_spec::vala::trace::attributes::{
        GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
    };

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    let build_sized = |pad_bytes: usize| {
        let pad = "x".repeat(pad_bytes);
        let sys_json = format!(r#"[{{"type":"text","content":"{pad}"}}]"#);
        let batch = project_otlp_spans(vec![
            otlp_span(
                0,
                vec![
                    kv_str(
                        super::search_controls::INPUT,
                        &history(&[message(Some("user"), vec![text_part("covered rare tok")])]),
                    ),
                    kv_str(GEN_AI_SYSTEM_INSTRUCTIONS, &sys_json),
                ],
            ),
            otlp_span(
                1,
                vec![
                    kv_str(
                        super::search_controls::INPUT,
                        &history(&[message(Some("user"), vec![text_part("ordinary row one")])]),
                    ),
                    kv_str(GEN_AI_SYSTEM_INSTRUCTIONS, &sys_json),
                ],
            ),
        ]);
        let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();
        let mut h_enc = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
        let arch = EncodedHistory::encode(&batch, &binding, &mut h_enc)
            .unwrap()
            .into_raw_bytes();
        let mut h_read = read_work(&token);
        let reopened = ReopenedHistory::open(&arch, &binding, &mut h_read).unwrap();
        let mut t = text_work(64 << 20, &token);
        let idx_bytes = EncodedHistoryText::encode_with(
            &reopened,
            HistoryTextOptIn::all(),
            &mut h_read,
            &mut t,
        )
        .unwrap()
        .into_raw_bytes();
        (unrelated, arch, idx_bytes)
    };

    let (unrel_small, arch_small, idx_small_bytes) = build_sized(256);
    let (unrel_big, arch_big, idx_big_bytes) = build_sized(128 * 1024);

    let mut rh = read_work(&token);
    let r_small = ReopenedHistory::open(&arch_small, &binding, &mut rh).unwrap();
    let r_big = ReopenedHistory::open(&arch_big, &binding, &mut rh).unwrap();

    // 1. O(1) open(): allocs == 0, peak_bytes == 0, range_reads == 0 regardless of 128 KiB sensitive payload.
    let mut t_open_s = text_work(64 << 20, &token);
    let (open_s, alloc_s) = count_thread_allocations(|| {
        ReopenedHistoryTextIndex::open_archive(
            &idx_small_bytes,
            &binding,
            r_small.containing_field_id(),
            &mut t_open_s,
        )
    });
    let idx_s = open_s.unwrap();
    assert_eq!(alloc_s, 0);
    assert_eq!(observed(&t_open_s).peak_bytes, 0);

    let mut t_open_b = text_work(64 << 20, &token);
    let (open_b, alloc_b) = count_thread_allocations(|| {
        ReopenedHistoryTextIndex::open_archive(
            &idx_big_bytes,
            &binding,
            r_big.containing_field_id(),
            &mut t_open_b,
        )
    });
    let idx_b = open_b.unwrap();
    assert_eq!(alloc_b, 0);
    assert_eq!(observed(&t_open_b).peak_bytes, 0);

    // Covered Input search ignores growing unrelated sensitive payloads completely.
    let mut t_cov_s = text_work(64 << 20, &token);
    let res_s = idx_s
        .search_history(
            &r_small,
            &unrel_small,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("covered")),
            },
            &mut rh,
            &mut t_cov_s,
        )
        .unwrap();
    let mut t_cov_b = text_work(64 << 20, &token);
    let res_b = idx_b
        .search_history(
            &r_big,
            &unrel_big,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("covered")),
            },
            &mut rh,
            &mut t_cov_b,
        )
        .unwrap();
    assert_eq!(res_s.len(), 1);
    assert_eq!(res_b.len(), 1);
    assert_eq!(
        observed(&t_cov_s).completed_units(WorkUnit::InputBytes),
        observed(&t_cov_b).completed_units(WorkUnit::InputBytes)
    );
    assert_eq!(
        observed(&t_cov_s).history_slot_pages,
        observed(&t_cov_b).history_slot_pages
    );

    // 2. WorkUnit::InputBytes metering <= 64 KiB strictly inside sensitive extraction:
    // leading Unicode whitespace + large skipped string + large JSON number.
    let big_ws = "\u{00A0}".repeat(40_000);
    let big_skip = "z".repeat(120_000);
    let big_num = "9".repeat(70_000);
    let big_arg =
        format!(r#"{big_ws}{{"uri":"{big_skip}","bignum":{big_num},"query":"biginputmarker"}}"#);
    let big_batch = project_otlp_spans(vec![otlp_span(
        0,
        vec![
            kv_str(
                super::search_controls::INPUT,
                &history(&[message(Some("user"), vec![text_part("ordinary")])]),
            ),
            kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &big_arg),
        ],
    )]);
    let big_unrel = UnrelatedColumns::from_batch_without(&big_batch, &binding).unwrap();
    let mut hw_big = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let big_arch = EncodedHistory::encode(&big_batch, &binding, &mut hw_big)
        .unwrap()
        .into_raw_bytes();
    let big_reopened = ReopenedHistory::open(&big_arch, &binding, &mut rh).unwrap();
    let big_region = HistoryRegion::encode(&big_batch, &mut hw_big).unwrap();

    // Sensitive-only batch (zero ordinary INPUT/OUTPUT text) ensures encode_with interruption fires
    // strictly inside sensitive extraction.
    let sens_only_batch = project_otlp_spans(vec![otlp_span(
        0,
        vec![kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &big_arg)],
    )]);
    let mut hw_so = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let so_arch = EncodedHistory::encode(&sens_only_batch, &binding, &mut hw_so)
        .unwrap()
        .into_raw_bytes();
    let so_reopened = ReopenedHistory::open(&so_arch, &binding, &mut rh).unwrap();

    for deadline in [false, true] {
        // Interruption strictly inside encode_with sensitive pass:
        let loop_tok = CancellationToken::new();
        let mut r_step = read_work(&loop_tok);
        let mut w = text_work(64 << 20, &loop_tok);
        if deadline {
            w.expire_after_first_unit_for_test(WorkUnit::InputBytes);
        } else {
            w.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        }
        let err = EncodedHistoryText::encode_with(
            &so_reopened,
            HistoryTextOptIn::all(),
            &mut r_step,
            &mut w,
        )
        .expect_err("large sensitive input must stop at WorkUnit::InputBytes");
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
        assert!(observed(&w).completed_units(WorkUnit::InputBytes) > 0);
        let intervals = observed(&w).intervals_including_exit(WorkUnit::InputBytes);
        assert!(!intervals.is_empty());
        assert!(intervals.iter().all(|&d| d <= WorkUnit::InputBytes.limit()));
        assert_eq!(w.held_bytes(), 0);
        assert_eq!(r_step.held_bytes(), 0);

        // Interruption strictly inside exact sensitive search (INPUT untouched):
        let hist_tok = CancellationToken::new();
        let mut r_search = read_work(&hist_tok);
        let search_tok = CancellationToken::new();
        let mut ws = text_work(64 << 20, &search_tok);
        if deadline {
            ws.expire_after_first_unit_for_test(WorkUnit::InputBytes);
        } else {
            ws.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        }
        let serr = big_region
            .search(
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("biginputmarker")),
                },
                &mut r_search,
                &mut ws,
            )
            .expect_err("exact sensitive search must stop at WorkUnit::InputBytes");
        if deadline {
            assert!(
                matches!(serr, CandidateError::Search(SearchError::Deadline { .. })),
                "expected Deadline, got {serr:?}"
            );
        } else {
            assert!(
                matches!(serr, CandidateError::Search(SearchError::Cancelled { .. })),
                "expected Cancelled, got {serr:?}"
            );
        }
        assert!(observed(&ws).completed_units(WorkUnit::InputBytes) > 0);
        assert!(
            observed(&ws)
                .intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|&d| d <= WorkUnit::InputBytes.limit())
        );
        assert_eq!(ws.held_bytes(), 0);
        assert_eq!(r_search.held_bytes(), 0);
    }

    // Recovery after interruption and proof that covered winner resolution uses direct byte-span
    // locator (zero unrelated sibling extraction vs exact full-field scan).
    let mut t_full = text_work(64 << 20, &token);
    let big_encoded = EncodedHistoryText::encode_with(
        &big_reopened,
        HistoryTextOptIn::all(),
        &mut rh,
        &mut t_full,
    )
    .unwrap();
    let sens_range = big_encoded
        .section_range(HistoryTextSection::Sensitive)
        .unwrap();
    let big_idx_bytes = big_encoded.into_raw_bytes();
    let big_idx = ReopenedHistoryTextIndex::open_archive(
        &big_idx_bytes,
        &binding,
        big_reopened.containing_field_id(),
        &mut t_full,
    )
    .unwrap();
    let mut t_search = text_work(64 << 20, &token);
    let found = big_idx
        .search_history(
            &big_reopened,
            &big_unrel,
            None,
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("biginputmarker")),
            },
            &mut rh,
            &mut t_search,
        )
        .unwrap();
    assert_eq!(won(&found).len(), 1);
    assert_eq!(won(&found)[0].text, "biginputmarker");
    assert!(
        observed(&t_search).completed_units(WorkUnit::InputBytes) < 128,
        "covered winner resolution must read only query + winning byte slice (got {}), skipping 270+ KiB siblings",
        observed(&t_search).completed_units(WorkUnit::InputBytes)
    );
    drop(found);
    assert_eq!(t_search.held_bytes(), 0);

    // 3. Refused optional encode_optional_with returns Ok(None) with held_bytes == 0; exact fallback
    // executes over the refused input with exact winner/excerpt/score parity.
    let mut ref_tw = text_work(64 << 20, &token);
    ref_tw.refuse_next_output_reservation_for_test();
    assert!(
        EncodedHistoryText::encode_optional_with(
            &big_reopened,
            HistoryTextOptIn::all(),
            &mut rh,
            &mut ref_tw,
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(ref_tw.held_bytes(), 0);
    let big_stats = FieldStats::try_new(1, 1, &[("biginputmarker", 1)]).unwrap();
    for scored in [false, true] {
        let mode = || {
            if scored {
                Mode::Rank(Predicate::Token("biginputmarker"), &big_stats)
            } else {
                Mode::Filter(Predicate::Token("biginputmarker"))
            }
        };
        let mut t_ex = text_work(64 << 20, &token);
        let exact_res = big_region
            .search(
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: mode(),
                },
                &mut rh,
                &mut t_ex,
            )
            .unwrap();
        assert!(observed(&t_ex).completed_units(WorkUnit::InputBytes) >= 200_000);
        let mut t_ix = text_work(64 << 20, &token);
        let idx_res = big_idx
            .search_history(
                &big_reopened,
                &big_unrel,
                None,
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: mode(),
                },
                &mut rh,
                &mut t_ix,
            )
            .unwrap();
        assert_eq!(won(&exact_res), won(&idx_res));
    }

    // 4. Corruption in Section::Sensitive fails terminally with SearchError::Corrupt and zero leaks.
    for flip_offset in [sens_range.start + 4, sens_range.end - 1] {
        let mut bad_sens = big_idx_bytes.clone();
        bad_sens[flip_offset] ^= 0xff;
        let bad_opened = ReopenedHistoryTextIndex::open_archive(
            &bad_sens,
            &binding,
            big_reopened.containing_field_id(),
            &mut t_full,
        )
        .unwrap();
        let mut t_corrupt = text_work(64 << 20, &token);
        let corrupt_err = bad_opened
            .search_history(
                &big_reopened,
                &big_unrel,
                None,
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("biginputmarker")),
                },
                &mut rh,
                &mut t_corrupt,
            )
            .expect_err("corrupt sensitive section must fail");
        assert!(matches!(
            corrupt_err,
            CandidateError::Search(SearchError::Corrupt { .. })
        ));
        assert_eq!(t_corrupt.held_bytes(), 0);
    }

    // 5. Disabled diagnostics on opt-in sensitive search performs zero diagnostic updates.
    let mut dis_tw = TextWork::new(
        crate::resources::bounded_memory_pool(64 << 20),
        64 << 20,
        token.clone(),
        Instant::now() + Duration::from_secs(3600),
    );
    let mut dis_res = None;
    let dis_diag = observe_diagnostic_operations_for_test(|| {
        dis_res = Some(
            big_idx
                .search_history(
                    &big_reopened,
                    &big_unrel,
                    None,
                    SearchRequest {
                        field: Field::ToolCallArguments,
                        roles: &[],
                        kinds: &[],
                        mode: Mode::Filter(Predicate::Token("biginputmarker")),
                    },
                    &mut rh,
                    &mut dis_tw,
                )
                .unwrap(),
        );
    });
    assert_eq!(dis_res.unwrap().len(), 1);
    assert!(dis_tw.observations().is_none());
    assert_eq!(
        (dis_diag.updates, dis_diag.locks, dis_diag.clock_reads),
        (0, 0, 0)
    );

    // 6. Late interruption control on > 130 KiB sensitive payload (10 rows x ~14 KiB = >136 KiB,
    // 1_050 occurrences > WorkUnit::Candidates.limit() = 1_024) firing after crossing multiple
    // 64 KiB InputBytes windows.
    let late_ws = "\u{00A0}".repeat(6_000);
    let late_items: Vec<String> = (0..105)
        .map(|j| format!(r#""latemarker occ{j}""#))
        .collect();
    let late_array = late_items.join(",");
    let payload = format!("{late_ws}[{late_array}]");
    assert!(payload.len() * 10 > 130 * 1024);
    let late_spans: Vec<_> = (0..10)
        .map(|i| otlp_span(i, vec![kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &payload)]))
        .collect();
    let late_batch = project_otlp_spans(late_spans);
    let mut hw_late = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let late_region = HistoryRegion::encode(&late_batch, &mut hw_late).unwrap();
    for deadline in [false, true] {
        let h_tok = CancellationToken::new();
        let mut r_late = read_work(&h_tok);
        let t_tok = CancellationToken::new();
        let mut w_late = text_work(64 << 20, &t_tok);
        if deadline {
            w_late.expire_after_first_unit_for_test(WorkUnit::Candidates);
        } else {
            w_late.cancel_after_first_unit_for_test(WorkUnit::Candidates);
        }
        let err = late_region
            .search(
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token("latemarker")),
                },
                &mut r_late,
                &mut w_late,
            )
            .expect_err("late sensitive search must stop on interruption");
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
        assert!(observed(&w_late).completed_units(WorkUnit::InputBytes) >= 130_000);
        assert!(
            observed(&w_late)
                .intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|&d| d <= WorkUnit::InputBytes.limit())
        );
        assert_eq!(w_late.held_bytes(), 0);
        assert_eq!(r_late.held_bytes(), 0);
    }
    let mut r_rec = read_work(&token);
    let mut t_rec = text_work(64 << 20, &token);
    let recovered = late_region
        .search(
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("latemarker")),
            },
            &mut r_rec,
            &mut t_rec,
        )
        .unwrap();
    assert_eq!(recovered.len(), 10);
}

/// Confirms tied matches across sibling JSON and Native `KvlistValue` arrays
/// keep stable document occurrence order whether earlier hidden rows exist or not.
///
/// # Panics
///
/// Panics if sibling arrays collide on `(message, part, text_ordinal)` or
/// hiding Row 0 alters the winning excerpt for Row 1 across exact or indexed runs.
#[test]
fn sibling_array_tie_order_preserved_with_hidden_row_present_or_absent() {
    use wyrd_spec::vala::trace::attributes::GEN_AI_TOOL_CALL_ARGUMENTS;

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    // Case A: JSON sibling arrays inside tool_call.arguments + input response.
    let json_args = r#"{"first":["tietoken alphafirst","filler one"],"second":["tietoken betasecond","filler two"]}"#;
    let json_batch = project_otlp_spans(vec![
        otlp_span(0, vec![kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, json_args)]),
        otlp_span(1, vec![kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, json_args)]),
    ]);

    // Case B: Native Variant (`KvlistValue`) sibling arrays inside tool_call.arguments.
    let native_batch = project_otlp_spans(vec![
        otlp_span(
            0,
            vec![kv_map(
                GEN_AI_TOOL_CALL_ARGUMENTS,
                vec![
                    kv_str_array("first", &["tietoken alphafirst", "filler one"]),
                    kv_str_array("second", &["tietoken betasecond", "filler two"]),
                ],
            )],
        ),
        otlp_span(
            1,
            vec![kv_map(
                GEN_AI_TOOL_CALL_ARGUMENTS,
                vec![
                    kv_str_array("first", &["tietoken alphafirst", "filler one"]),
                    kv_str_array("second", &["tietoken betasecond", "filler two"]),
                ],
            )],
        ),
    ]);

    let stats = FieldStats::try_new(10, 40, &[("tietoken", 4)]).expect("stats");
    for (label, batch) in [("json", json_batch), ("native", native_batch)] {
        let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
        let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
            .unwrap()
            .into_raw_bytes();
        let mut rh = read_work(&token);
        let reopened = ReopenedHistory::open(&arch, &binding, &mut rh).unwrap();
        let unrel = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();
        let mut tw = text_work(64 << 20, &token);
        let def_wyhx =
            EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::none(), &mut rh, &mut tw)
                .unwrap()
                .into_raw_bytes();
        let def_idx = ReopenedHistoryTextIndex::open_archive(
            &def_wyhx,
            &binding,
            reopened.containing_field_id(),
            &mut tw,
        )
        .unwrap();
        let opt_wyhx =
            EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::all(), &mut rh, &mut tw)
                .unwrap()
                .into_raw_bytes();
        let opt_idx = ReopenedHistoryTextIndex::open_archive(
            &opt_wyhx,
            &binding,
            reopened.containing_field_id(),
            &mut tw,
        )
        .unwrap();

        for vis_slice in [&[true, true][..], &[false, true][..]] {
            let ex = def_idx
                .search_history(
                    &reopened,
                    &unrel,
                    Some(vis_slice),
                    SearchRequest {
                        field: Field::ToolCallArguments,
                        roles: &[],
                        kinds: &[],
                        mode: Mode::Rank(Predicate::Token("tietoken"), &stats),
                    },
                    &mut rh,
                    &mut tw,
                )
                .unwrap();
            let ix = opt_idx
                .search_history(
                    &reopened,
                    &unrel,
                    Some(vis_slice),
                    SearchRequest {
                        field: Field::ToolCallArguments,
                        roles: &[],
                        kinds: &[],
                        mode: Mode::Rank(Predicate::Token("tietoken"), &stats),
                    },
                    &mut rh,
                    &mut tw,
                )
                .unwrap();
            let expected_rows = usize::from(vis_slice[0]) + 1;
            let ex_winners: Vec<_> = ex.iter().collect();
            let ix_winners: Vec<_> = ix.iter().collect();
            assert_eq!(ex_winners.len(), expected_rows, "{label}");
            assert_eq!(ix_winners.len(), expected_rows, "{label}");
            for row_pos in 0..expected_rows {
                assert!(
                    ex_winners[row_pos].text().contains("alphafirst"),
                    "{label}: exact winner must stay first array element: {}",
                    ex_winners[row_pos].text()
                );
                assert_eq!(
                    ix_winners[row_pos].text(),
                    ex_winners[row_pos].text(),
                    "{label}: indexed winner must match exact"
                );
            }
        }
        assert_eq!(tw.held_bytes(), 0);
        assert_eq!(rh.held_bytes(), 0);
    }
}

/// Verifies that identical text appearing in both ordinary (`Field::Input`) and
/// opted-in standalone (`Field::ToolCallArguments`) fields is analyzed and indexed
/// ONCE while preserving independent field eligibility.
///
/// # Panics
///
/// Panics if shared standalone text increases analyzed token count or causes
/// cross-field leakage.
#[test]
fn identical_text_shared_across_ordinary_and_standalone_without_double_analysis() {
    use wyrd_spec::vala::trace::attributes::GEN_AI_TOOL_CALL_ARGUMENTS;

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    let shared_text = "sharedcrimson sharedorchid";
    let batch = project_otlp_spans(vec![
        // Row 0 has identical text in BOTH ordinary Input AND standalone ToolCallArguments.
        otlp_span(
            0,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[message(Some("user"), vec![text_part(shared_text)])]),
                ),
                kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, shared_text),
            ],
        ),
        // Row 1 has ordinary-only text in Input and no ToolCallArguments.
        otlp_span(
            1,
            vec![kv_str(
                super::search_controls::INPUT,
                &history(&[message(Some("user"), vec![text_part("ordinarycedar")])]),
            )],
        ),
    ]);

    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .unwrap()
        .into_raw_bytes();
    let mut rh = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut rh).unwrap();
    let unrel = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    let mut tw_def = TextWork::observed(64 << 20);
    let _def_wyhx =
        EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::none(), &mut rh, &mut tw_def)
            .unwrap();
    let baseline_tokens = tw_def.observations().expect("obs").analyzed_tokens;

    let mut tw_opt = TextWork::observed(64 << 20);
    let opt_wyhx =
        EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::all(), &mut rh, &mut tw_opt)
            .unwrap()
            .into_raw_bytes();
    let opt_tokens = tw_opt.observations().expect("obs").analyzed_tokens;
    assert_eq!(
        opt_tokens, baseline_tokens,
        "identical text shared across ordinary and opted-in standalone fields must not be re-analyzed"
    );

    let idx = ReopenedHistoryTextIndex::open_archive(
        &opt_wyhx,
        &binding,
        reopened.containing_field_id(),
        &mut tw_opt,
    )
    .unwrap();
    assert!(idx.has_sensitive());

    // Field::Input finds Row 0 (shared) & Row 1 (ordinary_only).
    let in_shared = idx
        .search_history(
            &reopened,
            &unrel,
            None,
            SearchRequest {
                field: Field::Input,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("sharedcrimson")),
            },
            &mut rh,
            &mut tw_opt,
        )
        .unwrap();
    assert_eq!(in_shared.len(), 1);
    assert_eq!(in_shared.iter().next().unwrap().trace_id(), &trace_id(0));

    // Field::ToolCallArguments finds ONLY Row 0 on shared text, ZERO on ordinary-only text.
    let arg_shared = idx
        .search_history(
            &reopened,
            &unrel,
            None,
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("sharedcrimson")),
            },
            &mut rh,
            &mut tw_opt,
        )
        .unwrap();
    assert_eq!(arg_shared.len(), 1);
    assert_eq!(arg_shared.iter().next().unwrap().trace_id(), &trace_id(0));

    let arg_leak = idx
        .search_history(
            &reopened,
            &unrel,
            None,
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("ordinarycedar")),
            },
            &mut rh,
            &mut tw_opt,
        )
        .unwrap();
    assert!(arg_leak.is_empty());

    // Hidden Row 0 prevents shared standalone FieldStats lookup.
    let empty_stats = FieldStats::try_new(10, 40, &[]).expect("empty stats");
    let hidden_vis = [false, true];
    let skipped = idx
        .search_history(
            &reopened,
            &unrel,
            Some(&hidden_vis),
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Rank(Predicate::Token("sharedcrimson"), &empty_stats),
            },
            &mut rh,
            &mut tw_opt,
        )
        .unwrap();
    assert!(skipped.is_empty());
    drop((in_shared, arg_shared, arg_leak, skipped));
    assert_eq!(tw_opt.held_bytes(), 0);
}

/// Verifies bounded `WorkUnit::InputBytes` cancellation across large escaped JSON
/// strings and large Native Variant `"role"` UTF-8 validation.
///
/// # Panics
///
/// Panics if cancellation exceeds `WorkUnit::InputBytes.limit()` or leaks
/// reservations.
#[test]
fn bounded_json_string_unescape_and_native_role_metering_cancellation() {
    use wyrd_spec::vala::trace::attributes::{
        GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
    };

    let token = CancellationToken::new();
    // 1. Large (> 130 KiB) escaped JSON string on SystemInstructions.
    let big_escaped_payload = format!(
        r#"[{{"role":"system","parts":[{{"type":"text","content":"{} targettoken"}}]}}]"#,
        r#"\u0041\"x"#.repeat(16_000)
    );
    assert!(big_escaped_payload.len() > 130 * 1024);

    // 2. Large (> 130 KiB) Native Variant `"role"` string on ToolCallArguments.
    let big_role = "role_prefix_".repeat(12_000);
    assert!(big_role.len() > 130 * 1024);

    let batch = project_otlp_spans(vec![otlp_span(
        0,
        vec![
            kv_str(GEN_AI_SYSTEM_INSTRUCTIONS, &big_escaped_payload),
            kv_map(
                GEN_AI_TOOL_CALL_ARGUMENTS,
                vec![kv_str("role", &big_role), kv_str("arg", "roletargettoken")],
            ),
        ],
    )]);

    let mut hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let region = HistoryRegion::encode(&batch, &mut hw).unwrap();

    for (field, term) in [
        (Field::SystemInstructions, "targettoken"),
        (Field::ToolCallArguments, "roletargettoken"),
    ] {
        let h_tok = CancellationToken::new();
        let mut rh = read_work(&h_tok);
        let t_tok = CancellationToken::new();
        let mut tw = text_work(64 << 20, &t_tok);
        tw.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        let err = region
            .search(
                SearchRequest {
                    field,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token(term)),
                },
                &mut rh,
                &mut tw,
            )
            .expect_err("large escaped JSON / native role must cancel within WorkUnit::InputBytes");
        assert!(matches!(
            err,
            CandidateError::Search(SearchError::Cancelled { .. })
        ));
        let obs = observed(&tw);
        assert!(obs.completed_units(WorkUnit::InputBytes) > 0);
        assert!(
            obs.intervals_including_exit(WorkUnit::InputBytes)
                .iter()
                .all(|&d| d <= WorkUnit::InputBytes.limit())
        );
        assert_eq!(tw.held_bytes(), 0);
        assert_eq!(rh.held_bytes(), 0);
    }
}

/// Verifies that growing `shared_table` across many distinct shared ordinary/standalone texts
/// preserves all shared lookups (including duplicate occurrences after resize) with zero extra
/// token re-analysis, and that raw-escape unescaping and occurrence emission enforce cancellation
/// bounds with zero leaked reservations.
///
/// # Panics
///
/// Panics if shared-table resizing drops matches, re-analyzes shared texts, under-meters `\uXXXX`
/// raw escape bytes, or leaks reservations across cancellation.
#[test]
fn shared_table_growth_raw_escape_metering_and_emission_cancellation() {
    use wyrd_spec::vala::trace::attributes::{
        GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
    };

    let token = CancellationToken::new();
    let binding = default_span_history_binding();

    // 1. Force multiple SlotTable resizes (80 distinct shared texts + repeated row 80 matching row 0).
    let mut spans = Vec::with_capacity(81);
    let shared_strings: Vec<String> = (0..80).map(|i| format!("growtok{i} growbody{i}")).collect();
    for (i, text) in shared_strings.iter().enumerate() {
        spans.push(otlp_span(
            i,
            vec![
                kv_str(
                    super::search_controls::INPUT,
                    &history(&[message(Some("user"), vec![text_part(text)])]),
                ),
                kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, text),
            ],
        ));
    }
    spans.push(otlp_span(
        80,
        vec![kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &shared_strings[0])],
    ));
    let batch = project_otlp_spans(spans);
    let mut enc_hw = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let arch = EncodedHistory::encode(&batch, &binding, &mut enc_hw)
        .unwrap()
        .into_raw_bytes();
    let mut rh = read_work(&token);
    let reopened = ReopenedHistory::open(&arch, &binding, &mut rh).unwrap();
    let unrel = UnrelatedColumns::from_batch_without(&batch, &binding).unwrap();

    let mut tw_def = TextWork::observed(64 << 20);
    let _def =
        EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::none(), &mut rh, &mut tw_def)
            .unwrap();
    let baseline_tokens = tw_def.observations().unwrap().analyzed_tokens;

    let mut tw_opt = TextWork::observed(64 << 20);
    let opt_wyhx =
        EncodedHistoryText::encode_with(&reopened, HistoryTextOptIn::all(), &mut rh, &mut tw_opt)
            .unwrap()
            .into_raw_bytes();
    assert_eq!(
        tw_opt.observations().unwrap().analyzed_tokens,
        baseline_tokens
    );
    let opt_idx = ReopenedHistoryTextIndex::open_archive(
        &opt_wyhx,
        &binding,
        reopened.containing_field_id(),
        &mut tw_opt,
    )
    .unwrap();

    for (tok, expected_rows) in [("growtok0", 2), ("growtok17", 1), ("growtok79", 1)] {
        let hits = opt_idx
            .search_history(
                &reopened,
                &unrel,
                None,
                SearchRequest {
                    field: Field::ToolCallArguments,
                    roles: &[],
                    kinds: &[],
                    mode: Mode::Filter(Predicate::Token(tok)),
                },
                &mut rh,
                &mut tw_opt,
            )
            .unwrap();
        assert_eq!(hits.len(), expected_rows, "lost match for {tok}");
    }
    assert_eq!(tw_opt.held_bytes(), 0);

    // 2. Heavy \uXXXX escape stream (> 120 KiB raw, only ~20 KiB decoded) cancels within 64 KiB
    // raw input budget during unescaping, and 1_200 short JSON occurrences cancel during emission.
    let heavy_escape_json = format!(
        r#"[{{"role":"system","parts":[{{"type":"text","content":"{} escapeanchor"}}]}}]"#,
        r"\u0041".repeat(20_000)
    );
    let many_items: Vec<String> = (0..1_200).map(|i| format!(r#""emittok m{i}""#)).collect();
    let many_occ_json = format!("[{}]", many_items.join(","));
    let cancel_batch = project_otlp_spans(vec![otlp_span(
        0,
        vec![
            kv_str(GEN_AI_SYSTEM_INSTRUCTIONS, &heavy_escape_json),
            kv_str(GEN_AI_TOOL_CALL_ARGUMENTS, &many_occ_json),
        ],
    )]);
    let mut hw_c = HistoryWork::observed_with(64 << 20, 64 << 20, token.clone());
    let cancel_region = HistoryRegion::encode(&cancel_batch, &mut hw_c).unwrap();

    let h_tok = CancellationToken::new();
    let mut rh1 = read_work(&h_tok);
    let t_tok1 = CancellationToken::new();
    let mut tw1 = text_work(64 << 20, &t_tok1);
    tw1.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
    let err1 = cancel_region
        .search(
            SearchRequest {
                field: Field::SystemInstructions,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("escapeanchor")),
            },
            &mut rh1,
            &mut tw1,
        )
        .expect_err("heavy \\u0041 escape payload must cancel within WorkUnit::InputBytes");
    assert!(matches!(
        err1,
        CandidateError::Search(SearchError::Cancelled { .. })
    ));
    assert_eq!(tw1.held_bytes(), 0);
    assert_eq!(rh1.held_bytes(), 0);

    let mut rh2 = read_work(&h_tok);
    let t_tok2 = CancellationToken::new();
    let mut tw2 = text_work(64 << 20, &t_tok2);
    tw2.cancel_after_first_unit_for_test(WorkUnit::Candidates);
    let err2 = cancel_region
        .search(
            SearchRequest {
                field: Field::ToolCallArguments,
                roles: &[],
                kinds: &[],
                mode: Mode::Filter(Predicate::Token("emittok")),
            },
            &mut rh2,
            &mut tw2,
        )
        .expect_err("1_200-occurrence emission must cancel within WorkUnit::Candidates");
    assert!(matches!(
        err2,
        CandidateError::Search(SearchError::Cancelled { .. })
    ));
    assert_eq!(tw2.held_bytes(), 0);
    assert_eq!(rh2.held_bytes(), 0);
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
