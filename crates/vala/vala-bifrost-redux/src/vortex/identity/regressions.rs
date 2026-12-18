//! Focused regression tests for decoded JSON container admission and
//! identity-specific diagnostic counter observation.

use serde_json::json;
use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::work::observe_identity_diagnostics_for_test;
use super::{
    EncodedIdentity, IdentityBuildOptions, IdentityError, IdentityWork, ReopenedIdentity,
    decode_span_bodies, span_trace_id_binding,
};
use crate::oracle::fused::test_support::count_thread_allocation_stats;
use crate::tables::traces::project_resource_spans;
use crate::vortex::text::observe_diagnostic_operations_for_test as observe_text_diagnostics;

/// Verifies that decoding many projected spans each carrying a singleton JSON
/// object (`{"a":true}`) admits full `IndexMap` container storage, refuses
/// grants sized below actual container requirements without releasing partial
/// results, and succeeds cleanly under a sufficient grant.
///
/// # Panics
///
/// Panics when live heap allocations exceed admitted `peak_bytes`, when a
/// shortfall grant succeeds instead of refusing, or when decoded JSON values
/// fail validation under a sufficient grant.
#[test]
fn decoded_singleton_json_objects_bounded_within_admitted_grant() {
    let span_count = 64usize;
    let resource_spans: Vec<ResourceSpans> = (0..span_count)
        .map(|i| {
            let mut trace_id = [0x41_u8; 16];
            trace_id[15] = u8::try_from(i).expect("small count");
            let span_id = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, trace_id[15]];
            let span = Span {
                trace_id: trace_id.to_vec(),
                span_id: span_id.to_vec(),
                name: format!("singleton-{i}"),
                kind: 3,
                start_time_unix_nano: 1_700_000_000_000_000_000 + u64::try_from(i).expect("idx"),
                end_time_unix_nano: 1_700_000_000_000_000_500 + u64::try_from(i).expect("idx"),
                attributes: vec![KeyValue {
                    key: "a".to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::BoolValue(true)),
                    }),
                }],
                ..Default::default()
            };
            ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".to_owned(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("svc".to_owned())),
                        }),
                    }],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "scope".to_owned(),
                        ..Default::default()
                    }),
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }
        })
        .collect();

    let (batch, outcome) =
        project_resource_spans(&resource_spans, None, 32 << 20).expect("project 64 spans");
    assert_eq!(outcome.accepted_spans, 64);
    let rows: Vec<u32> = (0..64).collect();

    // 1) Sufficient grant: actual live allocations must never exceed admitted `peak_bytes`.
    let mut generous_work = IdentityWork::observed(128 << 10);
    let (decoded, generous_alloc) = count_thread_allocation_stats(|| {
        decode_span_bodies(&batch, &rows, &mut generous_work).expect("generous decode succeeds")
    });
    assert_eq!(decoded.len(), span_count);
    for value in decoded.iter() {
        assert_eq!(value, &json!({ "a": true }));
    }
    let admitted_peak = generous_work.observations().expect("obs").peak_bytes;
    let total_allocated = generous_alloc
        .allocated_bytes
        .saturating_add(generous_alloc.reallocated_bytes);
    assert!(
        total_allocated <= admitted_peak,
        "decoded 64 singleton objects allocated {total_allocated} bytes exceeding admitted peak {admitted_peak}"
    );
    drop(decoded);
    assert_eq!(generous_work.held_bytes(), 0);

    // 2) Shortfall tight grant (covering naive 24B/entry estimate without full
    // `IndexMap` bucket/table overhead) must refuse cleanly with zero held bytes.
    let naive_24b_budget = span_count
        * (size_of::<String>() + size_of::<serde_json::Value>() + 24 + 1)
        + span_count * size_of::<serde_json::Value>();
    let mut tight_work = IdentityWork::observed(naive_24b_budget);
    let tight_res = decode_span_bodies(&batch, &rows, &mut tight_work);
    assert!(
        matches!(tight_res, Err(IdentityError::Resource { .. })),
        "grant of {naive_24b_budget} bytes below actual 64 singleton container storage must refuse"
    );
    assert_eq!(tight_work.held_bytes(), 0);

    // 3) Exact admitted-peak grant succeeds cleanly and returns matching values.
    let mut exact_work = IdentityWork::observed(admitted_peak);
    let exact_decoded =
        decode_span_bodies(&batch, &rows, &mut exact_work).expect("exact admitted peak succeeds");
    assert_eq!(exact_decoded.len(), span_count);
    for value in exact_decoded.iter() {
        assert_eq!(value, &json!({ "a": true }));
    }
    drop(exact_decoded);
    assert_eq!(exact_work.held_bytes(), 0);
}

/// Verifies on a zero-growth absent-key identity lookup that enabled diagnostics
/// observe positive identity-specific counter updates independently of output
/// reservation growth, while disabled diagnostics observe zero identity and
/// shared counter updates with identical heap allocations.
///
/// # Panics
///
/// Panics when enabled identity diagnostics fail to record positive updates on
/// zero-growth work, when disabled diagnostics perform any update, or when
/// allocation behavior diverges between enabled and disabled diagnostics.
#[test]
fn disabled_and_enabled_identity_diagnostics_observe_real_work_units() {
    let spans: Vec<ResourceSpans> = (0..4)
        .map(|i| {
            let mut trace_id = [0x52_u8; 16];
            trace_id[15] = u8::try_from(i).expect("small");
            let span_id = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x08, trace_id[15]];
            ResourceSpans {
                resource: None,
                scope_spans: vec![ScopeSpans {
                    scope: None,
                    spans: vec![Span {
                        trace_id: trace_id.to_vec(),
                        span_id: span_id.to_vec(),
                        name: format!("diag-{i}"),
                        kind: 3,
                        start_time_unix_nano: 1_700_000_000_000_000_000,
                        end_time_unix_nano: 1_700_000_000_000_000_500,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }
        })
        .collect();
    let (batch, outcome) = project_resource_spans(&spans, None, 16 << 20).expect("project");
    assert_eq!(outcome.accepted_spans, 4);

    let binding = span_trace_id_binding(None).expect("binding");
    let mut enc_work = IdentityWork::bounded(16 << 20);
    let encoded = EncodedIdentity::encode(
        &batch,
        &binding,
        IdentityBuildOptions {
            enable_bloom: false,
        },
        &mut enc_work,
    )
    .expect("encode")
    .into_owned_ranges();
    assert_eq!(enc_work.held_bytes(), 0);

    let missing_trace = [0xff_u8; 16];

    // 1) Enabled diagnostics: absent-key lookup causes zero output growths
    // (`growths == 0`) yet must emit positive identity-specific updates.
    let mut loud = IdentityWork::observed(4 << 20);
    let reopened_loud =
        ReopenedIdentity::open(encoded.as_detached(), &binding, &mut loud).expect("reopen loud");
    loud.reset_observations();
    let ((loud_hits, loud_alloc), loud_id_diag) = observe_identity_diagnostics_for_test(|| {
        count_thread_allocation_stats(|| {
            reopened_loud
                .lookup(&missing_trace, None, &mut loud)
                .expect("zero-growth absent lookup loud")
        })
    });
    assert!(loud_hits.is_empty());
    let loud_obs = loud.observations().expect("loud obs");
    assert_eq!(loud_obs.growths, 0);
    assert!(loud_obs.full_key_comparisons > 0);
    assert!(
        loud_id_diag.updates > 0,
        "enabled identity lookup must emit identity-specific diagnostic updates even with zero growth"
    );
    drop((loud_hits, reopened_loud));
    assert_eq!(loud.held_bytes(), 0);

    // 2) Disabled diagnostics: same absent-key lookup emits zero identity and
    // zero shared diagnostic updates with identical allocation counts.
    let mut quiet = IdentityWork::bounded(4 << 20);
    assert!(quiet.observations().is_none());
    let reopened_quiet =
        ReopenedIdentity::open(encoded.as_detached(), &binding, &mut quiet).expect("reopen quiet");
    let mut quiet_out = None;
    let quiet_text_diag = observe_text_diagnostics(|| {
        quiet_out = Some(observe_identity_diagnostics_for_test(|| {
            count_thread_allocation_stats(|| {
                reopened_quiet
                    .lookup(&missing_trace, None, &mut quiet)
                    .expect("zero-growth absent lookup quiet")
            })
        }));
    });
    let ((quiet_hits, quiet_alloc), quiet_id_diag) = quiet_out.expect("quiet run");
    assert!(quiet_hits.is_empty());
    assert_eq!(quiet_id_diag.updates, 0);
    assert_eq!(quiet_text_diag.updates, 0);
    assert_eq!(quiet_text_diag.locks, 0);
    assert_eq!(quiet_text_diag.clock_reads, 0);
    assert_eq!(quiet_alloc.total_calls(), loud_alloc.total_calls());
    assert_eq!(quiet_alloc.allocated_bytes, loud_alloc.allocated_bytes);
    drop((quiet_hits, reopened_quiet));
    assert_eq!(quiet.held_bytes(), 0);
}
