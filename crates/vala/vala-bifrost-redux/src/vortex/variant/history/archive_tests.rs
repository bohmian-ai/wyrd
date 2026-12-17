use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::AsArray;
use arrow::datatypes::{Field, Schema};
use arrow::record_batch::RecordBatch;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wyrd_queue::variant::variant_cell_to_json;
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, KeyValueList, any_value::Value};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::{EncodedHistory, ReopenedHistory, UnrelatedColumns};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::tables::fields::PARQUET_FIELD_ID;
use crate::tables::traces::{default_span_history_binding, span_history_binding};
use crate::vortex::variant::history::{
    FieldBinding, HistoryBinding, HistoryError, HistoryRegion, HistoryShape, HistoryWork,
    LogicalField,
};

/// Project synthetic OTLP spans with `(attribute_key, attribute_value)` pairs into a canonical
/// `RecordBatch`.
///
/// # Panics
///
/// Panics if OTLP projection fails or rejects any fixture span.
fn make_batch(rows: &[Vec<(&str, &str)>]) -> RecordBatch {
    let spans = rows
        .iter()
        .enumerate()
        .map(|(i, attrs)| Span {
            trace_id: vec![2; 16],
            span_id: vec![u8::try_from(i + 1).expect("small fixture"); 8],
            name: "chat".to_owned(),
            kind: 3,
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_000_000_500,
            attributes: attrs
                .iter()
                .map(|(k, v)| KeyValue {
                    key: (*k).to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue((*v).to_owned())),
                    }),
                })
                .collect(),
            ..Default::default()
        })
        .collect();
    let (batch, outcome) = crate::tables::traces::project_resource_spans(
        &[ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
        None,
        32 << 20,
    )
    .expect("projection");
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// Format text slices into a canonical OTel GenAI messages JSON array string.
fn msgs_json(texts: &[&str]) -> String {
    let arr: Vec<_> = texts
        .iter()
        .map(|t| json!({"role": "user", "parts": [{"type": "text", "content": t}]}))
        .collect();
    serde_json::Value::Array(arr).to_string()
}

/// Rebuild `batch` with `PARQUET:field_id` stamped onto `col_name` (and sequential IDs on other
/// columns) and optionally rename `col_name` to `new_name`.
///
/// # Panics
///
/// Panics if `col_name` is missing or rebuilding the `RecordBatch` fails.
fn stamp_and_rename_column(
    batch: &RecordBatch,
    col_name: &str,
    new_name: &str,
    target_id: i32,
) -> RecordBatch {
    let schema = batch.schema();
    let mut next_id = 1000_i32;
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|field| {
            let mut updated = field.as_ref().clone();
            let id = if field.name() == col_name {
                updated = updated.with_name(new_name);
                target_id
            } else {
                next_id += 1;
                next_id
            };
            let mut meta = HashMap::from([(PARQUET_FIELD_ID.to_owned(), id.to_string())]);
            for (k, v) in updated.metadata() {
                if k != PARQUET_FIELD_ID {
                    meta.insert(k.clone(), v.clone());
                }
            }
            updated.with_metadata(meta)
        })
        .collect();
    RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
        batch.columns().to_vec(),
    )
    .expect("stamped batch")
}

/// Build a nested Variant object batch for `path` (e.g. `["a", "b", "c"]`) containing `msg`.
///
/// # Panics
///
/// Panics if `path` is empty or OTLP projection rejects the fixture span.
fn make_nested_batch(rows: &[(&[&str], &str)]) -> RecordBatch {
    let spans: Vec<Span> = rows
        .iter()
        .enumerate()
        .map(|(i, (path, msg))| {
            let mut val = Some(AnyValue {
                value: Some(Value::StringValue((*msg).to_owned())),
            });
            for seg in path[1..].iter().rev() {
                val = Some(AnyValue {
                    value: Some(Value::KvlistValue(KeyValueList {
                        values: vec![KeyValue {
                            key: (*seg).to_owned(),
                            value: val,
                        }],
                    })),
                });
            }
            Span {
                trace_id: vec![7; 16],
                span_id: vec![u8::try_from(i + 1).expect("small fixture"); 8],
                name: "chat".to_owned(),
                kind: 3,
                start_time_unix_nano: 1_700_000_000_000_000_000,
                end_time_unix_nano: 1_700_000_000_000_000_500,
                attributes: vec![KeyValue {
                    key: path[0].to_owned(),
                    value: val,
                }],
                ..Default::default()
            }
        })
        .collect();
    let (batch, outcome) = crate::tables::traces::project_resource_spans(
        &[ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
        None,
        32 << 20,
    )
    .expect("projection");
    assert_eq!(outcome.rejected_spans, 0);
    batch
}

/// Required write output exhaustion returns `HistoryError::Resource` and leaves
/// `work.held_bytes() == 0`.
///
/// # Panics
///
/// Panics if encoding, probe measurement, or resource exhaustion assertions fail.
#[test]
fn required_write_output_exhaustion_releases_all_charges() {
    let m1 = msgs_json(&["first"]);
    let m2 = msgs_json(&["first", "second"]);
    let batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
    ]);
    let binding = default_span_history_binding();

    let mut zero_grant = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let canonical_only =
        EncodedHistory::encode(&batch, &binding, &mut zero_grant).expect("canonical");
    let canonical_len = canonical_only.as_bytes().len();
    drop(canonical_only);
    assert_eq!(zero_grant.held_bytes(), 0);

    let mut zero_out = HistoryWork::observed_with(16 << 20, 0, CancellationToken::new());
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut zero_out),
        Err(HistoryError::Resource { .. })
    ));
    assert_eq!(zero_out.held_bytes(), 0);
    assert_eq!(zero_out.retained_bytes(), 0);

    let mut short_out =
        HistoryWork::observed_with(16 << 20, canonical_len - 1, CancellationToken::new());
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut short_out),
        Err(HistoryError::Resource { .. })
    ));
    assert_eq!(short_out.held_bytes(), 0);
    assert_eq!(short_out.retained_bytes(), 0);
}

/// Live retained output charge stays unchanged across 1-byte-short read refusal and retry,
/// and drops to 0 when `EncodedHistory` drops.
///
/// # Panics
///
/// Panics if encoding, decode, refusal/retry, or accounting assertions fail.
#[test]
fn live_retained_charge_with_one_byte_short_read_refusal_and_retry() {
    let m1 = msgs_json(&["a"]);
    let m2 = msgs_json(&["a", "b"]);
    let m3 = msgs_json(&["a", "b", "c"]);
    let batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
        vec![("gen_ai.input.messages", &m3)],
    ]);
    let binding = default_span_history_binding();
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let grant = 16 << 20;
    let mut work = HistoryWork::observed_with(grant, 16 << 20, CancellationToken::new());
    let encoded = EncodedHistory::encode(&batch, &binding, &mut work).expect("encode");
    let retained = work.retained_bytes();
    assert!(retained > 0);
    assert_eq!(work.held_bytes(), retained);
    assert_eq!(encoded.region_count(), 1);
    assert!(encoded.region_bytes(0).is_some());

    work.reset_observations();
    let reopened = ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work).expect("open");
    let decoded = reopened.decode(&unrelated, &mut work).expect("decode");
    assert_eq!(decoded.num_rows(), batch.num_rows());
    let peak = work.observations().expect("obs").peak_bytes;
    assert!(peak > 0);
    assert_eq!(work.retained_bytes(), retained);
    drop(reopened);
    assert_eq!(work.held_bytes(), retained);

    // Hold grant so only `peak - 1` bytes remain for reopen + decode.
    work.reset_observations();
    let competing = work.reserve_for_test(grant - (peak - 1)).expect("reserve");
    let err = (|| -> Result<RecordBatch, HistoryError> {
        let r = ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work)?;
        r.decode(&unrelated, &mut work)
    })();
    assert!(matches!(err, Err(HistoryError::Resource { .. })));
    let obs = work.observations().expect("obs");
    assert!(obs.refusals > 0);
    assert_eq!(obs.unadmitted_growths, 0);
    assert_eq!(obs.refused_growths, 0);
    assert_eq!(work.retained_bytes(), retained);
    assert_eq!(work.held_bytes(), retained + (grant - (peak - 1)));

    // Release competing reservation and retry on the exact same live archive.
    drop(competing);
    let reopened =
        ReopenedHistory::open(encoded.as_bytes(), &binding, &mut work).expect("reopen retry");
    let decoded = reopened
        .decode(&unrelated, &mut work)
        .expect("decode retry");
    for row in 0..batch.num_rows() {
        assert_eq!(
            variant_cell_to_json(
                decoded.column_by_name("attributes").expect("attr").as_ref(),
                row
            )
            .expect("actual"),
            variant_cell_to_json(
                batch.column_by_name("attributes").expect("attr").as_ref(),
                row
            )
            .expect("expected")
        );
    }
    drop(reopened);
    assert_eq!(work.retained_bytes(), retained);
    drop(encoded);
    assert_eq!(work.retained_bytes(), 0);
    assert_eq!(work.held_bytes(), 0);
}

/// Alternate bindings on `EncodedHistory` / `ReopenedHistory` isolate unselected paths even
/// when the selected key is missing, and `into_raw_bytes` detaches from `work.output`.
///
/// # Panics
///
/// Panics if encoding, occurrence isolation, decode, or corruption assertions fail.
#[test]
fn detached_archive_alternate_binding_and_corruption_checks() {
    let a = msgs_json(&["selected-only"]);
    let decoy = msgs_json(&["unselected-decoy"]);
    let batch = make_batch(&[
        vec![("alt.in", &a), ("gen_ai.input.messages", &decoy)],
        vec![("gen_ai.input.messages", &decoy)],
    ]);

    let alt_binding = span_history_binding(
        None,
        "attributes",
        vec![
            FieldBinding::new(
                LogicalField::Input,
                vec!["alt.in".to_owned()],
                HistoryShape::GenAiMessages,
            )
            .expect("field"),
        ],
    )
    .expect("alt binding");
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &alt_binding).expect("unrelated");

    let mut writer = HistoryWork::observed(16 << 20);
    let encoded = EncodedHistory::encode(&batch, &alt_binding, &mut writer).expect("encode");
    assert!(writer.retained_bytes() > 0);
    let raw = encoded.into_raw_bytes();
    assert_eq!(writer.retained_bytes(), 0);
    drop(writer);
    drop(batch);

    let mut reader = HistoryWork::observed(16 << 20);
    let reopened = ReopenedHistory::open(&raw, &alt_binding, &mut reader).expect("open");
    let occs: Vec<_> = reopened
        .occurrences(&mut reader)
        .expect("occs")
        .map(|r| r.expect("occ").text.to_owned())
        .collect();
    assert_eq!(occs, vec!["selected-only"]);

    let decoded = reopened.decode(&unrelated, &mut reader).expect("decode");
    assert_eq!(decoded.num_rows(), 2);
    let attr_col = decoded
        .column_by_name("attributes")
        .expect("attributes")
        .as_struct();
    assert_eq!(attr_col.num_columns(), 2);

    // Corrupting a parent link fails decode with Corrupt; corrupting part range fails open with Corrupt.
    let ep0 = reopened
        .endpoint(0, LogicalField::Input)
        .expect("ep")
        .expect("present");
    let parent_range = reopened.node_parent_field_range(ep0).expect("parent field");
    let mut corrupt_parent = raw.clone();
    corrupt_parent[parent_range].copy_from_slice(&ep0.index.to_le_bytes());
    let bad_parent =
        ReopenedHistory::open(&corrupt_parent, &alt_binding, &mut reader).expect("open");
    assert!(matches!(
        bad_parent.decode(&unrelated, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));

    let p0 = reopened
        .node_part_target(ep0, 0)
        .expect("slot")
        .expect("part");
    let part_range = reopened
        .part_payload_field_range(p0)
        .expect("part field range");
    let mut corrupt_part = raw;
    corrupt_part[part_range.start..part_range.start + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&corrupt_part, &alt_binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
}

/// Multi-segment nested Variant paths round-trip losslessly and yield occurrences only for
/// the bound nested path.
///
/// # Panics
///
/// Panics if OTLP projection, encoding, occurrence isolation, or decode assertions fail.
#[test]
fn nested_multi_segment_path_round_trips_and_isolates_unselected() {
    let in_msg = msgs_json(&["nested-in-1", "nested-in-2"]);
    let out_msg = msgs_json(&["nested-out-1"]);
    let decoy = msgs_json(&["top-level-decoy"]);
    let span = Span {
        trace_id: vec![9; 16],
        span_id: vec![1; 8],
        name: "chat".to_owned(),
        kind: 3,
        start_time_unix_nano: 1_700_000_000_000_000_000,
        end_time_unix_nano: 1_700_000_000_000_000_500,
        attributes: vec![
            KeyValue {
                key: "gen_ai.input.messages".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(decoy)),
                }),
            },
            KeyValue {
                key: "nested".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::KvlistValue(KeyValueList {
                        values: vec![KeyValue {
                            key: "chat".to_owned(),
                            value: Some(AnyValue {
                                value: Some(Value::KvlistValue(KeyValueList {
                                    values: vec![
                                        KeyValue {
                                            key: "input".to_owned(),
                                            value: Some(AnyValue {
                                                value: Some(Value::StringValue(in_msg)),
                                            }),
                                        },
                                        KeyValue {
                                            key: "output".to_owned(),
                                            value: Some(AnyValue {
                                                value: Some(Value::StringValue(out_msg)),
                                            }),
                                        },
                                    ],
                                })),
                            }),
                        }],
                    })),
                }),
            },
        ],
        ..Default::default()
    };
    let (batch, outcome) = crate::tables::traces::project_resource_spans(
        &[ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        }],
        None,
        32 << 20,
    )
    .expect("projection");
    assert_eq!(outcome.rejected_spans, 0);

    let binding = span_history_binding(
        None,
        "attributes",
        vec![
            FieldBinding::new(
                LogicalField::Input,
                vec!["nested".into(), "chat".into(), "input".into()],
                HistoryShape::GenAiMessages,
            )
            .expect("in"),
            FieldBinding::new(
                LogicalField::Output,
                vec!["nested".into(), "chat".into(), "output".into()],
                HistoryShape::GenAiMessages,
            )
            .expect("out"),
        ],
    )
    .expect("binding");
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let mut work = HistoryWork::observed(16 << 20);
    let encoded = EncodedHistory::encode(&batch, &binding, &mut work).expect("encode");
    let raw = encoded.into_raw_bytes();

    let mut reader = HistoryWork::observed(16 << 20);
    let reopened = ReopenedHistory::open(&raw, &binding, &mut reader).expect("open");
    let mut occs: Vec<_> = reopened
        .occurrences(&mut reader)
        .expect("occs")
        .map(|r| {
            let o = r.expect("occ");
            (o.field, o.message, o.text.to_owned())
        })
        .collect();
    occs.sort();
    assert_eq!(
        occs,
        vec![
            ("gen_ai.input.messages", 0, "nested-in-1".to_owned()),
            ("gen_ai.input.messages", 1, "nested-in-2".to_owned()),
            ("gen_ai.output.messages", 0, "nested-out-1".to_owned()),
        ]
    );

    let decoded = reopened.decode(&unrelated, &mut reader).expect("decode");
    assert_eq!(
        variant_cell_to_json(
            decoded.column_by_name("attributes").expect("attr").as_ref(),
            0
        )
        .expect("actual"),
        variant_cell_to_json(
            batch.column_by_name("attributes").expect("attr").as_ref(),
            0
        )
        .expect("expected")
    );
}

/// Stamped `PARQUET:field_id` is retained across `EncodedHistory::encode` even when encoded with
/// `default_span_history_binding`, rejects same-name/different-ID schemas and bindings, supports
/// renamed columns with matching stamped ID, and preserves unstamped defaults.
///
/// # Panics
///
/// Panics if encoding, identity enforcement, rename compatibility, or round-trip assertions fail.
#[test]
fn stamped_field_identity_preserved_across_encode_reopen_and_decode() {
    let m1 = msgs_json(&["stamped-one"]);
    let m2 = msgs_json(&["stamped-one", "stamped-two"]);
    let unstamped = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
    ]);
    let stamped_14 = stamp_and_rename_column(&unstamped, "attributes", "attributes", 14);
    let stamped_99 = stamp_and_rename_column(&unstamped, "attributes", "attributes", 99);
    let renamed_14 = stamp_and_rename_column(&unstamped, "attributes", "renamed_attributes", 14);

    let default_binding = default_span_history_binding();
    let mut work = HistoryWork::observed(16 << 20);
    let encoded = EncodedHistory::encode(&stamped_14, &default_binding, &mut work).expect("encode");
    let raw = encoded.into_raw_bytes();

    // Same name, different stamped ID rejected on open (both archive and standalone region).
    let binding_99 =
        span_history_binding(Some(99), "attributes", default_binding.fields().to_vec())
            .expect("99");
    assert!(matches!(
        ReopenedHistory::open(&raw, &binding_99, &mut work),
        Err(HistoryError::Input { .. })
    ));

    // Reopening with default binding retains stamped ID 14 and rejects schema stamped as ID 99.
    let reopened =
        ReopenedHistory::open(&raw, &default_binding, &mut work).expect("reopen default");
    assert_eq!(reopened.containing_field_id(), Some(14));
    let unrelated_99 =
        UnrelatedColumns::from_batch_without(&stamped_99, &binding_99).expect("unrelated 99");
    assert!(matches!(
        reopened.decode(&unrelated_99, &mut work),
        Err(HistoryError::Input { .. })
    ));
    drop(reopened);

    // Same stamped ID across renamed column succeeds at both open and decode.
    let binding_renamed_14 = HistoryBinding::new(
        Some(14),
        "renamed_attributes",
        default_binding.fields().to_vec(),
    )
    .expect("renamed 14");
    let unrelated_renamed_14 =
        UnrelatedColumns::from_batch_without(&renamed_14, &binding_renamed_14)
            .expect("unrelated renamed");
    let reopened_renamed =
        ReopenedHistory::open(&raw, &binding_renamed_14, &mut work).expect("open renamed");
    let decoded_renamed = reopened_renamed
        .decode(&unrelated_renamed_14, &mut work)
        .expect("decode renamed");
    assert_eq!(
        variant_cell_to_json(
            decoded_renamed
                .column_by_name("renamed_attributes")
                .expect("renamed col")
                .as_ref(),
            1
        )
        .expect("json"),
        variant_cell_to_json(
            stamped_14
                .column_by_name("attributes")
                .expect("orig col")
                .as_ref(),
            1
        )
        .expect("expected json")
    );
    drop(reopened_renamed);

    // Unstamped default path remains unstamped and resolves by column name.
    let a1 = HistoryRegion::encode(&unstamped, &mut work).expect("a1");
    assert_eq!(a1.binding().containing_field_id(), None);
    let a1_batch = a1.decode(&mut work).expect("a1 decode");
    assert_eq!(a1_batch.num_rows(), 2);
}

/// Long multi-segment bindings across multiple regions charge directory allocations to
/// `work.grant`, reject with zero heap allocations on zero-grant failures, keep live retained
/// output charged across refusal & recovery, and keep zero-optional-grant default paths working.
///
/// # Panics
///
/// Panics if multi-region setup, zero-allocation checks, or recovery assertions fail.
#[test]
fn zero_alloc_binding_validation_and_finite_grant_reopen() {
    let path: Vec<&str> = (0..16)
        .map(|i| match i {
            0 => "seg0",
            1 => "seg1",
            2 => "seg2",
            3 => "seg3",
            4 => "seg4",
            5 => "seg5",
            6 => "seg6",
            7 => "seg7",
            8 => "seg8",
            9 => "seg9",
            10 => "seg10",
            11 => "seg11",
            12 => "seg12",
            13 => "seg13",
            14 => "seg14",
            _ => "seg15",
        })
        .collect();
    let long_binding = span_history_binding(
        None,
        "attributes",
        vec![
            FieldBinding::new(
                LogicalField::Input,
                path.iter().map(|s| (*s).to_owned()).collect(),
                HistoryShape::GenAiMessages,
            )
            .expect("long path"),
        ],
    )
    .expect("binding");

    let m1 = msgs_json(&[&"first-msg-".repeat(120)]);
    let m2 = msgs_json(&[&"first-msg-".repeat(120), &"second-msg-".repeat(120)]);
    let m3 = msgs_json(&[&"third-msg-".repeat(120)]);
    let m4 = msgs_json(&[&"third-msg-".repeat(120), &"fourth-msg-".repeat(120)]);
    let batch = make_nested_batch(&[(&path, &m1), (&path, &m2), (&path, &m3), (&path, &m4)]);
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &long_binding).expect("unrelated");

    // Probe two-row working memory so a 4-row batch spills cleanly into multiple sealed regions.
    let two_row_batch = batch.slice(0, 2);
    let mut two_probe = HistoryWork::observed(16 << 20);
    let _two = EncodedHistory::encode(&two_row_batch, &long_binding, &mut two_probe)
        .expect("two-row encode");
    let two_peak = two_probe.observations().expect("obs").peak_bytes;

    let mut multi_work =
        HistoryWork::observed_with(two_peak + 1024, 16 << 20, CancellationToken::new());
    let encoded = EncodedHistory::encode(&batch, &long_binding, &mut multi_work).expect("encode");
    assert!(
        encoded.region_count() >= 2,
        "tight working grant must produce multiple regions (got {})",
        encoded.region_count()
    );
    let retained = multi_work.retained_bytes();
    assert!(retained > 0);

    // Zero-grant reopen rejects with Resource and zero uncharged path-proportional allocations
    // (fixed DataFusion pool error formatting is invariant across 1-segment and 16-segment paths),
    // leaving live retained output unchanged.
    let short_binding = default_span_history_binding();
    let short_batch = make_batch(&[vec![("gen_ai.input.messages", &m1)]]);
    let mut short_writer = HistoryWork::observed(16 << 20);
    let short_raw = EncodedHistory::encode(&short_batch, &short_binding, &mut short_writer)
        .expect("short encode")
        .into_raw_bytes();
    let mut zero_grant = HistoryWork::observed(0);
    // Warm up DataFusion pool once so fixed pool tracking state is initialized.
    assert!(matches!(
        ReopenedHistory::open(&short_raw, &short_binding, &mut zero_grant),
        Err(HistoryError::Resource { .. })
    ));
    let (short_res, short_allocs) = count_thread_allocations(|| {
        ReopenedHistory::open(&short_raw, &short_binding, &mut zero_grant)
    });
    assert!(matches!(short_res, Err(HistoryError::Resource { .. })));

    let (res, valid_allocs) = count_thread_allocations(|| {
        ReopenedHistory::open(encoded.as_bytes(), &long_binding, &mut zero_grant)
    });
    assert_eq!(
        valid_allocs, short_allocs,
        "zero-grant rejection must perform no path-proportional allocation"
    );
    assert!(matches!(res, Err(HistoryError::Resource { .. })));
    assert_eq!(multi_work.retained_bytes(), retained);

    let wrong_binding =
        span_history_binding(None, "resource_attributes", long_binding.fields().to_vec())
            .expect("wrong");
    let (mismatch, mismatch_allocs) = count_thread_allocations(|| {
        ReopenedHistory::open(encoded.as_bytes(), &wrong_binding, &mut zero_grant)
    });
    assert_eq!(mismatch_allocs, 0);
    assert!(matches!(mismatch, Err(HistoryError::Input { .. })));

    let mut malformed = encoded.as_bytes().to_vec();
    let dir_end = 53 + encoded.region_count() * 8;
    malformed[dir_end] = 7;
    let (bad, bad_allocs) = count_thread_allocations(|| {
        ReopenedHistory::open(&malformed, &long_binding, &mut zero_grant)
    });
    assert_eq!(bad_allocs, 0);
    assert!(matches!(bad, Err(HistoryError::Corrupt { .. })));

    // Recovery with positive grant charges directory on work.grant without altering work.output.
    multi_work.reset_observations();
    let reopened =
        ReopenedHistory::open(encoded.as_bytes(), &long_binding, &mut multi_work).expect("recover");
    let peak_dir = multi_work.observations().expect("obs").peak_bytes;
    assert!(peak_dir > 0);
    assert_eq!(multi_work.retained_bytes(), retained);
    drop(reopened);

    let mut read_work = HistoryWork::observed(16 << 20);
    let full_reopened =
        ReopenedHistory::open(encoded.as_bytes(), &long_binding, &mut read_work).expect("open");
    let decoded = full_reopened
        .decode(&unrelated, &mut read_work)
        .expect("decode");
    assert_eq!(decoded.num_rows(), 4);
    assert_eq!(multi_work.retained_bytes(), retained);
    drop(full_reopened);
    drop(encoded);
    assert_eq!(multi_work.held_bytes(), 0);
    assert_eq!(read_work.held_bytes(), 0);

    // Zero-optional-grant default path reuses the static binding cleanly.
    let a1_batch = make_batch(&[vec![("gen_ai.input.messages", &m1)]]);
    // Warm up static LazyLock once before asserting per-call allocation invariance.
    let _warm = default_span_history_binding();
    let mut a1_work = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let a1 = HistoryRegion::encode(&a1_batch, &mut a1_work).expect("a1 default");
    assert_eq!(a1.distinct_parts(), 0);
}

/// Escaped canonical text reservations left in `HistoryWork` are released upon entering
/// `ReopenedHistory::open` (and `ReopenedRegion::open`) so exact-fit reopens succeed.
///
/// # Panics
///
/// Panics if exact-fit measurement, escape charge observation, or reopen assertions fail.
#[test]
fn exact_fit_archive_and_region_reopen_after_escaped_canonical_walk() {
    let m1 = msgs_json(&["first"]);
    let m2 = msgs_json(&["first", "second"]);
    let esc = msgs_json(&["escaped\nline\twith\tescapes"]);
    let committed_batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
    ]);
    let canonical_batch = make_batch(&[vec![("gen_ai.input.messages", &esc)]]);
    let binding = default_span_history_binding();

    let mut writer = HistoryWork::observed(16 << 20);
    let encoded_committed =
        EncodedHistory::encode(&committed_batch, &binding, &mut writer).expect("encode");
    let raw_committed = encoded_committed.into_raw_bytes();

    let mut zero_grant = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let encoded_canonical =
        EncodedHistory::encode(&canonical_batch, &binding, &mut zero_grant).expect("encode canon");
    let raw_canonical = encoded_canonical.into_raw_bytes();

    // Probe exact grant needed to reopen the committed archive.
    let mut probe = HistoryWork::observed(16 << 20);
    let reopened = ReopenedHistory::open(&raw_committed, &binding, &mut probe).expect("probe open");
    let exact_fit = probe.observations().expect("obs").peak_bytes;
    assert!(exact_fit > 0);
    let region_slice = raw_committed[reopened.region_byte_range(0).expect("r0")].to_vec();
    drop(reopened);

    // Run an escaped canonical occurrence walk, leaving escapes lent on `exact`.
    let mut exact = HistoryWork::observed(exact_fit + 4096);
    let canon_view = ReopenedHistory::open(&raw_canonical, &binding, &mut exact).expect("open can");
    let texts: Vec<_> = canon_view
        .occurrences(&mut exact)
        .expect("occs")
        .map(|r| r.expect("occ").text.to_owned())
        .collect();
    assert_eq!(texts, vec!["escaped\nline\twith\tescapes"]);
    let escape_bytes = exact.held_bytes();
    assert!(
        escape_bytes > 0,
        "escaped canonical text remains held on work until next exclusive operation"
    );
    drop(canon_view);

    // Reserve all but `exact_fit` of the grant so `open` only fits once `release_escapes()` runs.
    let blocker = exact.reserve_for_test(4096).expect("reserve");
    let reopened = ReopenedHistory::open(&raw_committed, &binding, &mut exact)
        .expect("exact-fit archive open");
    assert_eq!(reopened.row_count(), 2);
    drop(reopened);

    let region =
        crate::vortex::variant::history::ReopenedRegion::open(&region_slice, &binding, &mut exact)
            .expect("standalone region open");
    assert_eq!(region.row_count(), 2);
    drop(blocker);
    assert_eq!(exact.held_bytes(), 0);

    // Cancelled open also clears any previously lent escaped-text charge cleanly.
    let cancel = CancellationToken::new();
    let mut cancel_work = HistoryWork::observed_with(exact_fit + 4096, 16 << 20, cancel.clone());
    let can_view =
        ReopenedHistory::open(&raw_canonical, &binding, &mut cancel_work).expect("open can");
    let _ = can_view
        .occurrences(&mut cancel_work)
        .expect("occs")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    assert!(cancel_work.held_bytes() > 0);
    drop(can_view);
    cancel.cancel();
    assert!(matches!(
        ReopenedHistory::open(&raw_committed, &binding, &mut cancel_work),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(cancel_work.held_bytes(), 0);
}

/// Optional archive finalization recovery obeys the exact 5-case budget contract.
///
/// # Panics
///
/// Panics if any of the 5 output budget cases `(a)`–`(e)` fail their invariant.
#[test]
fn optional_archive_finalization_fallback_five_case_table() {
    let m1 = msgs_json(&["alpha-message-text"]);
    let m2 = msgs_json(&["alpha-message-text", "beta-message-text"]);
    let m3 = msgs_json(&[
        "alpha-message-text",
        "beta-message-text",
        "gamma-message-text",
    ]);
    let batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
        vec![("gen_ai.input.messages", &m3)],
    ]);
    let binding = default_span_history_binding();
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    // (a) Ample grants -> shared archive succeeds, measuring peak output P.
    let mut work_a = HistoryWork::observed(16 << 20);
    let shared = EncodedHistory::encode(&batch, &binding, &mut work_a).expect("case (a)");
    assert!(shared.region_count() >= 1);
    let peak_p = work_a.observations().expect("obs a").peak_retained_bytes;
    drop(shared);
    assert_eq!(work_a.held_bytes(), 0);

    // (b) Zero optional grant + sufficient output -> canonical succeeds, measuring exact C.
    let mut work_b = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let canon_b = EncodedHistory::encode(&batch, &binding, &mut work_b).expect("case (b)");
    assert_eq!(canon_b.region_count(), 0);
    let cost_c = work_b.observations().expect("obs b").peak_retained_bytes;
    assert_eq!(cost_c, canon_b.as_bytes().len());
    assert!(cost_c < peak_p - 1, "shared assembly peak P exceeds C + 1");
    drop(canon_b);
    assert_eq!(work_b.held_bytes(), 0);

    // (c) Ample working grant + output = P - 1 -> drops optional regions and recovers canonical.
    let mut work_c = HistoryWork::observed_with(16 << 20, peak_p - 1, CancellationToken::new());
    let recovered = EncodedHistory::encode(&batch, &binding, &mut work_c).expect("case (c)");
    assert_eq!(recovered.region_count(), 0);
    let mut reader = HistoryWork::observed(16 << 20);
    let reopened =
        ReopenedHistory::open(recovered.as_bytes(), &binding, &mut reader).expect("open");
    let decoded = reopened.decode(&unrelated, &mut reader).expect("decode");
    assert_eq!(decoded.num_rows(), batch.num_rows());
    drop(reopened);
    drop(recovered);
    assert_eq!(work_c.held_bytes(), 0);

    // (d) Zero optional grant + output = C - 1 -> Resource and both pools at 0.
    let mut work_d = HistoryWork::observed_with(0, cost_c - 1, CancellationToken::new());
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut work_d),
        Err(HistoryError::Resource { .. })
    ));
    assert_eq!(work_d.held_bytes(), 0);
    assert_eq!(work_d.retained_bytes(), 0);

    // (e) Zero optional grant + output = exact C -> succeeds.
    let mut work_e = HistoryWork::observed_with(0, cost_c, CancellationToken::new());
    let exact_c = EncodedHistory::encode(&batch, &binding, &mut work_e).expect("case (e)");
    assert_eq!(exact_c.region_count(), 0);
    drop(exact_c);
    assert_eq!(work_e.held_bytes(), 0);
}

/// Cancellation fires and propagates cleanly (without entering canonical fallback) during
/// region sealing, canonical measurement, and final archive assembly.
///
/// # Panics
///
/// Panics if any cancellation phase fails to return `HistoryError::Cancelled` or leaks charges.
#[test]
fn cancellation_propagates_across_seal_canonical_measure_and_assembly() {
    let m1 = msgs_json(&["cancel-1"]);
    let m2 = msgs_json(&["cancel-1", "cancel-2"]);
    let batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
    ]);
    let binding = default_span_history_binding();

    // (a) Cancellation during final shared-region sealing.
    let mut work_seal = HistoryWork::observed(16 << 20);
    work_seal.cancel_on_seal_for_test();
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut work_seal),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(work_seal.held_bytes(), 0);
    assert_eq!(work_seal.retained_bytes(), 0);

    // (b) Cancellation during canonical measurement (both with live sealed regions & canonical-only).
    let mut work_meas_shared = HistoryWork::observed(16 << 20);
    work_meas_shared.cancel_on_canonical_measure_for_test();
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut work_meas_shared),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(work_meas_shared.held_bytes(), 0);
    assert_eq!(work_meas_shared.retained_bytes(), 0);

    let mut work_meas_canon = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    work_meas_canon.cancel_on_canonical_measure_for_test();
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut work_meas_canon),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(work_meas_canon.held_bytes(), 0);
    assert_eq!(work_meas_canon.retained_bytes(), 0);

    // (c) Cancellation during final archive assembly.
    let mut work_asm = HistoryWork::observed(16 << 20);
    work_asm.cancel_on_archive_assembly_for_test();
    assert!(matches!(
        EncodedHistory::encode(&batch, &binding, &mut work_asm),
        Err(HistoryError::Cancelled { .. })
    ));
    assert_eq!(work_asm.held_bytes(), 0);
    assert_eq!(work_asm.retained_bytes(), 0);
}

/// Complete, disjoint `0..row_count` coverage is enforced at `ReopenedHistory::open` before any
/// occurrence stream is opened.
///
/// # Panics
///
/// Panics if valid occurrence checks or corrupt coverage assertions fail.
#[test]
fn damaged_archive_coverage_rejected_at_open_before_occurrences() {
    let m1 = msgs_json(&["committed-1"]);
    let m2 = msgs_json(&["committed-1", "committed-2"]);
    let binding = default_span_history_binding();
    let mut work = HistoryWork::observed(16 << 20);

    // 1. Genuinely empty archive (row_count == 0) remains valid.
    let empty_batch = make_batch(&[]);
    let empty_raw = EncodedHistory::encode(&empty_batch, &binding, &mut work)
        .expect("empty encode")
        .into_raw_bytes();
    let reopened_empty =
        ReopenedHistory::open(&empty_raw, &binding, &mut work).expect("empty open");
    assert_eq!(
        reopened_empty
            .occurrences(&mut work)
            .expect("empty occs")
            .count(),
        0
    );
    drop(reopened_empty);

    // 2. Rows legitimately missing selected fields remain valid and yield 0 occurrences.
    let missing_batch = make_batch(&[vec![("other.attr", "ignored")]]);
    let missing_raw = EncodedHistory::encode(&missing_batch, &binding, &mut work)
        .expect("missing encode")
        .into_raw_bytes();
    let reopened_missing =
        ReopenedHistory::open(&missing_raw, &binding, &mut work).expect("missing open");
    assert_eq!(
        reopened_missing
            .occurrences(&mut work)
            .expect("missing occs")
            .count(),
        0
    );
    drop(reopened_missing);

    // 3. Valid committed archive yields positive occurrences; zeroing region_count rejects at open.
    let committed_batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
    ]);
    let committed_raw = EncodedHistory::encode(&committed_batch, &binding, &mut work)
        .expect("committed encode")
        .into_raw_bytes();
    let ok_comm = ReopenedHistory::open(&committed_raw, &binding, &mut work).expect("open ok");
    assert_eq!(ok_comm.occurrences(&mut work).expect("occs").count(), 3);
    drop(ok_comm);

    let mut zero_reg = committed_raw;
    zero_reg[16..20].copy_from_slice(&0_u32.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&zero_reg, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 4. Valid canonical archive yields occurrences; zeroing canonical_count, duplicating,
    // omitting, or overlapping row indices all reject with Corrupt at open.
    let mut zero_opt = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let canon_raw = EncodedHistory::encode(&committed_batch, &binding, &mut zero_opt)
        .expect("canon encode")
        .into_raw_bytes();
    let ok_can = ReopenedHistory::open(&canon_raw, &binding, &mut work).expect("open canon");
    assert_eq!(ok_can.occurrences(&mut work).expect("occs").count(), 3);
    drop(ok_can);

    let mut zero_can = canon_raw.clone();
    zero_can[29..33].copy_from_slice(&0_u32.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&zero_can, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));

    // Omitted / duplicated row coverage in canonical table: overwrite canonical row 1 index to 0.
    let canonical_table_off =
        u32::from_le_bytes(canon_raw[33..37].try_into().expect("off")) as usize;
    let mut dup_row = canon_raw.clone();
    dup_row[canonical_table_off + 24..canonical_table_off + 32]
        .copy_from_slice(&0_u64.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&dup_row, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));

    // Mixed archive (row 0 committed in region 0, row 1 canonical) -> overlapping row index (0 in both).
    let mixed_batch = make_batch(&[
        vec![("gen_ai.input.messages", &m1)],
        vec![("other.attr", "canonical-only")],
    ]);
    let mixed_raw = EncodedHistory::encode(&mixed_batch, &binding, &mut work)
        .expect("mixed encode")
        .into_raw_bytes();
    let mixed_canon_off = u32::from_le_bytes(mixed_raw[33..37].try_into().expect("off")) as usize;
    let mut overlap = mixed_raw;
    overlap[mixed_canon_off..mixed_canon_off + 8].copy_from_slice(&0_u64.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&overlap, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);
}

/// Encoding a stamped column with either an inferred or explicit stamped ID performs zero
/// path-proportional binding allocations across short and long paths, handles zero-optional-grant
/// canonical output and required-output refusal cleanly, and preserves `HistoryRegion` retention.
///
/// # Panics
///
/// Panics if fixture construction, allocation invariance checks, or retention assertions fail.
#[test]
fn stamped_encode_carries_field_id_without_path_proportional_allocations() {
    let long_path: Vec<&str> = (0..16)
        .map(|i| match i {
            0 => "p0",
            1 => "p1",
            2 => "p2",
            3 => "p3",
            4 => "p4",
            5 => "p5",
            6 => "p6",
            7 => "p7",
            8 => "p8",
            9 => "p9",
            10 => "p10",
            11 => "p11",
            12 => "p12",
            13 => "p13",
            14 => "p14",
            _ => "p15",
        })
        .collect();
    let long_fields = vec![
        FieldBinding::new(
            LogicalField::Input,
            long_path.iter().map(|s| (*s).to_owned()).collect(),
            HistoryShape::GenAiMessages,
        )
        .expect("long field"),
    ];
    let long_inferred = span_history_binding(None, "attributes", long_fields.clone()).expect("li");
    let long_explicit = span_history_binding(Some(14), "attributes", long_fields).expect("le");
    let short_inferred = default_span_history_binding();
    let short_explicit =
        span_history_binding(Some(14), "attributes", short_inferred.fields().to_vec()).expect("se");

    let m = msgs_json(&["stamped-zero-clone"]);
    let short_batch = stamp_and_rename_column(
        &make_batch(&[vec![("gen_ai.input.messages", &m)]]),
        "attributes",
        "attributes",
        14,
    );
    let long_batch = stamp_and_rename_column(
        &make_nested_batch(&[(&long_path, &m)]),
        "attributes",
        "attributes",
        14,
    );

    // Warm up static LazyLock and DataFusion pool state before measuring.
    let mut warm_work = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    drop(EncodedHistory::encode(&short_batch, &short_inferred, &mut warm_work).expect("warm"));
    assert_eq!(warm_work.held_bytes(), 0);

    // Zero-optional-grant canonical encode: allocation count does not scale with path length or
    // stamped ID inference vs explicit ID.
    let mut w_si = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let (res_si, allocs_si) = count_thread_allocations(|| {
        EncodedHistory::encode(&short_batch, &short_inferred, &mut w_si)
    });
    let arc_si = res_si.expect("si");
    assert_eq!(arc_si.region_count(), 0);
    let mut reader = HistoryWork::observed(16 << 20);
    assert_eq!(
        ReopenedHistory::open(arc_si.as_bytes(), &short_inferred, &mut reader)
            .expect("open si")
            .containing_field_id(),
        Some(14)
    );
    drop(arc_si);
    assert_eq!(w_si.held_bytes(), 0);

    let mut w_se = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let (res_se, allocs_se) = count_thread_allocations(|| {
        EncodedHistory::encode(&short_batch, &short_explicit, &mut w_se)
    });
    drop(res_se.expect("se"));
    assert_eq!(allocs_si, allocs_se);

    let mut w_li = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let (res_li, allocs_li) =
        count_thread_allocations(|| EncodedHistory::encode(&long_batch, &long_inferred, &mut w_li));
    let arc_li = res_li.expect("li");
    assert_eq!(
        ReopenedHistory::open(arc_li.as_bytes(), &long_inferred, &mut reader)
            .expect("open li")
            .containing_field_id(),
        Some(14)
    );
    drop(arc_li);
    assert_eq!(w_li.held_bytes(), 0);

    let mut w_le = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let (res_le, allocs_le) =
        count_thread_allocations(|| EncodedHistory::encode(&long_batch, &long_explicit, &mut w_le));
    drop(res_le.expect("le"));
    assert_eq!(allocs_li, allocs_le);
    assert_eq!(allocs_li, allocs_si);

    // Required-output refusal releases all charges and matches short vs long allocation counts.
    let mut w_short_refuse = HistoryWork::observed_with(0, 0, CancellationToken::new());
    let (r_sr, sr_allocs) = count_thread_allocations(|| {
        EncodedHistory::encode(&short_batch, &short_inferred, &mut w_short_refuse)
    });
    assert!(matches!(r_sr, Err(HistoryError::Resource { .. })));
    assert_eq!(w_short_refuse.held_bytes(), 0);

    let mut w_long_refuse = HistoryWork::observed_with(0, 0, CancellationToken::new());
    let (r_lr, lr_allocs) = count_thread_allocations(|| {
        EncodedHistory::encode(&long_batch, &long_inferred, &mut w_long_refuse)
    });
    assert!(matches!(r_lr, Err(HistoryError::Resource { .. })));
    assert_eq!(w_long_refuse.held_bytes(), 0);
    assert_eq!(lr_allocs, sr_allocs);

    // Default HistoryRegion::encode on a stamped batch retains Some(14) and releases cleanly on drop.
    let mut w_region = HistoryWork::observed(16 << 20);
    let region = HistoryRegion::encode(&short_batch, &mut w_region).expect("region encode");
    assert_eq!(region.containing_field_id(), Some(14));
    assert_eq!(region.binding().containing_field_id(), None);
    assert!(w_region.retained_bytes() > 0);
    drop(region);
    assert_eq!(w_region.held_bytes(), 0);
}

/// Duplicate or non-increasing region numbers are rejected with `HistoryError::Corrupt` at
/// `ReopenedHistory::open` (releasing charges), while legitimate gaps remain valid.
///
/// # Panics
///
/// Panics if multi-region setup, payload lookup checks, or corruption/gap assertions fail.
#[test]
fn duplicate_and_non_increasing_region_numbers_rejected_while_gaps_succeed() {
    let p_r0 = "region-zero-distinct-payload-".repeat(120);
    let p_r1 = "region-one-distinct-payload-".repeat(120);
    let m0 = msgs_json(&[&p_r0]);
    let m1 = msgs_json(&[&p_r0, &"region-zero-extra-".repeat(120)]);
    let m2 = msgs_json(&[&p_r1]);
    let m3 = msgs_json(&[&p_r1, &"region-one-extra-".repeat(120)]);
    let batch = make_batch(&[
        vec![("gen_ai.input.messages", &m0)],
        vec![("gen_ai.input.messages", &m1)],
        vec![("gen_ai.input.messages", &m2)],
        vec![("gen_ai.input.messages", &m3)],
    ]);
    let binding = default_span_history_binding();
    let unrelated = UnrelatedColumns::from_batch_without(&batch, &binding).expect("unrelated");

    let two_rows = batch.slice(0, 2);
    let mut probe = HistoryWork::observed(16 << 20);
    drop(EncodedHistory::encode(&two_rows, &binding, &mut probe).expect("probe"));
    let two_peak = probe.observations().expect("obs").peak_bytes;

    let mut writer =
        HistoryWork::observed_with(two_peak + 1024, 16 << 20, CancellationToken::new());
    let encoded = EncodedHistory::encode(&batch, &binding, &mut writer).expect("multi encode");
    assert!(encoded.region_count() >= 2);
    let raw = encoded.into_raw_bytes();

    // Undamaged endpoint-to-payload lookup resolves distinct payloads for rows in different regions.
    let mut reader = HistoryWork::observed(16 << 20);
    let reopened = ReopenedHistory::open(&raw, &binding, &mut reader).expect("open ok");
    let ep_r0 = reopened
        .endpoint(0, LogicalField::Input)
        .expect("ep r0")
        .expect("present");
    let ep_r1 = reopened
        .endpoint(2, LogicalField::Input)
        .expect("ep r1")
        .expect("present");
    assert_ne!(ep_r0.region, ep_r1.region);
    let part_r0 = reopened
        .node_part_target(ep_r0, 0)
        .expect("slot 0")
        .expect("part");
    let part_r1 = reopened
        .node_part_target(ep_r1, 0)
        .expect("slot 0")
        .expect("part");
    assert_eq!(
        reopened.part_text(part_r0).expect("text r0"),
        Some(p_r0.as_str())
    );
    assert_eq!(
        reopened.part_text(part_r1).expect("text r1"),
        Some(p_r1.as_str())
    );
    let r0_range = reopened.region_byte_range(0).expect("r0 range");
    let r1_range = reopened.region_byte_range(1).expect("r1 range");
    let r0_num = u64::from_le_bytes(
        raw[r0_range.start + 8..r0_range.start + 16]
            .try_into()
            .expect("8"),
    );
    drop(reopened);
    assert_eq!(reader.held_bytes(), 0);

    // Mutate ONLY the second region's header bytes 8..16 to duplicate the first region's number.
    let mut dup_num = raw.clone();
    dup_num[r1_range.start + 8..r1_range.start + 16].copy_from_slice(&r0_num.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&dup_num, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);

    // Mutate region numbers to be strictly decreasing (e.g. r0 = 2, r1 = 1) -> Corrupt.
    let mut decreasing = raw.clone();
    decreasing[r0_range.start + 8..r0_range.start + 16].copy_from_slice(&2_u64.to_le_bytes());
    decreasing[r1_range.start + 8..r1_range.start + 16].copy_from_slice(&1_u64.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&decreasing, &binding, &mut reader),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(reader.held_bytes(), 0);

    // A legitimate region-number gap (e.g. r0 = 0, r1 = 2) opens, reads, and decodes cleanly.
    let mut gap = raw;
    gap[r1_range.start + 8..r1_range.start + 16].copy_from_slice(&2_u64.to_le_bytes());
    let gap_reopened = ReopenedHistory::open(&gap, &binding, &mut reader).expect("gap opens");
    assert_eq!(gap_reopened.region(1).expect("r1").region_number(), 2);
    assert!(gap_reopened.occurrences(&mut reader).expect("occs").count() > 0);
    let decoded_gap = gap_reopened
        .decode(&unrelated, &mut reader)
        .expect("decode gap");
    assert_eq!(decoded_gap.num_rows(), 4);
    drop(gap_reopened);
    assert_eq!(reader.held_bytes(), 0);
}
