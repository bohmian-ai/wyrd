//! Acceptance tests for file-local exact identifier indexes, detached
//! reopening, trace metadata selection, 1-hop inbound-link timelines, and
//! conversation equality across hourly partitions.

use std::sync::Arc;
use std::time::Instant;

use arrow::array::{
    Array, ArrayRef, BinaryArray, FixedSizeBinaryArray, ListBuilder, StringArray, StructArray,
    StructBuilder,
};
use arrow::datatypes::{DataType, Field, Fields, Schema};
use arrow::record_batch::RecordBatch;
use datafusion::execution::memory_pool::MemoryPool;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, span::Link};

use super::format::{
    bloom_bitset_len_for_test, encode_bloom_for_test, inject_bloom_false_positive_for_test,
};
use super::traces::with_after_file_selection_hook_for_test;
use super::work::observe_raw_work_intervals_for_test;
use super::{
    DetachedIdentityRanges, EncodedIdentity, IdentityBinding, IdentityBuildOptions, IdentityError,
    IdentityWork, KeyShape, OwnedIdentityRanges, ReopenedIdentity, TraceFileSlice, VisibilityMask,
    WorkUnit, decode_span_bodies, exact_direct_linked_trace_walk, exact_lookup,
    resolve_conversation_across_files, resolve_direct_linked_traces, select_span_metadata,
    sort_span_batch_service_time, span_conversation_id_binding, span_incoming_link_binding,
    span_trace_id_binding,
};
use crate::oracle::fused::test_support::count_thread_allocation_stats;
use crate::tables::fields::PARQUET_FIELD_ID;
use crate::tables::traces::{TraceInput, project_resource_spans, project_trace_input};
use crate::vortex::text::{
    ChargeKind, exercise_diagnostic_operations_for_test,
    observe_diagnostic_operations_for_test as observe_text_diagnostics,
};

/// Specification for constructing one synthetic OTLP span in a test fixture.
struct SpanSpec<'a> {
    /// Owning 16-byte trace ID.
    trace_id: [u8; 16],
    /// 8-byte span ID.
    span_id: [u8; 8],
    /// Span operation name.
    name: &'a str,
    /// Service name placed in resource attributes.
    service: &'a str,
    /// Start timestamp in UTC nanoseconds.
    start_ns: i64,
    /// Optional `gen_ai.conversation.id` attribute.
    conversation_id: Option<&'a str>,
    /// Optional body text placed into `gen_ai.input.messages` Variant attributes.
    body_text: Option<&'a str>,
    /// Outgoing link target trace IDs.
    links: &'a [[u8; 16]],
}

/// Builds a deterministic 16-byte trace identifier whose final byte is `last_byte`.
const fn trace_id_with_tail(prefix: u8, last_byte: u8) -> [u8; 16] {
    [
        prefix, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0, 0xe0,
        last_byte,
    ]
}

/// Builds a deterministic 8-byte span identifier.
const fn span_id(tag: u8, seq: u8) -> [u8; 8] {
    [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, tag, seq]
}

/// Projects OTLP span specs into a service/time-ordered canonical Arrow batch.
///
/// # Panics
///
/// Panics if OTLP projection rejects any fixture span or sorting fails.
fn build_projected_span_batch(specs: &[SpanSpec<'_>], use_trace_input: bool) -> RecordBatch {
    let mut resource_spans = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.iter().enumerate() {
        let mut attrs = Vec::new();
        if let Some(conv) = spec.conversation_id {
            attrs.push(KeyValue {
                key: "gen_ai.conversation.id".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(conv.to_owned())),
                }),
            });
        }
        if let Some(body) = spec.body_text {
            let messages = json!([{
                "role": "user",
                "parts": [{"type": "text", "content": body}]
            }])
            .to_string();
            attrs.push(KeyValue {
                key: "gen_ai.input.messages".to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(messages)),
                }),
            });
        }
        let links = spec
            .links
            .iter()
            .enumerate()
            .map(|(link_idx, target)| Link {
                trace_id: target.to_vec(),
                span_id: span_id(0xaa, u8::try_from(link_idx + 1).expect("small link count"))
                    .to_vec(),
                ..Default::default()
            })
            .collect();

        let span = Span {
            trace_id: spec.trace_id.to_vec(),
            span_id: spec.span_id.to_vec(),
            name: spec.name.to_owned(),
            kind: 3,
            start_time_unix_nano: u64::try_from(spec.start_ns).expect("non-negative timestamp"),
            end_time_unix_nano: u64::try_from(spec.start_ns + 500).expect("non-negative timestamp"),
            attributes: attrs,
            links,
            ..Default::default()
        };

        resource_spans.push(ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    KeyValue {
                        key: "service.name".to_owned(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue(spec.service.to_owned())),
                        }),
                    },
                    KeyValue {
                        key: "service.version".to_owned(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("1.0.0".to_owned())),
                        }),
                    },
                    KeyValue {
                        key: "deployment.environment.name".to_owned(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("prod".to_owned())),
                        }),
                    },
                ],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: format!("scope-{idx}"),
                    ..Default::default()
                }),
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        });
    }

    let (batch, outcome) = if use_trace_input {
        let input = TraceInput::from_generated(&resource_spans);
        project_trace_input(&input, None, 32 << 20).expect("trace input projection")
    } else {
        project_resource_spans(&resource_spans, None, 32 << 20).expect("resource spans projection")
    };
    assert_eq!(outcome.rejected_spans, 0);
    assert_eq!(
        outcome.accepted_spans,
        i64::try_from(specs.len()).expect("small batch")
    );
    sort_span_batch_service_time(&batch).expect("service/time sort")
}

/// Encodes one index from `batch`, converts to detached owned byte vectors,
/// and drops all builder/encoded state.
///
/// # Panics
///
/// Panics if encoding fails.
fn encode_detached(
    batch: &RecordBatch,
    binding: &IdentityBinding,
    enable_bloom: bool,
) -> OwnedIdentityRanges {
    let mut work = IdentityWork::bounded(16 << 20);
    let encoded = EncodedIdentity::encode(
        batch,
        binding,
        IdentityBuildOptions { enable_bloom },
        &mut work,
    )
    .expect("encode identity index");
    let owned = encoded.into_owned_ranges();
    assert_eq!(work.held_bytes(), 0);
    owned
}

/// Verifies reservation invariants after positive allocation work.
///
/// # Panics
///
/// Panics if positive admissions/growths/peak were not observed, if any
/// unadmitted or refused buffer growth occurred, or if peak exceeded the
/// caller's finite grant.
fn assert_charged(work: &IdentityWork) {
    let obs = work.observations().expect("observations enabled");
    assert!(obs.admissions > 0);
    assert!(obs.growths > 0);
    assert!(obs.peak_bytes > 0);
    assert_eq!(obs.unadmitted_growths, 0);
    assert_eq!(obs.refused_growths, 0);
    assert!(obs.peak_bytes <= work.grant_bytes());
}

/// Verifies no unadmitted or refused growth occurred during a failure path.
///
/// # Panics
///
/// Panics if any unadmitted or refused buffer growth occurred or peak exceeded
/// the caller's grant.
fn assert_no_unadmitted_growth(work: &IdentityWork) {
    let obs = work.observations().expect("observations enabled");
    assert_eq!(obs.unadmitted_growths, 0);
    assert_eq!(obs.refused_growths, 0);
    assert!(obs.peak_bytes <= work.grant_bytes());
}

/// Locates traces across two hourly span batches using detached ranges,
/// distinguishing trace IDs that differ only in the last byte, reading
/// metadata without decoding message bodies (with a positive body-decode
/// control), matching absent-coverage exact fallback, and rejecting damaged
/// required ranges without fallback or leaked grants.
///
/// # Panics
///
/// Panics when any assertion fails.
#[test]
fn locate_trace_across_two_hours_with_last_byte_parity_and_metadata_only_reads() {
    let trace_a = trace_id_with_tail(0x11, 0x01);
    let trace_b = trace_id_with_tail(0x11, 0x02);
    let trace_missing = trace_id_with_tail(0x11, 0x03);

    let hour1_start = 1_700_000_000_000_000_000_i64;
    let hour2_start = hour1_start + 3_600_000_000_000_i64;

    let batch_h1 = build_projected_span_batch(
        &[
            SpanSpec {
                trace_id: trace_a,
                span_id: span_id(1, 1),
                name: "h1-a-early",
                service: "api",
                start_ns: hour1_start + 100,
                conversation_id: None,
                body_text: Some("secret-body-a1"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_b,
                span_id: span_id(2, 1),
                name: "h1-b",
                service: "api",
                start_ns: hour1_start + 200,
                conversation_id: None,
                body_text: Some("secret-body-b1"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_a,
                span_id: span_id(1, 2),
                name: "h1-a-late",
                service: "worker",
                start_ns: hour1_start + 300,
                conversation_id: None,
                body_text: Some("secret-body-a2"),
                links: &[],
            },
        ],
        false,
    );

    let batch_h2 = build_projected_span_batch(
        &[
            SpanSpec {
                trace_id: trace_b,
                span_id: span_id(2, 2),
                name: "h2-b",
                service: "api",
                start_ns: hour2_start + 100,
                conversation_id: None,
                body_text: Some("secret-body-b2"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_a,
                span_id: span_id(1, 3),
                name: "h2-a",
                service: "worker",
                start_ns: hour2_start + 200,
                conversation_id: None,
                body_text: Some("secret-body-a3"),
                links: &[],
            },
        ],
        true,
    );

    let trace_binding = span_trace_id_binding(None).expect("trace binding");
    let ranges_h1 = encode_detached(&batch_h1, &trace_binding, true);
    let ranges_h2 = encode_detached(&batch_h2, &trace_binding, true);
    let ranges_h1_no_bloom = encode_detached(&batch_h1, &trace_binding, false);

    // Clone only expected metadata/body snapshots for detached verification,
    // then verify lookups succeed purely from detached bytes without the
    // builder or input batch in scope for the lookup itself.
    let expected_h1_a = {
        let mut exact_work = IdentityWork::observed(8 << 20);
        let rows = exact_lookup(&batch_h1, &trace_binding, &trace_a, None, &mut exact_work)
            .expect("exact h1 trace_a");
        let obs = exact_work.observations().expect("obs");
        assert!(obs.exact_fallback_scans > 0);
        assert!(obs.full_key_comparisons > 0);
        assert_eq!(obs.body_decodes, 0);
        rows.into_owned_vec()
    };
    let expected_h1_b = {
        let mut exact_work = IdentityWork::bounded(8 << 20);
        exact_lookup(&batch_h1, &trace_binding, &trace_b, None, &mut exact_work)
            .expect("exact h1 trace_b")
            .into_owned_vec()
    };
    let expected_h2_a = {
        let mut exact_work = IdentityWork::bounded(8 << 20);
        exact_lookup(&batch_h2, &trace_binding, &trace_a, None, &mut exact_work)
            .expect("exact h2 trace_a")
            .into_owned_vec()
    };
    let expected_h2_b = {
        let mut exact_work = IdentityWork::bounded(8 << 20);
        exact_lookup(&batch_h2, &trace_binding, &trace_b, None, &mut exact_work)
            .expect("exact h2 trace_b")
            .into_owned_vec()
    };

    // Reopen purely from detached immutable bytes (no batch or builder).
    let (h1_a, h1_b, h2_a, h2_b) = {
        let mut work = IdentityWork::observed(8 << 20);
        let reopened_h1 =
            ReopenedIdentity::open(ranges_h1.as_detached(), &trace_binding, &mut work)
                .expect("reopen h1");
        let reopened_h2 =
            ReopenedIdentity::open(ranges_h2.as_detached(), &trace_binding, &mut work)
                .expect("reopen h2");

        let found_h1_a = reopened_h1
            .lookup(&trace_a, None, &mut work)
            .expect("lookup h1 a");
        let found_h1_b = reopened_h1
            .lookup(&trace_b, None, &mut work)
            .expect("lookup h1 b");
        let found_h2_a = reopened_h2
            .lookup(&trace_a, None, &mut work)
            .expect("lookup h2 a");
        let found_h2_b = reopened_h2
            .lookup(&trace_b, None, &mut work)
            .expect("lookup h2 b");

        let obs = work.observations().expect("obs");
        assert!(obs.bloom_probes >= 4);
        assert!(obs.lookup_range_reads >= 8);
        assert!(obs.full_key_comparisons >= 4);
        assert_eq!(obs.exact_fallback_scans, 0);
        assert_eq!(obs.body_decodes, 0);
        assert_charged(&work);

        // Missing ID differing only at the last byte is rejected cleanly.
        work.reset_observations();
        let miss = reopened_h1
            .lookup(&trace_missing, None, &mut work)
            .expect("missing key");
        assert!(miss.is_empty());
        let miss_obs = work.observations().expect("obs");
        assert_eq!(miss_obs.bloom_probes, 1);

        // Without Bloom, full-key comparison still proves the last-byte miss.
        let reopened_no_bloom =
            ReopenedIdentity::open(ranges_h1_no_bloom.as_detached(), &trace_binding, &mut work)
                .expect("reopen no bloom");
        work.reset_observations();
        let miss_exact = reopened_no_bloom
            .lookup(&trace_missing, None, &mut work)
            .expect("missing key without bloom");
        assert!(miss_exact.is_empty());
        let no_bloom_obs = work.observations().expect("obs");
        assert_eq!(no_bloom_obs.bloom_probes, 0);
        assert!(no_bloom_obs.lookup_range_reads > 0);
        assert!(no_bloom_obs.full_key_comparisons > 0);
        assert_no_unadmitted_growth(&work);

        // Positive false-positive control: Bloom says maybe-present for trace_missing,
        // so directory lookup runs and rejects it via full 16-byte equality.
        let mut fp_ranges = ranges_h1.clone();
        inject_bloom_false_positive_for_test(
            fp_ranges.bloom.as_mut().expect("bloom present"),
            &trace_missing,
        );
        let reopened_fp =
            ReopenedIdentity::open(fp_ranges.as_detached(), &trace_binding, &mut work)
                .expect("reopen bloom false positive");
        work.reset_observations();
        let fp_miss = reopened_fp
            .lookup(&trace_missing, None, &mut work)
            .expect("false positive still rejected by full key comparison");
        assert!(fp_miss.is_empty());
        let fp_obs = work.observations().expect("obs");
        assert_eq!(fp_obs.bloom_probes, 1);
        assert_eq!(fp_obs.bloom_pruned, 0);
        assert_eq!(fp_obs.lookup_range_reads, 1);
        assert!(fp_obs.full_key_comparisons > 0);
        assert_no_unadmitted_growth(&work);

        (
            found_h1_a.into_owned_vec(),
            found_h1_b.into_owned_vec(),
            found_h2_a.into_owned_vec(),
            found_h2_b.into_owned_vec(),
        )
    };

    assert_eq!(h1_a, expected_h1_a);
    assert_eq!(h1_b, expected_h1_b);
    assert_eq!(h2_a, expected_h2_a);
    assert_eq!(h2_b, expected_h2_b);
    assert_eq!(h1_b, vec![0]);
    assert_eq!(h1_a, vec![1, 2]);
    assert_eq!(h2_a.len(), 1);
    assert_eq!(h2_b.len(), 1);
    // Ensure trace_a and trace_b never collide despite sharing 15 of 16 bytes.
    assert!(h1_a.iter().all(|row| !h1_b.contains(row)));

    // Metadata selection must decode zero message bodies; positive control
    // proves body_decodes > 0 when message bodies are decoded.
    let mut proj_work = IdentityWork::observed(8 << 20);
    let meta_h1 = select_span_metadata(&batch_h1, &h1_a, &mut proj_work).expect("metadata h1");
    let meta_h2 = select_span_metadata(&batch_h2, &h2_a, &mut proj_work).expect("metadata h2");
    assert_eq!(meta_h1.len(), 2);
    assert_eq!(meta_h2.len(), 1);
    assert!(meta_h1.iter().all(|row| row.trace_id == trace_a));
    assert_eq!(meta_h2[0].trace_id, trace_a);
    assert_eq!(proj_work.observations().expect("obs").body_decodes, 0);

    let bodies_h1 = decode_span_bodies(&batch_h1, &h1_a, &mut proj_work).expect("decode bodies");
    assert_eq!(bodies_h1.len(), 2);
    assert_eq!(proj_work.observations().expect("obs").body_decodes, 2);
    let rendered = bodies_h1
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("secret-body-a1"));
    assert!(rendered.contains("secret-body-a2"));
    drop((meta_h1, meta_h2, bodies_h1));
    assert_eq!(proj_work.held_bytes(), 0);

    // Damaged required ranges must fail terminally and release all grants.
    let mut bad_meta = ranges_h1.clone();
    bad_meta.metadata[10] ^= 0xff;
    let mut err_work = IdentityWork::observed(8 << 20);
    assert!(matches!(
        ReopenedIdentity::open(bad_meta.as_detached(), &trace_binding, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    let mut bad_dir_header = ranges_h1.clone();
    bad_dir_header.key_directory[1] ^= 0xff;
    assert!(matches!(
        ReopenedIdentity::open(bad_dir_header.as_detached(), &trace_binding, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    // Corrupting a directory page payload passes O(1) open() and fails lazily when touched.
    let mut bad_dir_page = ranges_h1_no_bloom.clone();
    let dir_last = bad_dir_page.key_directory.len() - 1;
    bad_dir_page.key_directory[dir_last] ^= 0xff;
    let reopened_bad_dir_page =
        ReopenedIdentity::open(bad_dir_page.as_detached(), &trace_binding, &mut err_work)
            .expect("header still valid for O(1) open");
    assert!(matches!(
        reopened_bad_dir_page.lookup(&trace_a, None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    let mut bad_row_ids_len = ranges_h1.clone();
    bad_row_ids_len.row_ids.pop();
    assert!(matches!(
        ReopenedIdentity::open(bad_row_ids_len.as_detached(), &trace_binding, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    // Corrupt a consumed row coordinate inside a readable row_ids range to an
    // out-of-range coordinate (using no-Bloom so lookup deterministically reads it).
    let mut bad_row_coord = ranges_h1_no_bloom.clone();
    let last_row_offset = bad_row_coord.row_ids.len() - 4;
    bad_row_coord.row_ids[last_row_offset..].copy_from_slice(&u32::MAX.to_le_bytes());
    let reopened_bad_row =
        ReopenedIdentity::open(bad_row_coord.as_detached(), &trace_binding, &mut err_work)
            .expect("header still valid");
    assert!(matches!(
        reopened_bad_row.lookup(&trace_b, None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    // Flip the low bit of B's singleton coordinate (0 -> 1, a valid in-range row
    // belonging to trace_a) in readable row_ids without touching headers.
    let mut swapped_coord = ranges_h1_no_bloom.clone();
    let b_offset = swapped_coord.row_ids.len() - 4;
    assert_eq!(
        u32::from_le_bytes([
            swapped_coord.row_ids[b_offset],
            swapped_coord.row_ids[b_offset + 1],
            swapped_coord.row_ids[b_offset + 2],
            swapped_coord.row_ids[b_offset + 3],
        ]),
        0
    );
    swapped_coord.row_ids[b_offset] ^= 0x01;
    let reopened_swapped =
        ReopenedIdentity::open(swapped_coord.as_detached(), &trace_binding, &mut err_work)
            .expect("header remains valid before consumed payload check");
    assert!(matches!(
        reopened_swapped.lookup(&trace_b, None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    // Subsequent lookup on intact ranges succeeds cleanly after corruption.
    let reopened_intact = ReopenedIdentity::open(
        ranges_h1_no_bloom.as_detached(),
        &trace_binding,
        &mut err_work,
    )
    .expect("intact reopen");
    let intact_b = reopened_intact
        .lookup(&trace_b, None, &mut err_work)
        .expect("intact lookup");
    assert_eq!(&*intact_b, &[0]);
    drop(intact_b);
    assert_eq!(err_work.held_bytes(), 0);

    // Also corrupt a consumed row coordinate inside a multi-row entry so it is
    // non-ascending (duplicate row 1 in trace_a's two-row list).
    let mut non_ascending = ranges_h1_no_bloom;
    let first_entry_offset = 12;
    let dup_row = u32::from_le_bytes([
        non_ascending.row_ids[first_entry_offset],
        non_ascending.row_ids[first_entry_offset + 1],
        non_ascending.row_ids[first_entry_offset + 2],
        non_ascending.row_ids[first_entry_offset + 3],
    ]);
    non_ascending.row_ids[first_entry_offset + 4..first_entry_offset + 8]
        .copy_from_slice(&dup_row.to_le_bytes());
    let reopened_non_asc =
        ReopenedIdentity::open(non_ascending.as_detached(), &trace_binding, &mut err_work)
            .expect("header still valid");
    assert!(matches!(
        reopened_non_asc.lookup(&trace_a, None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);
}

/// Resolves 1-hop inbound links and midnight-crossing conversations across two
/// hourly batches, applying visibility before deriving linking trace IDs,
/// excluding hidden witness siblings and indirect links, avoiding duplicates,
/// preserving service/time layout, refusing/cancelling before growth, and
/// proving zero diagnostic overhead when observations are disabled.
///
/// # Panics
///
/// Panics when any assertion fails.
#[test]
fn follow_direct_links_and_midnight_conversations_with_visibility_first_and_work_bounds() {
    let trace_t = trace_id_with_tail(0x22, 0x01);
    let trace_u = trace_id_with_tail(0x22, 0x02);
    let trace_w = trace_id_with_tail(0x22, 0x03);
    let trace_v = trace_id_with_tail(0x22, 0x04);
    let trace_other = trace_id_with_tail(0x22, 0x05);

    // 2023-11-14T23:55:00Z and 2023-11-15T00:05:00Z (crossing UTC midnight).
    let before_midnight = 1_700_006_100_000_000_000_i64;
    let after_midnight = before_midnight + 600_000_000_000_i64;

    // Hour 1:
    // - visible T spans
    // - visible U span with duplicate links to T
    // - hidden W span with a single link to T
    // - visible V span linking ONLY to U
    // - conversation turns crossing midnight plus null conversation IDs
    let batch_h1 = build_projected_span_batch(
        &[
            SpanSpec {
                trace_id: trace_t,
                span_id: span_id(1, 1),
                name: "t-h1-1",
                service: "alpha",
                start_ns: before_midnight + 100,
                conversation_id: Some("conv-midnight"),
                body_text: Some("turn-1"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_u,
                span_id: span_id(2, 1),
                name: "u-h1-dup-links",
                service: "beta",
                start_ns: before_midnight + 200,
                conversation_id: None,
                body_text: Some("u-body"),
                links: &[trace_t, trace_t],
            },
            SpanSpec {
                trace_id: trace_w,
                span_id: span_id(3, 1),
                name: "w-h1-hidden-witness",
                service: "gamma",
                start_ns: before_midnight + 300,
                conversation_id: Some("conv-other"),
                body_text: Some("w-hidden-body"),
                links: &[trace_t],
            },
            SpanSpec {
                trace_id: trace_v,
                span_id: span_id(4, 1),
                name: "v-h1-indirect",
                service: "delta",
                start_ns: before_midnight + 400,
                conversation_id: None,
                body_text: Some("v-body"),
                links: &[trace_u],
            },
            SpanSpec {
                trace_id: trace_t,
                span_id: span_id(1, 2),
                name: "t-h1-2",
                service: "zeta",
                start_ns: before_midnight + 500,
                conversation_id: None,
                body_text: Some("t-second"),
                links: &[],
            },
        ],
        false,
    );

    // Hour 2:
    // - visible T span
    // - visible UNLINKED U sibling
    // - visible UNLINKED W sibling (must be excluded since W's only witness link in H1 is hidden)
    // - conversation turn 2 + retry after midnight + missing/null ID span
    let batch_h2 = build_projected_span_batch(
        &[
            SpanSpec {
                trace_id: trace_t,
                span_id: span_id(1, 3),
                name: "t-h2",
                service: "alpha",
                start_ns: after_midnight + 100,
                conversation_id: Some("conv-midnight"),
                body_text: Some("turn-2"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_u,
                span_id: span_id(2, 2),
                name: "u-h2-unlinked-sibling",
                service: "beta",
                start_ns: after_midnight + 200,
                conversation_id: None,
                body_text: Some("u-sibling"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_w,
                span_id: span_id(3, 2),
                name: "w-h2-unlinked-sibling",
                service: "gamma",
                start_ns: after_midnight + 300,
                conversation_id: Some("conv-other"),
                body_text: Some("w-visible-sibling"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_other,
                span_id: span_id(5, 1),
                name: "retry-after-midnight",
                service: "omega",
                start_ns: after_midnight + 400,
                conversation_id: Some("conv-midnight"),
                body_text: Some("turn-2-retry"),
                links: &[],
            },
            SpanSpec {
                trace_id: trace_v,
                span_id: span_id(4, 2),
                name: "v-h2-indirect-and-null-conv",
                service: "zzz",
                start_ns: after_midnight + 500,
                conversation_id: None,
                body_text: Some("null-conv"),
                links: &[trace_u],
            },
        ],
        true,
    );

    // Hide ONLY W's witness span in Hour 1 by matching its span_id in sorted row order.
    let h1_span_ids = batch_h1
        .column_by_name("span_id")
        .expect("span_id")
        .as_any()
        .downcast_ref::<FixedSizeBinaryArray>()
        .expect("FixedSizeBinary");
    let hidden_w_id = span_id(3, 1);
    let vis_h1_flags: Vec<bool> = (0..batch_h1.num_rows())
        .map(|row| h1_span_ids.value(row) != hidden_w_id)
        .collect();
    let vis_h1 = VisibilityMask::from_booleans(&vis_h1_flags);
    let vis_h2 = VisibilityMask::all_visible(batch_h2.num_rows());

    let trace_binding = span_trace_id_binding(None).expect("trace binding");
    let link_binding = span_incoming_link_binding(None, None).expect("link binding");
    let conv_binding = span_conversation_id_binding(None).expect("conversation binding");

    let h1_trace_bytes = encode_detached(&batch_h1, &trace_binding, true);
    let h1_link_bytes = encode_detached(&batch_h1, &link_binding, true);
    let h1_conv_bytes = encode_detached(&batch_h1, &conv_binding, true);
    let h2_trace_bytes = encode_detached(&batch_h2, &trace_binding, true);
    let h2_link_bytes = encode_detached(&batch_h2, &link_binding, true);
    let h2_conv_bytes = encode_detached(&batch_h2, &conv_binding, true);

    let mut work = IdentityWork::observed(16 << 20);
    let h1_trace_reopened =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut work)
            .expect("reopen h1 trace");
    let h1_link_reopened =
        ReopenedIdentity::open(h1_link_bytes.as_detached(), &link_binding, &mut work)
            .expect("reopen h1 link");
    let h1_conv_reopened =
        ReopenedIdentity::open(h1_conv_bytes.as_detached(), &conv_binding, &mut work)
            .expect("reopen h1 conv");
    let h2_trace_reopened =
        ReopenedIdentity::open(h2_trace_bytes.as_detached(), &trace_binding, &mut work)
            .expect("reopen h2 trace");
    let h2_link_reopened =
        ReopenedIdentity::open(h2_link_bytes.as_detached(), &link_binding, &mut work)
            .expect("reopen h2 link");
    let h2_conv_reopened =
        ReopenedIdentity::open(h2_conv_bytes.as_detached(), &conv_binding, &mut work)
            .expect("reopen h2 conv");

    let files = [
        TraceFileSlice {
            batch: &batch_h1,
            visibility: &vis_h1,
            trace_id_index: Some(&h1_trace_reopened),
            incoming_link_index: Some(&h1_link_reopened),
            conversation_id_index: Some(&h1_conv_reopened),
        },
        TraceFileSlice {
            batch: &batch_h2,
            visibility: &vis_h2,
            trace_id_index: Some(&h2_trace_reopened),
            incoming_link_index: Some(&h2_link_reopened),
            conversation_id_index: Some(&h2_conv_reopened),
        },
    ];

    // 1) Resolve 1-hop inbound-linked timeline across both hours.
    work.reset_observations();
    let indexed_timeline =
        resolve_direct_linked_traces(&files, trace_t, &trace_binding, &link_binding, &mut work)
            .expect("indexed timeline");
    let timeline_obs = work.observations().expect("obs").clone();
    assert!(timeline_obs.lookup_range_reads > 0);
    assert!(timeline_obs.full_key_comparisons > 0);
    assert_eq!(timeline_obs.exact_fallback_scans, 0);
    assert_eq!(timeline_obs.body_decodes, 0);
    assert_charged(&work);

    let mut exact_work = IdentityWork::observed(16 << 20);
    let exact_timeline = exact_direct_linked_trace_walk(
        &[(&batch_h1, &vis_h1), (&batch_h2, &vis_h2)],
        trace_t,
        &trace_binding,
        &link_binding,
        &mut exact_work,
    )
    .expect("exact timeline");

    assert_eq!(indexed_timeline.len(), 2);
    assert_eq!(
        &*indexed_timeline[0].rows, &*exact_timeline[0].rows,
        "hour 1 coordinates must match exact walk"
    );
    assert_eq!(
        &*indexed_timeline[1].rows, &*exact_timeline[1].rows,
        "hour 2 coordinates must match exact walk"
    );

    // Inspect actual owning trace_ids & span_ids in each file's output.
    let collect_trace_ids = |batch: &RecordBatch, rows: &[u32]| -> Vec<[u8; 16]> {
        let col = batch
            .column_by_name("trace_id")
            .expect("trace_id")
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .expect("FixedSizeBinary");
        rows.iter()
            .map(|&r| {
                col.value(usize::try_from(r).expect("row"))
                    .try_into()
                    .expect("16 bytes")
            })
            .collect()
    };
    let h1_selected_traces = collect_trace_ids(&batch_h1, &indexed_timeline[0].rows);
    let h2_selected_traces = collect_trace_ids(&batch_h2, &indexed_timeline[1].rows);

    // Hour 1: 2 T rows + 1 U row (not duplicated), NO W, NO V.
    assert_eq!(h1_selected_traces.len(), 3);
    assert_eq!(
        h1_selected_traces
            .iter()
            .filter(|&&id| id == trace_t)
            .count(),
        2
    );
    assert_eq!(
        h1_selected_traces
            .iter()
            .filter(|&&id| id == trace_u)
            .count(),
        1
    );
    assert!(!h1_selected_traces.contains(&trace_w));
    assert!(!h1_selected_traces.contains(&trace_v));

    // Hour 2: 1 T row + 1 unlinked U sibling, NO visible W sibling, NO V.
    assert_eq!(h2_selected_traces.len(), 2);
    assert_eq!(
        h2_selected_traces
            .iter()
            .filter(|&&id| id == trace_t)
            .count(),
        1
    );
    assert_eq!(
        h2_selected_traces
            .iter()
            .filter(|&&id| id == trace_u)
            .count(),
        1
    );
    assert!(!h2_selected_traces.contains(&trace_w));
    assert!(!h2_selected_traces.contains(&trace_v));

    // Verify file-local coordinates are strictly ascending (service/time order).
    assert!(indexed_timeline[0].rows.windows(2).all(|w| w[0] < w[1]));
    assert!(indexed_timeline[1].rows.windows(2).all(|w| w[0] < w[1]));

    drop((indexed_timeline, exact_timeline));
    assert_eq!(
        work.held_bytes(),
        0,
        "borrowed Bloom reopens without heap reservations"
    );
    assert_eq!(exact_work.held_bytes(), 0);

    // 2) Mixed coverage (Hour 1 covered, Hour 2 uncovered exact fallback) matches identically.
    let mixed_files = [
        files[0],
        TraceFileSlice {
            batch: &batch_h2,
            visibility: &vis_h2,
            trace_id_index: None,
            incoming_link_index: None,
            conversation_id_index: None,
        },
    ];
    let mixed_timeline = resolve_direct_linked_traces(
        &mixed_files,
        trace_t,
        &trace_binding,
        &link_binding,
        &mut work,
    )
    .expect("mixed timeline");
    assert_eq!(
        collect_trace_ids(&batch_h2, &mixed_timeline[1].rows),
        h2_selected_traces
    );
    drop(mixed_timeline);
    assert_eq!(work.output_held_bytes(), 0);

    // 3) Conversation equality crossing midnight with a retry and missing/null IDs.
    work.reset_observations();
    let conv_hits =
        resolve_conversation_across_files(&files, Some("conv-midnight"), &conv_binding, &mut work)
            .expect("conversation lookup");
    let conv_obs = work.observations().expect("obs").clone();
    assert!(conv_obs.lookup_range_reads > 0);
    assert!(conv_obs.full_key_comparisons > 0);
    assert_eq!(conv_obs.body_decodes, 0);

    // Compare against direct exact conversation scan across both hours.
    let exact_conv_h1 = exact_lookup(
        &batch_h1,
        &conv_binding,
        b"conv-midnight",
        Some(&vis_h1),
        &mut exact_work,
    )
    .expect("exact conv h1");
    let exact_conv_h2 = exact_lookup(
        &batch_h2,
        &conv_binding,
        b"conv-midnight",
        Some(&vis_h2),
        &mut exact_work,
    )
    .expect("exact conv h2");
    assert_eq!(&*conv_hits[0].rows, &*exact_conv_h1);
    assert_eq!(&*conv_hits[1].rows, &*exact_conv_h2);
    assert_eq!(conv_hits[0].rows.len(), 1);
    assert_eq!(conv_hits[1].rows.len(), 2);

    let conv_col_h2 = batch_h2
        .column_by_name("gen_ai_conversation_id")
        .expect("conv col")
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("StringArray");
    for &r in &*conv_hits[1].rows {
        let row = usize::try_from(r).expect("row");
        assert!(conv_col_h2.is_valid(row));
        assert_eq!(conv_col_h2.value(row), "conv-midnight");
    }

    // Missing/null conversation IDs never form a group.
    let null_group = resolve_conversation_across_files(&files, None, &conv_binding, &mut work)
        .expect("null conversation lookup");
    assert!(null_group.iter().all(|sel| sel.rows.is_empty()));
    drop((conv_hits, exact_conv_h1, exact_conv_h2, null_group));
    assert_eq!(exact_work.held_bytes(), 0);
    assert_eq!(work.held_bytes(), 0);

    // 4) Force budget refusal and cancellation BEFORE buffer growth, then
    // verify full release and successful subsequent reuse on the SAME pool.
    let shared_pool: Arc<dyn MemoryPool> = crate::resources::bounded_memory_pool(16 << 20);
    let mut pool_work = IdentityWork::new(
        Arc::clone(&shared_pool),
        16 << 20,
        CancellationToken::new(),
        Instant::now() + IdentityWork::TEST_DEADLINE,
    )
    .with_observations();

    let mut h1_trace_pool =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut pool_work)
            .expect("reopen h1");
    let h1_link_pool =
        ReopenedIdentity::open(h1_link_bytes.as_detached(), &link_binding, &mut pool_work)
            .expect("reopen h1 link");
    let h1_conv_pool =
        ReopenedIdentity::open(h1_conv_bytes.as_detached(), &conv_binding, &mut pool_work)
            .expect("reopen h1 conv");
    let h2_trace_pool =
        ReopenedIdentity::open(h2_trace_bytes.as_detached(), &trace_binding, &mut pool_work)
            .expect("reopen h2");
    let h2_link_pool =
        ReopenedIdentity::open(h2_link_bytes.as_detached(), &link_binding, &mut pool_work)
            .expect("reopen h2 link");
    let h2_conv_pool =
        ReopenedIdentity::open(h2_conv_bytes.as_detached(), &conv_binding, &mut pool_work)
            .expect("reopen h2 conv");

    pool_work.reset_observations();
    pool_work.refuse_next_for_test(ChargeKind::Output);
    let refused_lookup = h1_trace_pool.lookup(&trace_t, Some(&vis_h1), &mut pool_work);
    assert!(matches!(
        refused_lookup,
        Err(IdentityError::Resource { .. })
    ));
    assert_no_unadmitted_growth(&pool_work);
    assert!(pool_work.observations().expect("obs").output_refusals >= 1);

    // Mid-multi-file cancellation: Hour 1 lookup completes and accumulates
    // FileRowSelection before Hour 2 is cancelled; no Hour 1 prefix may escape
    // and all reservations on `mid_fail_work` drop to zero.
    let pool_files = [
        TraceFileSlice {
            batch: &batch_h1,
            visibility: &vis_h1,
            trace_id_index: Some(&h1_trace_pool),
            incoming_link_index: Some(&h1_link_pool),
            conversation_id_index: Some(&h1_conv_pool),
        },
        TraceFileSlice {
            batch: &batch_h2,
            visibility: &vis_h2,
            trace_id_index: Some(&h2_trace_pool),
            incoming_link_index: Some(&h2_link_pool),
            conversation_id_index: Some(&h2_conv_pool),
        },
    ];
    let mid_cancel_token = CancellationToken::new();
    let mid_cancel_for_hook = mid_cancel_token.clone();
    let mut mid_fail_work = IdentityWork::new(
        Arc::clone(&shared_pool),
        16 << 20,
        mid_cancel_token,
        Instant::now() + IdentityWork::TEST_DEADLINE,
    )
    .with_observations();
    // Deterministically cancel ONLY after File 1 completes and holds output in `selections`.
    let saw_file1_retained = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_file1_flag = Arc::clone(&saw_file1_retained);
    let mid_cancelled = with_after_file_selection_hook_for_test(
        move |file_index, selections_len, work| {
            if file_index == 0 {
                assert_eq!(selections_len, 1);
                assert!(
                    work.held_bytes() > 0,
                    "File 1 must retain output reservation before File 2 fails"
                );
                saw_file1_flag.store(true, std::sync::atomic::Ordering::Release);
                mid_cancel_for_hook.cancel();
            }
        },
        || {
            resolve_conversation_across_files(
                &pool_files,
                Some("conv-midnight"),
                &conv_binding,
                &mut mid_fail_work,
            )
        },
    );
    assert!(saw_file1_retained.load(std::sync::atomic::Ordering::Acquire));
    assert!(matches!(
        mid_cancelled,
        Err(IdentityError::Cancelled { .. })
    ));
    let mid_obs = mid_fail_work.observations().expect("mid fail obs");
    assert!(
        mid_obs.lookup_range_reads >= 2,
        "first file must complete its directory and row range reads before second file fails"
    );
    assert!(mid_obs.full_key_comparisons >= 1);
    assert!(
        mid_obs.completed_units(WorkUnit::Rows) >= 1,
        "first file must finish emitting its row selection before second file cancels"
    );
    assert!(mid_obs.admissions >= 2 && mid_obs.peak_bytes > 0);
    assert_no_unadmitted_growth(&mid_fail_work);
    assert_eq!(mid_fail_work.held_bytes(), 0);

    // Mid-multi-file budget refusal: deterministically refuse File 2's output
    // ONLY after File 1 completes and retains `selections[0]`, proving no Hour 1
    // prefix escapes and all reservations release cleanly.
    let mut mid_refuse_work = IdentityWork::new(
        Arc::clone(&shared_pool),
        16 << 20,
        CancellationToken::new(),
        Instant::now() + IdentityWork::TEST_DEADLINE,
    )
    .with_observations();
    let mid_refused = with_after_file_selection_hook_for_test(
        |file_index, selections_len, work| {
            if file_index == 0 {
                assert_eq!(selections_len, 1);
                assert!(work.held_bytes() > 0);
                work.refuse_next_for_test(ChargeKind::Output);
            }
        },
        || {
            resolve_conversation_across_files(
                &pool_files,
                Some("conv-midnight"),
                &conv_binding,
                &mut mid_refuse_work,
            )
        },
    );
    assert!(matches!(mid_refused, Err(IdentityError::Resource { .. })));
    let refuse_obs = mid_refuse_work.observations().expect("refuse obs");
    assert!(refuse_obs.lookup_range_reads >= 2);
    assert!(refuse_obs.completed_units(WorkUnit::Rows) >= 1);
    assert!(refuse_obs.output_refusals >= 1);
    assert!(refuse_obs.peak_bytes > 0);
    assert_no_unadmitted_growth(&mid_refuse_work);
    assert_eq!(mid_refuse_work.held_bytes(), 0);

    // Release reopened Bloom reservations on `pool_work` before verifying pool=0,
    // then recover cleanly against the EXACT SAME `shared_pool` with a fresh token.
    drop((
        h1_trace_pool,
        h1_link_pool,
        h1_conv_pool,
        h2_trace_pool,
        h2_link_pool,
        h2_conv_pool,
        pool_work,
    ));
    assert_eq!(shared_pool.reserved(), 0);

    // Tight grant refusal during encode scratch growth before growth happens,
    // plus a competing pool claim exhausting remaining output budget.
    let mut tiny_work = IdentityWork::observed(8);
    let tiny_encode = EncodedIdentity::encode(
        &batch_h1,
        &trace_binding,
        IdentityBuildOptions::default(),
        &mut tiny_work,
    );
    assert!(matches!(tiny_encode, Err(IdentityError::Resource { .. })));
    assert_no_unadmitted_growth(&tiny_work);
    assert_eq!(tiny_work.held_bytes(), 0);

    // Zero-grant reopen of Bloom-bearing index succeeds with zero heap reservation,
    // then refuses output allocation on a positive lookup without leaking grants.
    let mut zero_work = IdentityWork::observed(0);
    let reopened_zero =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut zero_work)
            .expect("O(1) borrowed Bloom open needs zero grant");
    assert_eq!(zero_work.held_bytes(), 0);
    assert!(matches!(
        reopened_zero.lookup(&trace_t, Some(&vis_h1), &mut zero_work),
        Err(IdentityError::Resource { .. })
    ));
    assert_no_unadmitted_growth(&zero_work);
    assert_eq!(zero_work.held_bytes(), 0);

    let mut claimed_work = IdentityWork::observed(2048);
    let h1_trace_pool_for_claim = ReopenedIdentity::open(
        h1_trace_bytes.as_detached(),
        &trace_binding,
        &mut claimed_work,
    )
    .expect("open with bloom admission");
    let remaining = claimed_work.grant_bytes() - claimed_work.held_bytes();
    let claim = claimed_work
        .reserve_for_test(remaining.saturating_sub(2))
        .expect("competing claim");
    assert!(claimed_work.scratch_held_bytes() > 0);
    assert_eq!(claimed_work.output_held_bytes(), 0);
    let claimed_lookup = h1_trace_pool_for_claim.lookup(&trace_t, Some(&vis_h1), &mut claimed_work);
    assert!(matches!(
        claimed_lookup,
        Err(IdentityError::Resource { .. })
    ));
    assert_no_unadmitted_growth(&claimed_work);
    assert_eq!(claimed_work.output_held_bytes(), 0);
    drop((claim, h1_trace_pool_for_claim));
    assert_eq!(claimed_work.held_bytes(), 0);

    // Cancellation BEFORE buffer growth during lookup.
    let h1_trace_cancel =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut work)
            .expect("reopen h1 for cancel");
    work.reset_observations();
    work.cancel_before_next_growth_for_test();
    let cancelled_before_growth = h1_trace_cancel.lookup(&trace_t, Some(&vis_h1), &mut work);
    assert!(matches!(
        cancelled_before_growth,
        Err(IdentityError::Cancelled { .. })
    ));
    assert_no_unadmitted_growth(&work);
    assert_eq!(work.held_bytes(), 0);

    // Recovery reusing the SAME `shared_pool` with a fresh CancellationToken succeeds.
    let mut reuse_work = IdentityWork::new(
        Arc::clone(&shared_pool),
        16 << 20,
        CancellationToken::new(),
        Instant::now() + IdentityWork::TEST_DEADLINE,
    )
    .with_observations();
    h1_trace_pool = ReopenedIdentity::open(
        h1_trace_bytes.as_detached(),
        &trace_binding,
        &mut reuse_work,
    )
    .expect("reopen h1");
    let h1_link_reuse =
        ReopenedIdentity::open(h1_link_bytes.as_detached(), &link_binding, &mut reuse_work)
            .expect("reopen h1 link");
    let h2_trace_reuse = ReopenedIdentity::open(
        h2_trace_bytes.as_detached(),
        &trace_binding,
        &mut reuse_work,
    )
    .expect("reopen h2");
    let h2_link_reuse =
        ReopenedIdentity::open(h2_link_bytes.as_detached(), &link_binding, &mut reuse_work)
            .expect("reopen h2 link");
    let reused_files = [
        TraceFileSlice {
            batch: &batch_h1,
            visibility: &vis_h1,
            trace_id_index: Some(&h1_trace_pool),
            incoming_link_index: Some(&h1_link_reuse),
            conversation_id_index: None,
        },
        TraceFileSlice {
            batch: &batch_h2,
            visibility: &vis_h2,
            trace_id_index: Some(&h2_trace_reuse),
            incoming_link_index: Some(&h2_link_reuse),
            conversation_id_index: None,
        },
    ];
    let reused = resolve_direct_linked_traces(
        &reused_files,
        trace_t,
        &trace_binding,
        &link_binding,
        &mut reuse_work,
    )
    .expect("reuse after refusal and cancellation on same pool");
    assert_eq!(reused[0].rows.len(), 3);
    assert_eq!(reused[1].rows.len(), 2);
    drop((
        reused,
        h1_trace_pool,
        h1_link_reuse,
        h2_trace_reuse,
        h2_link_reuse,
    ));
    assert_charged(&reuse_work);
    assert_eq!(reuse_work.held_bytes(), 0);
    assert_eq!(shared_pool.reserved(), 0);

    // 5) Enabled vs disabled diagnostics controls connected to the single shared
    // diagnostic observer (`vortex::text`) and verified via heap allocation invariance.
    let positive_probe = observe_text_diagnostics(exercise_diagnostic_operations_for_test);
    assert!(positive_probe.updates > 0);
    assert!(positive_probe.locks > 0);
    assert!(positive_probe.clock_reads > 0);
    let mut loud = IdentityWork::observed(16 << 20);
    let loud_reopened =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut loud)
            .expect("open loud");
    loud.reset_observations();
    let mut loud_alloc = crate::oracle::fused::test_support::AllocStats::ZERO;
    let enabled_text_probe = observe_text_diagnostics(|| {
        let (rows, stats) = count_thread_allocation_stats(|| {
            loud_reopened
                .lookup(&trace_t, Some(&vis_h1), &mut loud)
                .expect("lookup loud")
        });
        assert_eq!(rows.len(), 2);
        loud_alloc = stats;
        drop(rows);
    });
    assert!(enabled_text_probe.updates > 0);
    assert_charged(&loud);
    let loud_obs = loud.observations().expect("loud obs");

    let mut quiet = IdentityWork::bounded(16 << 20);
    assert!(quiet.observations().is_none());
    let quiet_reopened =
        ReopenedIdentity::open(h1_trace_bytes.as_detached(), &trace_binding, &mut quiet)
            .expect("open quiet");
    let mut quiet_alloc = crate::oracle::fused::test_support::AllocStats::ZERO;
    let quiet_text_probe = observe_text_diagnostics(|| {
        let (rows, stats) = count_thread_allocation_stats(|| {
            quiet_reopened
                .lookup(&trace_t, Some(&vis_h1), &mut quiet)
                .expect("lookup quiet")
        });
        assert_eq!(rows.len(), 2);
        quiet_alloc = stats;
        drop(rows);
    });
    assert_eq!(quiet_text_probe.updates, 0);
    assert_eq!(quiet_text_probe.locks, 0);
    assert_eq!(quiet_text_probe.clock_reads, 0);
    assert_eq!(
        loud_alloc.total_calls() - loud_obs.growths,
        quiet_alloc.total_calls() - loud_obs.growths
    );
    assert_eq!(loud_alloc.allocated_bytes, quiet_alloc.allocated_bytes);
    assert_eq!(quiet.held_bytes(), 0);
}

/// Verifies field-ID binding stability across unstamped and stamped schemas,
/// nested repeated-field IDs, duplicate-ID rejection, all-null columns, and
/// rejection of invalid bindings or schema mismatches.
///
/// # Panics
///
/// Panics when any assertion fails.
#[test]
fn binding_field_id_rename_and_all_null_column_semantics() {
    // 1) Stamped schema rename + wrong-ID rejection.
    let schema = Arc::new(Schema::new(vec![
        Field::new("conv_old", DataType::Utf8, true).with_metadata(
            [(PARQUET_FIELD_ID.to_owned(), "42".to_owned())]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        ),
    ]));
    let batch_encode = RecordBatch::try_new(
        schema,
        vec![Arc::new(StringArray::from(vec![
            None,
            Some("conv-42"),
            None,
        ]))],
    )
    .expect("batch");

    let encode_binding =
        IdentityBinding::scalar(Some(42), "conv_old", KeyShape::Utf8).expect("binding");
    let ranges = encode_detached(&batch_encode, &encode_binding, true);

    let renamed_binding =
        IdentityBinding::scalar(Some(42), "conv_renamed", KeyShape::Utf8).expect("renamed");
    let mut work = IdentityWork::observed(4 << 20);
    let reopened = ReopenedIdentity::open(ranges.as_detached(), &renamed_binding, &mut work)
        .expect("reopen by stable field id");
    let hits = reopened
        .lookup(b"conv-42", None, &mut work)
        .expect("lookup renamed");
    assert_eq!(&*hits, &[1]);

    let wrong_id = IdentityBinding::scalar(Some(99), "conv_old", KeyShape::Utf8).expect("wrong");
    assert!(matches!(
        ReopenedIdentity::open(ranges.as_detached(), &wrong_id, &mut work),
        Err(IdentityError::Invalid { .. })
    ));

    // 2) Canonical UNSTAMPED projected batch bound with caller-supplied field ID 42:
    // preserves 42, rejects 99 on original name, and accepts rename with 42.
    let projected = build_projected_span_batch(
        &[SpanSpec {
            trace_id: trace_id_with_tail(0x33, 0x01),
            span_id: span_id(1, 1),
            name: "unstamped",
            service: "svc",
            start_ns: 1_700_000_000_000_000_000,
            conversation_id: Some("conv-unstamped"),
            body_text: None,
            links: &[trace_id_with_tail(0x33, 0x02)],
        }],
        false,
    );
    let unstamped_conv_binding = span_conversation_id_binding(Some(42)).expect("conv binding");
    let unstamped_conv_ranges = encode_detached(&projected, &unstamped_conv_binding, true);
    let reopened_by_42 = ReopenedIdentity::open(
        unstamped_conv_ranges.as_detached(),
        &IdentityBinding::scalar(Some(42), "conv_renamed", KeyShape::Utf8).expect("rename"),
        &mut work,
    )
    .expect("unstamped schema retains supplied ID 42 across rename");
    assert_eq!(reopened_by_42.effective_field_id(), Some(42));
    assert_eq!(
        &*reopened_by_42
            .lookup(b"conv-unstamped", None, &mut work)
            .expect("lookup"),
        &[0]
    );
    assert!(matches!(
        ReopenedIdentity::open(
            unstamped_conv_ranges.as_detached(),
            &span_conversation_id_binding(Some(99)).expect("wrong id"),
            &mut work,
        ),
        Err(IdentityError::Invalid { .. })
    ));

    // Nested repeated link field on unstamped schema preserves supplied child ID 77.
    let unstamped_link_binding = span_incoming_link_binding(None, Some(77)).expect("link binding");
    let unstamped_link_ranges = encode_detached(&projected, &unstamped_link_binding, true);
    assert!(matches!(
        ReopenedIdentity::open(
            unstamped_link_ranges.as_detached(),
            &span_incoming_link_binding(None, Some(88)).expect("wrong child id"),
            &mut work,
        ),
        Err(IdentityError::Invalid { .. })
    ));
    let link_rename = IdentityBinding::repeated_struct_field(
        None,
        "links",
        Some(77),
        "renamed_link_trace_id",
        KeyShape::FixedBinary(16),
    )
    .expect("renamed child");
    let reopened_link =
        ReopenedIdentity::open(unstamped_link_ranges.as_detached(), &link_rename, &mut work)
            .expect("nested child ID 77 preserved across rename");
    assert_eq!(
        &*reopened_link
            .lookup(&trace_id_with_tail(0x33, 0x02), None, &mut work)
            .expect("link lookup"),
        &[0]
    );

    // 2b) Physically stamped nested child `links[*].trace_id` selected ONLY by name
    // (no caller-supplied child ID) preserves physical ID 77 across child rename and
    // rejects a conflicting child ID.
    let stamped_child_field = Field::new("trace_id", DataType::FixedSizeBinary(16), false)
        .with_metadata(
            [(PARQUET_FIELD_ID.to_owned(), "77".to_owned())]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        );
    let stamped_links_elem = Field::new(
        "item",
        DataType::Struct(Fields::from(vec![stamped_child_field])),
        true,
    );
    let stamped_links_parent =
        Field::new("links", DataType::List(Arc::new(stamped_links_elem)), true).with_metadata(
            [(PARQUET_FIELD_ID.to_owned(), "10".to_owned())]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        );
    let stamped_sb = StructBuilder::new(
        Fields::from(vec![
            Field::new("trace_id", DataType::FixedSizeBinary(16), false).with_metadata(
                [(PARQUET_FIELD_ID.to_owned(), "77".to_owned())]
                    .into_iter()
                    .collect::<std::collections::HashMap<_, _>>(),
            ),
        ]),
        vec![Box::new(arrow::array::FixedSizeBinaryBuilder::new(16))],
    );
    let mut stamped_lb = ListBuilder::new(stamped_sb);
    {
        let sb = stamped_lb.values();
        sb.field_builder::<arrow::array::FixedSizeBinaryBuilder>(0)
            .expect("fb")
            .append_value(trace_id_with_tail(0x77, 0x09))
            .expect("append");
        sb.append(true);
    }
    stamped_lb.append(true);
    let stamped_nested_batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![stamped_links_parent])),
        vec![Arc::new(stamped_lb.finish())],
    )
    .expect("stamped nested batch");

    let by_name_only = IdentityBinding::repeated_struct_field(
        None,
        "links",
        None,
        "trace_id",
        KeyShape::FixedBinary(16),
    )
    .expect("name-only repeated binding");
    let stamped_nested_ranges = encode_detached(&stamped_nested_batch, &by_name_only, true);
    let renamed_with_preserved_id = IdentityBinding::repeated_struct_field(
        None,
        "links",
        Some(77),
        "renamed_trace_id",
        KeyShape::FixedBinary(16),
    )
    .expect("renamed child with preserved physical id");
    let reopened_stamped_nested = ReopenedIdentity::open(
        stamped_nested_ranges.as_detached(),
        &renamed_with_preserved_id,
        &mut work,
    )
    .expect("reopen physically stamped child by preserved ID 77");
    assert_eq!(
        &*reopened_stamped_nested
            .lookup(&trace_id_with_tail(0x77, 0x09), None, &mut work)
            .expect("lookup stamped child"),
        &[0]
    );
    assert!(matches!(
        ReopenedIdentity::open(
            stamped_nested_ranges.as_detached(),
            &IdentityBinding::repeated_struct_field(
                None,
                "links",
                Some(88),
                "trace_id",
                KeyShape::FixedBinary(16),
            )
            .expect("conflicting child id"),
            &mut work,
        ),
        Err(IdentityError::Invalid { .. })
    ));

    // 3) Duplicate PARQUET:field_id in schema is rejected even when binding uses None.
    let dup_id_schema = Arc::new(Schema::new(vec![
        Field::new("conv_a", DataType::Utf8, true).with_metadata(
            [(PARQUET_FIELD_ID.to_owned(), "5".to_owned())]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        ),
        Field::new("conv_b", DataType::Utf8, true).with_metadata(
            [(PARQUET_FIELD_ID.to_owned(), "5".to_owned())]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        ),
    ]));
    let dup_batch = RecordBatch::try_new(
        dup_id_schema,
        vec![
            Arc::new(StringArray::from(vec![Some("a")])),
            Arc::new(StringArray::from(vec![Some("b")])),
        ],
    )
    .expect("dup batch");
    let dup_bind = IdentityBinding::scalar(None, "conv_a", KeyShape::Utf8).expect("bind");
    assert!(matches!(
        EncodedIdentity::encode(
            &dup_batch,
            &dup_bind,
            IdentityBuildOptions::default(),
            &mut work
        ),
        Err(IdentityError::Invalid { .. })
    ));

    // 4) Genuine unstamped-name behavior (`None` at encode, `None` at reopen succeeds; `Some` rejects).
    let unstamped_plain =
        IdentityBinding::scalar(None, "gen_ai_conversation_id", KeyShape::Utf8).expect("plain");
    let plain_ranges = encode_detached(&projected, &unstamped_plain, false);
    assert!(
        ReopenedIdentity::open(plain_ranges.as_detached(), &unstamped_plain, &mut work).is_ok()
    );
    assert!(matches!(
        ReopenedIdentity::open(
            plain_ranges.as_detached(),
            &span_conversation_id_binding(Some(42)).expect("require 42"),
            &mut work,
        ),
        Err(IdentityError::Invalid { .. })
    ));

    // 5) All-null column produces zero distinct keys, omits Bloom, and returns empty.
    let all_null_batch = RecordBatch::try_from_iter([(
        "conv",
        Arc::new(StringArray::from(vec![None::<&str>, None])) as _,
    )])
    .expect("all null batch");
    let null_binding = IdentityBinding::scalar(None, "conv", KeyShape::Utf8).expect("null bind");
    let null_ranges = encode_detached(&all_null_batch, &null_binding, true);
    assert!(null_ranges.bloom.is_none());
    let reopened_null = ReopenedIdentity::open(null_ranges.as_detached(), &null_binding, &mut work)
        .expect("reopen all null");
    assert_eq!(reopened_null.distinct_keys(), 0);
    assert!(
        reopened_null
            .lookup(b"anything", None, &mut work)
            .expect("lookup empty")
            .is_empty()
    );

    // 6) Invalid key shape mismatch is rejected before lookup work.
    let trace_binding = span_trace_id_binding(None).expect("trace binding");
    let dummy = DetachedIdentityRanges {
        metadata: &ranges.metadata,
        bloom: ranges.bloom.as_deref(),
        key_directory: &ranges.key_directory,
        row_ids: &ranges.row_ids,
    };
    assert!(matches!(
        ReopenedIdentity::open(dummy, &trace_binding, &mut work),
        Err(IdentityError::Invalid { .. })
    ));
    drop((hits, reopened_by_42, reopened_link, reopened_null, reopened));
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies bounded-work intervals under normal limits on dense 32,768-row
/// coordinates (including chunks with spare capacity), large repeated-link rows
/// (20,000 links in one row), and owned-string admission in metadata selection.
///
/// # Panics
///
/// Panics when any work-limit interval, refusal, or cleanup invariant fails.
#[test]
fn dense_and_large_repeated_traversal_work_limits_and_metadata_admission() {
    // 1) Dense 40,960-row index: interrupt inside the 4th 8,192-row chunk when
    // `Charged<u32>` already has spare capacity from doubling, proving work
    // limits still enforce <= 8,192 decoded rows per check.
    let dense_rows = 40_960usize;
    let trace_dense = trace_id_with_tail(0x44, 0x01);
    let trace_arr = FixedSizeBinaryArray::try_from_iter((0..dense_rows).map(|_| trace_dense))
        .expect("dense trace_id");
    let dense_batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(trace_arr) as _)]).expect("dense batch");
    let trace_binding = span_trace_id_binding(None).expect("binding");
    let dense_ranges = encode_detached(&dense_batch, &trace_binding, false);

    let mut dense_work = IdentityWork::observed(32 << 20);
    let reopened_dense =
        ReopenedIdentity::open(dense_ranges.as_detached(), &trace_binding, &mut dense_work)
            .expect("open dense");
    // Mask hides rows after 12,000 so chunks 2..3 exercise spare output capacity.
    let mut dense_flags = vec![false; dense_rows];
    dense_flags[..12_000].fill(true);
    let dense_vis = VisibilityMask::from_booleans(&dense_flags);
    dense_work.reset_observations();
    dense_work.record_intervals_for_test();
    // Trigger at the first real check once raw decoded coordinates cross
    // chunks 3 and 4 into spare capacity (`28,000 >= 24,576`, stopping at `32,768 < 40,960`).
    dense_work.cancel_after_raw_coordinates_for_test(28_000);
    let ((dense_res, dense_alloc), dense_raw) = observe_raw_work_intervals_for_test(|| {
        count_thread_allocation_stats(|| {
            reopened_dense.lookup(&trace_dense, Some(&dense_vis), &mut dense_work)
        })
    });
    assert!(matches!(dense_res, Err(IdentityError::Cancelled { .. })));
    let dense_obs = dense_work.observations().expect("obs");
    let row_intervals = dense_obs.intervals_including_exit(WorkUnit::Rows);
    assert!(
        dense_obs.polls <= 32,
        "dense lookup performed {} excessive polls instead of growth/chunk bounds",
        dense_obs.polls
    );
    assert!(
        dense_raw.total_coordinates >= WorkUnit::Rows.limit() * 2
            && dense_raw.total_coordinates < dense_rows,
        "independent raw coordinates ({}) must cross normal 8,192 chunks before cancelling",
        dense_raw.total_coordinates
    );
    assert!(
        dense_raw
            .coordinate_intervals
            .iter()
            .filter(|&&u| u == WorkUnit::Rows.limit())
            .count()
            >= 2,
        "independent raw observer must see at least two full 8,192-coordinate chunks"
    );
    assert!(
        dense_raw
            .coordinate_intervals
            .iter()
            .all(|&u| u <= WorkUnit::Rows.limit())
    );
    assert!(dense_obs.completed_units(WorkUnit::Rows) >= WorkUnit::Rows.limit() * 2);
    assert!(dense_obs.completed_units(WorkUnit::Rows) < dense_rows);
    assert!(
        row_intervals
            .iter()
            .filter(|&&units| units == WorkUnit::Rows.limit())
            .count()
            >= 2,
        "at least two full 8,192-row intervals must be observed"
    );
    assert!(
        row_intervals
            .iter()
            .all(|&units| units <= WorkUnit::Rows.limit())
    );
    assert!(
        dense_obs.peak_bytes >= 12_000 * size_of::<u32>(),
        "actual decoded coordinates must fill output capacity before interruption"
    );
    assert!(dense_alloc.reallocated_bytes >= 32 * 1024);
    assert_no_unadmitted_growth(&dense_work);
    assert_eq!(dense_work.held_bytes(), 0);

    // Complete dense traversal across all 32,768 rows (including spare capacity)
    // stays within <= 8,192 raw decoded coordinates per interval through exit.
    let mut full_dense_work = IdentityWork::observed(32 << 20);
    let (full_dense_res, full_dense_raw) = observe_raw_work_intervals_for_test(|| {
        reopened_dense.lookup(&trace_dense, Some(&dense_vis), &mut full_dense_work)
    });
    let full_dense_rows = full_dense_res.expect("complete dense lookup");
    assert_eq!(full_dense_rows.len(), 12_000);
    assert_eq!(full_dense_raw.total_coordinates, dense_rows);
    assert!(
        full_dense_raw
            .coordinate_intervals
            .iter()
            .all(|&u| u <= WorkUnit::Rows.limit())
    );
    drop(full_dense_rows);
    assert_eq!(full_dense_work.held_bytes(), 0);

    // Deadline expiry under normal 8,192-row intervals crosses normal chunks and
    // stops at <= 8,192 per check without hardcoded poll numbers.
    let mut deadline_work = IdentityWork::observed(32 << 20);
    deadline_work.record_intervals_for_test();
    deadline_work.expire_after_raw_coordinates_for_test(28_000);
    let (deadline_res, deadline_raw) = observe_raw_work_intervals_for_test(|| {
        reopened_dense.lookup(&trace_dense, Some(&dense_vis), &mut deadline_work)
    });
    assert!(matches!(deadline_res, Err(IdentityError::Deadline { .. })));
    let dl_obs = deadline_work.observations().expect("obs");
    assert!(dl_obs.polls <= 32);
    assert!(
        deadline_raw.total_coordinates >= WorkUnit::Rows.limit() * 2
            && deadline_raw.total_coordinates < dense_rows
    );
    assert!(
        deadline_raw
            .coordinate_intervals
            .iter()
            .all(|&u| u <= WorkUnit::Rows.limit())
    );
    assert!(dl_obs.completed_units(WorkUnit::Rows) >= WorkUnit::Rows.limit() * 2);
    assert!(dl_obs.completed_units(WorkUnit::Rows) < dense_rows);
    assert!(
        dl_obs
            .intervals_including_exit(WorkUnit::Rows)
            .iter()
            .all(|&units| units <= WorkUnit::Rows.limit())
    );
    assert_no_unadmitted_growth(&deadline_work);
    assert_eq!(deadline_work.held_bytes(), 0);

    // 2) Single row with 20,000 repeated links: inner loop must meter at <= 1,024 keys per check.
    let link_count = 20_000usize;
    let elem_fields = Fields::from(vec![Field::new(
        "trace_id",
        DataType::FixedSizeBinary(16),
        false,
    )]);
    let struct_builder = StructBuilder::new(
        elem_fields.clone(),
        vec![Box::new(arrow::array::FixedSizeBinaryBuilder::new(16))],
    );
    let mut list_builder = ListBuilder::new(struct_builder);
    for idx in 0..link_count {
        let sb = list_builder.values();
        let fb = sb
            .field_builder::<arrow::array::FixedSizeBinaryBuilder>(0)
            .expect("link trace_id builder");
        let tail = u8::try_from(idx % 250 + 1).expect("byte");
        fb.append_value(trace_id_with_tail(0x55, tail))
            .expect("append link");
        sb.append(true);
    }
    list_builder.append(true);
    let link_col: ArrayRef = Arc::new(list_builder.finish());
    let link_batch = RecordBatch::try_from_iter([("links", link_col)]).expect("link batch");
    let link_binding = span_incoming_link_binding(None, None).expect("link binding");

    let mut link_work = IdentityWork::observed(32 << 20);
    link_work.record_intervals_for_test();
    link_work.cancel_at_poll_for_test(3);
    let (link_res, link_raw) = observe_raw_work_intervals_for_test(|| {
        exact_lookup(
            &link_batch,
            &link_binding,
            &trace_id_with_tail(0x55, 0xff),
            None,
            &mut link_work,
        )
    });
    assert!(matches!(link_res, Err(IdentityError::Cancelled { .. })));
    let link_obs = link_work.observations().expect("obs");
    let key_intervals = link_obs.intervals_including_exit(WorkUnit::Keys);
    assert!(link_obs.polls >= 3);
    assert!(
        link_raw.total_repeated_elements >= WorkUnit::Keys.limit() * 2
            && link_raw.total_repeated_elements < link_count
    );
    assert!(
        link_raw
            .repeated_intervals
            .iter()
            .filter(|&&u| u == WorkUnit::Keys.limit())
            .count()
            >= 2
    );
    assert!(
        link_raw
            .repeated_intervals
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );
    assert!(
        link_obs.completed_units(WorkUnit::Keys) >= WorkUnit::Keys.limit() * 2,
        "repeated link traversal must cross normal 1,024-key chunks before cancelling"
    );
    assert!(
        key_intervals
            .iter()
            .filter(|&&units| units == WorkUnit::Keys.limit())
            .count()
            >= 2
    );
    assert!(
        key_intervals
            .iter()
            .all(|&units| units <= WorkUnit::Keys.limit())
    );
    assert!(link_obs.completed_units(WorkUnit::Keys) < link_count);
    assert_no_unadmitted_growth(&link_work);
    assert_eq!(link_work.held_bytes(), 0);

    // Complete 20,000-link traversal also meters every raw element interval <= 1,024 through exit.
    let mut full_link_work = IdentityWork::observed(32 << 20);
    let (full_link_res, full_link_raw) = observe_raw_work_intervals_for_test(|| {
        exact_lookup(
            &link_batch,
            &link_binding,
            &trace_id_with_tail(0x55, 0xff),
            None,
            &mut full_link_work,
        )
    });
    assert!(full_link_res.expect("complete link miss").is_empty());
    assert_eq!(full_link_raw.total_repeated_elements, link_count);
    assert!(
        full_link_raw
            .repeated_intervals
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );
    assert_eq!(full_link_work.held_bytes(), 0);

    // 3) Metadata owned-string admission rejects oversized conversation ID under
    // a grant that fits `SpanMetadataRow` struct size but not the owned string.
    let huge_conv = "x".repeat(4_096);
    let big_meta_batch = build_projected_span_batch(
        &[SpanSpec {
            trace_id: trace_id_with_tail(0x66, 0x01),
            span_id: span_id(1, 1),
            name: "big-conv",
            service: "svc",
            start_ns: 1_700_000_000_000_000_000,
            conversation_id: Some(&huge_conv),
            body_text: None,
            links: &[],
        }],
        false,
    );
    let mut small_meta_work = IdentityWork::observed(512);
    let refused_meta = select_span_metadata(&big_meta_batch, &[0], &mut small_meta_work);
    assert!(matches!(refused_meta, Err(IdentityError::Resource { .. })));
    assert_no_unadmitted_growth(&small_meta_work);
    assert_eq!(small_meta_work.held_bytes(), 0);
}

/// Verifies that detached handoff moves encoded byte vectors without copying
/// or incurring heap allocations.
///
/// # Panics
///
/// Panics when detached transfer allocates or changes buffer pointers.
#[test]
fn detached_handoff_avoids_copying() {
    let small_batch = build_projected_span_batch(
        &[SpanSpec {
            trace_id: trace_id_with_tail(0x81, 0x01),
            span_id: span_id(1, 1),
            name: "handoff",
            service: "svc",
            start_ns: 1_700_000_000_000_000_000,
            conversation_id: Some("conv-handoff"),
            body_text: Some("hello"),
            links: &[],
        }],
        false,
    );
    let trace_binding = span_trace_id_binding(None).expect("binding");
    let mut encode_work = IdentityWork::observed(16 << 20);
    let encoded = EncodedIdentity::encode(
        &small_batch,
        &trace_binding,
        IdentityBuildOptions { enable_bloom: true },
        &mut encode_work,
    )
    .expect("encode");
    let det = encoded.as_detached();
    let meta_ptr = det.metadata.as_ptr();
    let bloom_ptr = det.bloom.expect("bloom").as_ptr();
    let dir_ptr = det.key_directory.as_ptr();
    let rows_ptr = det.row_ids.as_ptr();
    let (owned, handoff_alloc) = count_thread_allocation_stats(|| encoded.into_owned_ranges());
    assert_eq!(handoff_alloc.total_calls(), 0);
    assert_eq!(owned.metadata.as_ptr(), meta_ptr);
    assert_eq!(owned.bloom.as_deref().map(<[u8]>::as_ptr), Some(bloom_ptr));
    assert_eq!(owned.key_directory.as_ptr(), dir_ptr);
    assert_eq!(owned.row_ids.as_ptr(), rows_ptr);
    assert_eq!(encode_work.held_bytes(), 0);
}

/// Verifies that stamped exact misses under a zero grant allocate no
/// schema-proportional scratch.
///
/// # Panics
///
/// Panics when miss heap allocations scale with schema column count.
#[test]
fn stamped_exact_miss_avoids_schema_scratch() {
    let make_stamped_batch = |cols: usize| {
        let mut fields = Vec::with_capacity(cols);
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(cols);
        for i in 0..cols {
            let name = if i == 0 {
                "trace_id".to_owned()
            } else {
                format!("col_{i}")
            };
            let fid = i32::try_from(i + 1).expect("fid");
            fields.push(
                Field::new(name, DataType::FixedSizeBinary(16), false).with_metadata(
                    [(PARQUET_FIELD_ID.to_owned(), fid.to_string())]
                        .into_iter()
                        .collect::<std::collections::HashMap<_, _>>(),
                ),
            );
            let arr = FixedSizeBinaryArray::try_from_iter(std::iter::once(trace_id_with_tail(
                0x82, 0x01,
            )))
            .expect("arr");
            arrays.push(Arc::new(arr) as ArrayRef);
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("stamped batch")
    };
    let batch_2 = make_stamped_batch(2);
    let batch_64 = make_stamped_batch(64);
    let stamped_binding = IdentityBinding::scalar(Some(1), "trace_id", KeyShape::FixedBinary(16))
        .expect("stamped binding");
    let missing = trace_id_with_tail(0xff, 0xff);
    let mut resolve_2_work = IdentityWork::observed(0);
    let (_, stats_resolve_2) = count_thread_allocation_stats(|| {
        exact_lookup(
            &batch_2,
            &stamped_binding,
            &missing,
            None,
            &mut resolve_2_work,
        )
        .expect("miss 2")
    });
    let mut resolve_64_work = IdentityWork::observed(0);
    let (_, stats_resolve_64) = count_thread_allocation_stats(|| {
        exact_lookup(
            &batch_64,
            &stamped_binding,
            &missing,
            None,
            &mut resolve_64_work,
        )
        .expect("miss 64")
    });
    assert_eq!(
        stats_resolve_64.allocated_bytes,
        stats_resolve_2.allocated_bytes
    );
    assert_eq!(
        stats_resolve_64.total_calls(),
        stats_resolve_2.total_calls()
    );
}

/// Verifies that live heap allocations stay within admitted reservation bounds
/// across BOTH Bloom build and Bloom reopen without duplicate accounting buffers.
///
/// # Panics
///
/// Panics when live Bloom build or reopen heap allocations exceed admitted bounds.
#[test]
fn memory_admission_bounds_live_bloom_allocations() {
    let trace_binding = span_trace_id_binding(None).expect("binding");
    let bloom_rows = 2_048usize;
    let distinct_traces: Vec<[u8; 16]> = (0..bloom_rows)
        .map(|i| {
            let mut id = [0_u8; 16];
            id[..8].copy_from_slice(&i.to_le_bytes());
            id
        })
        .collect();
    let bloom_arr = FixedSizeBinaryArray::try_from_iter(distinct_traces.iter().copied())
        .expect("distinct traces");
    let bloom_batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(bloom_arr) as ArrayRef)]).expect("batch");

    // 1) Bloom build single-step non-freeing bound & tight-grant admission:
    // run `encode_bloom_for_test` (zero intermediate frees so
    // `simultaneous_live <= allocated_bytes`), prove `peak - 1` refuses and
    // `peak` succeeds, and verify full `EncodedIdentity::encode` tight grant.
    let key_arena: Vec<u8> = distinct_traces.iter().flatten().copied().collect();
    let entries: Vec<(std::ops::Range<usize>, u32)> = (0..bloom_rows)
        .map(|i| {
            let start = i * 16;
            (start..start + 16, u32::try_from(i).expect("row"))
        })
        .collect();
    let mut build_probe_work = IdentityWork::observed(16 << 20);
    let (built_bloom_res, bloom_build_alloc) = count_thread_allocation_stats(|| {
        encode_bloom_for_test(
            u32::try_from(bloom_rows).expect("distinct"),
            &entries,
            &key_arena,
            &mut build_probe_work,
        )
    });
    let built_bloom = built_bloom_res.expect("encode bloom");
    let bloom_len = built_bloom.len();
    let bitset_len = bloom_bitset_len_for_test(&built_bloom);
    assert!(bloom_len >= 2_048);
    let bloom_build_peak = build_probe_work
        .observations()
        .expect("bloom build obs")
        .peak_bytes;
    assert!(
        bloom_build_peak >= bitset_len + bloom_len,
        "Bloom build peak ({bloom_build_peak}) must cover Sbbf ({bitset_len}) + output ({bloom_len})"
    );
    assert!(
        bloom_build_alloc.allocated_bytes <= bloom_build_peak + 512,
        "Bloom build allocated {} bytes against peak {bloom_build_peak} bytes",
        bloom_build_alloc.allocated_bytes
    );
    drop(built_bloom);
    assert_eq!(build_probe_work.held_bytes(), 0);

    let mut starve_bloom_build = IdentityWork::observed(bloom_build_peak - 1);
    assert!(matches!(
        encode_bloom_for_test(
            u32::try_from(bloom_rows).expect("distinct"),
            &entries,
            &key_arena,
            &mut starve_bloom_build,
        ),
        Err(IdentityError::Resource { .. })
    ));
    assert_eq!(starve_bloom_build.held_bytes(), 0);

    let mut exact_bloom_build = IdentityWork::observed(bloom_build_peak);
    let exact_built = encode_bloom_for_test(
        u32::try_from(bloom_rows).expect("distinct"),
        &entries,
        &key_arena,
        &mut exact_bloom_build,
    )
    .expect("exact Bloom build grant succeeds");
    drop(exact_built);
    assert_eq!(exact_bloom_build.held_bytes(), 0);

    // Full `EncodedIdentity::encode` tight-grant admission proof (`peak - 1` vs `peak`).
    let mut full_enc_work = IdentityWork::observed(16 << 20);
    let full_enc = EncodedIdentity::encode(
        &bloom_batch,
        &trace_binding,
        IdentityBuildOptions { enable_bloom: true },
        &mut full_enc_work,
    )
    .expect("encode with bloom");
    let full_enc_peak = full_enc_work
        .observations()
        .expect("full enc obs")
        .peak_bytes;
    let bloom_ranges = full_enc.into_owned_ranges();
    assert_eq!(full_enc_work.held_bytes(), 0);

    let mut starve_full_enc = IdentityWork::observed(full_enc_peak - 1);
    assert!(matches!(
        EncodedIdentity::encode(
            &bloom_batch,
            &trace_binding,
            IdentityBuildOptions { enable_bloom: true },
            &mut starve_full_enc,
        ),
        Err(IdentityError::Resource { .. })
    ));
    assert_eq!(starve_full_enc.held_bytes(), 0);

    let mut exact_full_enc = IdentityWork::observed(full_enc_peak);
    let exact_enc = EncodedIdentity::encode(
        &bloom_batch,
        &trace_binding,
        IdentityBuildOptions { enable_bloom: true },
        &mut exact_full_enc,
    )
    .expect("exact peak grant succeeds for full encode");
    drop(exact_enc);
    assert_eq!(exact_full_enc.held_bytes(), 0);

    // 2) Borrowed Bloom reopen performs zero heap copy and zero reservations,
    // succeeding even under a 0-byte grant and probing misses without allocation.
    let mut bloom_work = IdentityWork::observed(0);
    let (reopened_bloom, bloom_open_alloc) = count_thread_allocation_stats(|| {
        ReopenedIdentity::open(bloom_ranges.as_detached(), &trace_binding, &mut bloom_work)
            .expect("zero-copy borrowed Bloom open succeeds on zero grant")
    });
    let bloom_obs = bloom_work.observations().expect("obs");
    assert_eq!(bloom_obs.peak_bytes, 0);
    assert_eq!(bloom_open_alloc.total_calls(), 0);
    assert_eq!(bloom_open_alloc.allocated_bytes, 0);
    drop(super::Charged::<u32>::new(&bloom_work, ChargeKind::Output));
    let (empty_out, empty_alloc) = count_thread_allocation_stats(|| {
        super::Charged::<u32>::new(&bloom_work, ChargeKind::Output)
    });
    drop(empty_out);
    let miss_key = [0xff_u8; 16];
    let (miss_res, miss_alloc) = count_thread_allocation_stats(|| {
        reopened_bloom
            .lookup(&miss_key, None, &mut bloom_work)
            .expect("borrowed Bloom miss succeeds on zero grant")
    });
    assert!(miss_res.is_empty());
    assert_eq!(miss_alloc.total_calls(), empty_alloc.total_calls());
    assert_eq!(miss_alloc.allocated_bytes, empty_alloc.allocated_bytes);
    drop((miss_res, reopened_bloom));
    assert_eq!(bloom_work.held_bytes(), 0);
}

/// Verifies that live heap allocations stay within admitted reservation bounds
/// during span metadata projection without duplicate zeroed accounting buffers.
///
/// # Panics
///
/// Panics when metadata heap allocations exceed admitted peak bounds.
#[test]
fn memory_admission_bounds_live_metadata_allocations() {
    let big_conv = "m".repeat(16_384);
    let meta_batch = build_projected_span_batch(
        &[SpanSpec {
            trace_id: trace_id_with_tail(0x83, 0x01),
            span_id: span_id(1, 1),
            name: "meta",
            service: "svc",
            start_ns: 1_700_000_000_000_000_000,
            conversation_id: Some(&big_conv),
            body_text: None,
            links: &[],
        }],
        false,
    );
    let mut meta_work = IdentityWork::observed(24 << 10);
    let (meta_res, meta_alloc) = count_thread_allocation_stats(|| {
        select_span_metadata(&meta_batch, &[0], &mut meta_work).expect("select metadata")
    });
    let meta_obs = meta_work.observations().expect("obs");
    let meta_total_alloc = meta_alloc
        .allocated_bytes
        .saturating_add(meta_alloc.reallocated_bytes);
    assert!(
        meta_total_alloc <= meta_obs.peak_bytes + 1_024,
        "metadata selection allocated {meta_total_alloc} bytes against peak {} bytes",
        meta_obs.peak_bytes
    );
    drop(meta_res);
    assert_eq!(meta_work.held_bytes(), 0);
}

/// Verifies that body projection charges actual decoded JSON tree storage before
/// materializing `serde_json::Value` trees.
///
/// # Panics
///
/// Panics when a tight grant sized only for raw Variant bytes fails to refuse
/// an expanded JSON tree.
#[test]
fn memory_admission_bounds_decoded_json_body_allocations() {
    let many_attrs: Vec<KeyValue> = (0..80)
        .map(|i| KeyValue {
            key: format!("attr.key.{i:03}"),
            value: Some(AnyValue {
                value: Some(Value::StringValue(format!("value-{i:03}-padding"))),
            }),
        })
        .collect();
    let rich_span = Span {
        trace_id: trace_id_with_tail(0x84, 0x01).to_vec(),
        span_id: span_id(1, 1).to_vec(),
        name: "rich-body".to_owned(),
        kind: 3,
        start_time_unix_nano: 1_700_000_000_000_000_000,
        end_time_unix_nano: 1_700_000_000_000_000_500,
        attributes: many_attrs,
        ..Default::default()
    };
    let (rich_batch, rich_outcome) = project_resource_spans(
        &[ResourceSpans {
            resource: None,
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans: vec![rich_span],
                ..Default::default()
            }],
            ..Default::default()
        }],
        None,
        32 << 20,
    )
    .expect("project rich span");
    assert_eq!(rich_outcome.accepted_spans, 1);
    let attr_struct = rich_batch
        .column_by_name("attributes")
        .expect("attributes")
        .as_any()
        .downcast_ref::<StructArray>()
        .expect("Variant struct");
    let raw_meta_len = attr_struct
        .column_by_name("metadata")
        .and_then(|c| c.as_any().downcast_ref::<BinaryArray>())
        .expect("metadata bin")
        .value(0)
        .len();
    let raw_val_len = attr_struct
        .column_by_name("value")
        .and_then(|c| c.as_any().downcast_ref::<BinaryArray>())
        .expect("value bin")
        .value(0)
        .len();
    let raw_variant_len = raw_meta_len + raw_val_len;

    let mut tight_body_work =
        IdentityWork::observed(size_of::<serde_json::Value>() + raw_variant_len + 64);
    let tight_res = decode_span_bodies(&rich_batch, &[0], &mut tight_body_work);
    assert!(
        matches!(tight_res, Err(IdentityError::Resource { .. })),
        "raw Variant byte budget must refuse when decoded JSON tree exceeds grant"
    );
    assert_eq!(tight_body_work.held_bytes(), 0);

    // Positive control: under a sufficient grant, decoded JSON tree allocation
    // exceeds raw Variant size in admitted `peak_bytes` without duplicate backing Vecs.
    let mut full_body_work = IdentityWork::observed(64 << 10);
    let (decoded_bodies, body_alloc) = count_thread_allocation_stats(|| {
        decode_span_bodies(&rich_batch, &[0], &mut full_body_work).expect("sufficient body grant")
    });
    assert_eq!(decoded_bodies.len(), 1);
    let body_obs = full_body_work.observations().expect("body obs");
    assert_eq!(body_obs.body_decodes, 1);
    assert!(
        body_obs.peak_bytes > size_of::<serde_json::Value>() + raw_variant_len,
        "admitted body peak ({}) must account for expanded JSON tree beyond raw Variant ({raw_variant_len})",
        body_obs.peak_bytes
    );
    let body_total_alloc = body_alloc
        .allocated_bytes
        .saturating_add(body_alloc.reallocated_bytes);
    assert!(
        body_total_alloc <= body_obs.peak_bytes + 1_024,
        "body decode allocated {body_total_alloc} bytes against admitted peak {} bytes",
        body_obs.peak_bytes
    );
    drop(decoded_bodies);
    assert_eq!(full_body_work.held_bytes(), 0);
}

/// Verifies that adding visible hits with fixed decoded work and sufficient
/// output capacity does not trigger per-hit cancellation or clock polling.
///
/// # Panics
///
/// Panics when polling scales with visible hit count at constant work and growths.
#[test]
fn hit_count_does_not_add_per_hit_polling_with_spare_capacity() {
    let rows = 2_000usize;
    let target_trace = trace_id_with_tail(0x91, 0x01);
    let other_trace = trace_id_with_tail(0x92, 0x02);
    let trace_binding = span_trace_id_binding(None).expect("trace binding");
    let link_binding = span_incoming_link_binding(None, None).expect("link binding");

    // 1) Indexed dense posting lookup: constant 2,000-entry posting list,
    // 65 visible vs 128 visible hits (identical 7 growths, capacity 128).
    let indexed_trace_arr = FixedSizeBinaryArray::try_from_iter((0..rows).map(|_| target_trace))
        .expect("dense trace_id");
    let indexed_batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(indexed_trace_arr) as ArrayRef)])
            .expect("indexed batch");
    let ranges = encode_detached(&indexed_batch, &trace_binding, false);
    let mut low_flags = vec![false; rows];
    low_flags[..65].fill(true);
    let vis_low = VisibilityMask::from_booleans(&low_flags);
    let mut high_flags = vec![false; rows];
    high_flags[..128].fill(true);
    let vis_high = VisibilityMask::from_booleans(&high_flags);

    let mut work_low = IdentityWork::observed(16 << 20);
    let reopened = ReopenedIdentity::open(ranges.as_detached(), &trace_binding, &mut work_low)
        .expect("reopen");
    work_low.reset_observations();
    let out_low = reopened
        .lookup(&target_trace, Some(&vis_low), &mut work_low)
        .expect("lookup 65");
    assert_eq!(out_low.len(), 65);
    let obs_low = work_low.observations().expect("obs low");
    drop(out_low);

    let mut work_high = IdentityWork::observed(16 << 20);
    work_high.reset_observations();
    let out_high = reopened
        .lookup(&target_trace, Some(&vis_high), &mut work_high)
        .expect("lookup 128");
    assert_eq!(out_high.len(), 128);
    let obs_high = work_high.observations().expect("obs high");
    drop(out_high);
    assert_eq!(obs_high.growths, obs_low.growths);
    assert_eq!(
        obs_high.completed_units(WorkUnit::Rows),
        obs_low.completed_units(WorkUnit::Rows)
    );
    assert_eq!(
        obs_high.polls, obs_low.polls,
        "indexed lookup must not poll per visible hit when capacity already suffices"
    );

    // 2) Exact fallback (scalar & repeated): ALL rows visible in both runs
    // (identical 256 decoded keys & comparisons), varying ONLY matching hits
    // (65 vs 128, identical 7 growths -> capacity 128).
    let make_all_visible_batch = |matching_hits: usize| {
        let total = 256usize;
        let t_arr = FixedSizeBinaryArray::try_from_iter((0..total).map(|i| {
            if i < matching_hits {
                target_trace
            } else {
                other_trace
            }
        }))
        .expect("trace array");
        let elem_fields = Fields::from(vec![Field::new(
            "trace_id",
            DataType::FixedSizeBinary(16),
            false,
        )]);
        let sb = StructBuilder::new(
            elem_fields,
            vec![Box::new(arrow::array::FixedSizeBinaryBuilder::new(16))],
        );
        let mut lb = ListBuilder::new(sb);
        for i in 0..total {
            let key = if i < matching_hits {
                target_trace
            } else {
                other_trace
            };
            let values = lb.values();
            values
                .field_builder::<arrow::array::FixedSizeBinaryBuilder>(0)
                .expect("fb")
                .append_value(key)
                .expect("append");
            values.append(true);
            lb.append(true);
        }
        RecordBatch::try_from_iter([
            ("trace_id", Arc::new(t_arr) as ArrayRef),
            ("links", Arc::new(lb.finish()) as ArrayRef),
        ])
        .expect("batch")
    };
    let batch_65 = make_all_visible_batch(65);
    let batch_128 = make_all_visible_batch(128);

    let mut ex_low = IdentityWork::observed(16 << 20);
    let ex_out_low = exact_lookup(&batch_65, &trace_binding, &target_trace, None, &mut ex_low)
        .expect("exact 65");
    assert_eq!(ex_out_low.len(), 65);
    let ex_obs_low = ex_low.observations().expect("ex obs low");
    drop(ex_out_low);

    let mut ex_high = IdentityWork::observed(16 << 20);
    let ex_out_high = exact_lookup(
        &batch_128,
        &trace_binding,
        &target_trace,
        None,
        &mut ex_high,
    )
    .expect("exact 128");
    assert_eq!(ex_out_high.len(), 128);
    let ex_obs_high = ex_high.observations().expect("ex obs high");
    drop(ex_out_high);
    assert_eq!(ex_obs_high.growths, ex_obs_low.growths);
    assert_eq!(
        ex_obs_high.full_key_comparisons,
        ex_obs_low.full_key_comparisons
    );
    assert_eq!(
        ex_obs_high.completed_units(WorkUnit::Rows),
        ex_obs_low.completed_units(WorkUnit::Rows)
    );
    assert_eq!(ex_obs_high.polls, ex_obs_low.polls);

    let mut rep_low = IdentityWork::observed(16 << 20);
    let rep_out_low =
        exact_lookup(&batch_65, &link_binding, &target_trace, None, &mut rep_low).expect("rep 65");
    assert_eq!(rep_out_low.len(), 65);
    let rep_obs_low = rep_low.observations().expect("rep obs low");
    drop(rep_out_low);

    let mut rep_high = IdentityWork::observed(16 << 20);
    let rep_out_high = exact_lookup(
        &batch_128,
        &link_binding,
        &target_trace,
        None,
        &mut rep_high,
    )
    .expect("rep 128");
    assert_eq!(rep_out_high.len(), 128);
    let rep_obs_high = rep_high.observations().expect("rep obs high");
    drop(rep_out_high);
    assert_eq!(rep_obs_high.growths, rep_obs_low.growths);
    assert_eq!(
        rep_obs_high.full_key_comparisons,
        rep_obs_low.full_key_comparisons
    );
    assert_eq!(
        rep_obs_high.completed_units(WorkUnit::Rows),
        rep_obs_low.completed_units(WorkUnit::Rows)
    );
    assert_eq!(rep_obs_high.polls, rep_obs_low.polls);
}
