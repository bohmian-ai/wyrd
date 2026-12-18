//! Focused regression tests for decoded JSON container admission and
//! identity-specific diagnostic counter observation.

use std::sync::Arc;

use arrow::array::{ArrayRef, FixedSizeBinaryArray, StringArray};
use arrow::record_batch::RecordBatch;
use parquet::bloom_filter::Sbbf;
use serde_json::json;
use wyrd_tonic::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value};
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::format::{
    DIR_PAGE_KEYS, OwnedIdentityRanges, ROW_IDS_HEADER_BYTES, compute_dir_page_crc, open_dir_page,
};
use super::work::observe_identity_diagnostics_for_test;
use super::{
    EncodedIdentity, IdentityBinding, IdentityBuildOptions, IdentityError, IdentityWork,
    ReopenedIdentity, WorkUnit, decode_span_bodies, exact_lookup, exact_lookup_many,
    span_conversation_id_binding, span_trace_id_binding,
};
use crate::oracle::fused::test_support::count_thread_allocation_stats;
use crate::parquet::writer_properties::BLOOM_FPP;
use crate::tables::traces::project_resource_spans;
use crate::vortex::bloom::{
    BloomValue, SBBF_BLOCK_BYTES, filter_bytes, sbbf_block_index, sbbf_check_block, sbbf_hash_value,
};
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

/// Builds a sorted `FixedBinary(16)` trace batch with `key_count` distinct keys
/// (`2, 4, 6, ...`) so `0`/`1` precede key 0 and odd keys represent gaps.
///
/// # Panics
///
/// Panics if Arrow batch construction fails.
fn build_trace_key_batch(key_count: usize) -> (RecordBatch, IdentityBinding) {
    let ids: Vec<[u8; 16]> = (0..key_count)
        .map(|i| {
            let mut key = [0_u8; 16];
            let val = u64::try_from((i + 1) * 2).expect("small index");
            key[8..16].copy_from_slice(&val.to_be_bytes());
            key
        })
        .collect();
    let arr = FixedSizeBinaryArray::try_from_iter(ids.iter().copied()).expect("trace array");
    let batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(arr) as ArrayRef)]).expect("batch");
    let binding = span_trace_id_binding(None).expect("trace binding");
    (batch, binding)
}

/// Builds a sorted `Utf8` conversation batch with `key_count` distinct keys.
///
/// # Panics
///
/// Panics if Arrow batch construction fails.
fn build_conv_key_batch(key_count: usize) -> (RecordBatch, IdentityBinding) {
    let keys: Vec<String> = (0..key_count).map(|i| format!("conv-{i:06}")).collect();
    let arr = StringArray::from(keys);
    let batch = RecordBatch::try_from_iter([("gen_ai_conversation_id", Arc::new(arr) as ArrayRef)])
        .expect("conv batch");
    let binding = span_conversation_id_binding(None).expect("conv binding");
    (batch, binding)
}

/// Encodes `batch` into owned detached ranges with `enable_bloom`.
///
/// # Panics
///
/// Panics if encoding fails or reservations leak.
fn encode_owned_for_regression(
    batch: &RecordBatch,
    binding: &IdentityBinding,
    enable_bloom: bool,
) -> OwnedIdentityRanges {
    let mut work = IdentityWork::bounded(32 << 20);
    let encoded = EncodedIdentity::encode(
        batch,
        binding,
        IdentityBuildOptions { enable_bloom },
        &mut work,
    )
    .expect("encode identity");
    let owned = encoded.into_owned_ranges();
    assert_eq!(work.held_bytes(), 0);
    owned
}

/// Encodes one 16-byte big-endian test trace key for integer `val`.
fn trace_key_for_u64(val: u64) -> [u8; 16] {
    let mut key = [0_u8; 16];
    key[8..16].copy_from_slice(&val.to_be_bytes());
    key
}

/// Verifies that `ReopenedIdentity::open` performs strictly constant O(1)
/// header framing and zero heap allocations across growing key directories
/// (16 vs 1,024 keys) for both fixed-width and UTF-8 keys, with and without
/// Bloom filters, and that `row_ids` combined CRC32C matches a direct checksum.
///
/// # Panics
///
/// Panics when `open()` allocates, when `bytes_touched` scales with key count,
/// or when `row_ids` header CRC32C disagrees with the full payload CRC32C.
#[test]
fn open_complexity_and_allocations_are_constant_across_directory_sizes() {
    let (trace_16, trace_bind) = build_trace_key_batch(16);
    let (trace_1024, _) = build_trace_key_batch(1_024);
    let (conv_16, conv_bind) = build_conv_key_batch(16);
    let (conv_1024, _) = build_conv_key_batch(1_024);

    for enable_bloom in [false, true] {
        let small = encode_owned_for_regression(&trace_16, &trace_bind, enable_bloom);
        let large = encode_owned_for_regression(&trace_1024, &trace_bind, enable_bloom);

        let expected_small_crc = crc32c::crc32c(&small.row_ids[ROW_IDS_HEADER_BYTES..]);
        let stored_small_crc = u32::from_le_bytes(small.row_ids[8..12].try_into().expect("crc"));
        assert_eq!(stored_small_crc, expected_small_crc);

        let expected_large_crc = crc32c::crc32c(&large.row_ids[ROW_IDS_HEADER_BYTES..]);
        let stored_large_crc = u32::from_le_bytes(large.row_ids[8..12].try_into().expect("crc"));
        assert_eq!(stored_large_crc, expected_large_crc);

        let mut work_small = IdentityWork::observed(0);
        let (reopened_small, alloc_small) = count_thread_allocation_stats(|| {
            ReopenedIdentity::open(small.as_detached(), &trace_bind, &mut work_small)
                .expect("open 16")
        });
        let obs_small = work_small.observations().expect("obs small");

        let mut work_large = IdentityWork::observed(0);
        let (reopened_large, alloc_large) = count_thread_allocation_stats(|| {
            ReopenedIdentity::open(large.as_detached(), &trace_bind, &mut work_large)
                .expect("open 1024")
        });
        let obs_large = work_large.observations().expect("obs large");

        assert_eq!(reopened_small.distinct_keys(), 16);
        assert_eq!(reopened_large.distinct_keys(), 1_024);
        assert_eq!(alloc_small.total_calls(), 0);
        assert_eq!(alloc_large.total_calls(), 0);
        assert_eq!(obs_small.directory_pages_read, 0);
        assert_eq!(obs_large.directory_pages_read, 0);
        assert_eq!(obs_small.bloom_pages_validated, 0);
        assert_eq!(obs_large.bloom_pages_validated, 0);
        assert_eq!(
            obs_small.bytes_touched, obs_large.bytes_touched,
            "open() bytes_touched must stay constant across 16 vs 1,024 keys (bloom={enable_bloom})"
        );
        println!(
            "[open_complexity] trace_id bloom={enable_bloom}: 16-key bytes_touched={} allocs={}, 1024-key bytes_touched={} allocs={}",
            obs_small.bytes_touched,
            alloc_small.total_calls(),
            obs_large.bytes_touched,
            alloc_large.total_calls()
        );
        assert_eq!(work_small.held_bytes(), 0);
        assert_eq!(work_large.held_bytes(), 0);

        let c_small = encode_owned_for_regression(&conv_16, &conv_bind, enable_bloom);
        let c_large = encode_owned_for_regression(&conv_1024, &conv_bind, enable_bloom);

        let mut c_work_small = IdentityWork::observed(0);
        let (c_reopened_small, c_alloc_small) = count_thread_allocation_stats(|| {
            ReopenedIdentity::open(c_small.as_detached(), &conv_bind, &mut c_work_small)
                .expect("open conv 16")
        });
        let c_obs_small = c_work_small.observations().expect("c obs small");

        let mut c_work_large = IdentityWork::observed(0);
        let (c_reopened_large, c_alloc_large) = count_thread_allocation_stats(|| {
            ReopenedIdentity::open(c_large.as_detached(), &conv_bind, &mut c_work_large)
                .expect("open conv 1024")
        });
        let c_obs_large = c_work_large.observations().expect("c obs large");

        assert_eq!(c_reopened_small.distinct_keys(), 16);
        assert_eq!(c_reopened_large.distinct_keys(), 1_024);
        assert_eq!(c_alloc_small.total_calls(), 0);
        assert_eq!(c_alloc_large.total_calls(), 0);
        assert_eq!(c_obs_small.bytes_touched, c_obs_large.bytes_touched);
        println!(
            "[open_complexity] conv_id bloom={enable_bloom}: 16-key bytes_touched={} allocs={}, 1024-key bytes_touched={} allocs={}",
            c_obs_small.bytes_touched,
            c_alloc_small.total_calls(),
            c_obs_large.bytes_touched,
            c_alloc_large.total_calls()
        );
    }
}

/// Verifies that missing and selective lookups probe only `O(log P)` directory
/// pages without Bloom, and `0` directory pages plus a single Bloom page on
/// Bloom misses, rather than scanning the full directory or bitset.
///
/// # Panics
///
/// Panics when a lookup scans more pages or bytes than logarithmic page bounds.
#[test]
fn missing_and_present_lookups_probe_only_logarithmic_pages_and_single_bloom_page() {
    let key_count = 1_024usize;
    let total_pages = key_count.div_ceil(DIR_PAGE_KEYS);
    assert_eq!(total_pages, 16);
    let (batch, binding) = build_trace_key_batch(key_count);

    // 1) Without Bloom: missing keys at start, middle, page boundary, and end
    // probe at most floor(log2(16)) + 1 = 5 pages, never all 16.
    let no_bloom = encode_owned_for_regression(&batch, &binding, false);
    let mut work = IdentityWork::observed(4 << 20);
    let reopened =
        ReopenedIdentity::open(no_bloom.as_detached(), &binding, &mut work).expect("reopen");

    let missing_probes = [
        trace_key_for_u64(0),     // before first key
        trace_key_for_u64(3),     // inside page 0 gap
        trace_key_for_u64(129),   // between page 0 and page 1
        trace_key_for_u64(1_025), // middle page gap
        trace_key_for_u64(9_999), // after last key
    ];
    for missing in missing_probes {
        work.reset_observations();
        let hits = reopened.lookup(&missing, None, &mut work).expect("miss");
        assert!(hits.is_empty());
        let obs = work.observations().expect("obs");
        assert!(
            obs.directory_pages_read >= 1 && obs.directory_pages_read <= 5,
            "expected 1..=5 pages probed out of {total_pages}, got {}",
            obs.directory_pages_read
        );
        assert!(
            obs.bytes_touched < no_bloom.key_directory.len() / 2,
            "selective miss touched {} of {} directory bytes",
            obs.bytes_touched,
            no_bloom.key_directory.len()
        );
        println!(
            "[miss_no_bloom] pages_read={}/{total_pages}, bytes_touched={}/{}",
            obs.directory_pages_read,
            obs.bytes_touched,
            no_bloom.key_directory.len()
        );
    }

    // Present lookup also reads at most 5 directory pages and only its 4-byte row slice.
    work.reset_observations();
    let hit = reopened
        .lookup(&trace_key_for_u64(200), None, &mut work)
        .expect("present key");
    assert_eq!(&*hit, &[99]);
    let hit_obs = work.observations().expect("hit obs");
    assert!(hit_obs.directory_pages_read >= 1 && hit_obs.directory_pages_read <= 5);
    assert!(hit_obs.bytes_touched < no_bloom.key_directory.len() / 2);
    drop((hit, reopened));
    assert_eq!(work.held_bytes(), 0);

    // 2) With Bloom (2,048 distinct keys -> multi-page Bloom bitset):
    // missing key prunes on 1 Bloom page and reads 0 directory pages.
    let (large_batch, large_binding) = build_trace_key_batch(2_048);
    let with_bloom = encode_owned_for_regression(&large_batch, &large_binding, true);
    let bloom_len = with_bloom.bloom.as_ref().expect("bloom").len();
    assert!(bloom_len > 2_048);

    let mut bloom_work = IdentityWork::observed(4 << 20);
    let reopened_bloom =
        ReopenedIdentity::open(with_bloom.as_detached(), &large_binding, &mut bloom_work)
            .expect("open bloom");
    bloom_work.reset_observations();
    let miss = reopened_bloom
        .lookup(&trace_key_for_u64(999_999), None, &mut bloom_work)
        .expect("bloom miss");
    assert!(miss.is_empty());
    let miss_obs = bloom_work.observations().expect("miss obs");
    assert_eq!(miss_obs.bloom_probes, 1);
    assert_eq!(miss_obs.bloom_pruned, 1);
    assert_eq!(miss_obs.bloom_pages_validated, 1);
    assert_eq!(miss_obs.directory_pages_read, 0);
    assert_eq!(miss_obs.lookup_range_reads, 0);
    assert_eq!(miss_obs.full_key_comparisons, 0);
    assert!(
        miss_obs.bytes_touched <= 1_028,
        "Bloom miss must validate only one 1 KiB page (1,028B), touched {}",
        miss_obs.bytes_touched
    );
    println!(
        "[miss_with_bloom] bloom_pages_validated={}, dir_pages_read={}, bytes_touched={}/{}",
        miss_obs.bloom_pages_validated,
        miss_obs.directory_pages_read,
        miss_obs.bytes_touched,
        bloom_len
    );
    drop((miss, reopened_bloom));
    assert_eq!(bloom_work.held_bytes(), 0);
}

/// Verifies lazy per-page corruption detection and isolation:
/// - Corrupting a consumed page fails terminally with zero partial output and
///   released grants for both present and absent keys.
/// - Corrupting an unrelated untouched directory or Bloom page leaves
///   selective queries that do not touch it unaffected, while queries touching it
///   fail terminally.
/// - Borrowed SBBF block probing matches `parquet::bloom_filter::Sbbf` bit-for-bit.
///
/// # Panics
///
/// Panics when any corruption escapes detection, when unrelated selective
/// lookups fail, or when borrowed Bloom probing disagrees with `Sbbf`.
#[test]
fn lazy_page_corruption_fails_consumed_and_tolerates_untouched_pages() {
    let key_count = 1_024usize;
    let total_pages = key_count.div_ceil(DIR_PAGE_KEYS);
    assert_eq!(total_pages, 16);
    let (batch, binding) = build_trace_key_batch(key_count);
    let base = encode_owned_for_regression(&batch, &binding, false);

    // Helper returning byte span `[start..end)` in `key_directory` for page `p`.
    let page_byte_span = |dir: &[u8], page_idx: usize| -> (usize, usize) {
        let pages_base = 20 + total_pages * 4;
        let read_u32 = |off: usize| -> usize {
            usize::try_from(u32::from_le_bytes(
                dir[off..off + 4].try_into().expect("u32"),
            ))
            .expect("usize")
        };
        let rel_start = if page_idx == 0 {
            0
        } else {
            read_u32(20 + (page_idx - 1) * 4)
        };
        let rel_end = read_u32(20 + page_idx * 4);
        (pages_base + rel_start, pages_base + rel_end)
    };

    // 1) Corrupt page 15 (the last page):
    // Key `2` (index 0 on page 0) visits pages 8 -> 4 -> 2 -> 1 -> 0 and NEVER
    // touches page 15, so selective lookup for key `2` succeeds cleanly.
    // Key `2048` (on page 15) and absent key `2047` (between keys on page 15)
    // DO touch page 15 and must fail terminally with `Corrupt` and 0 held bytes.
    let mut corrupt_p15 = base.clone();
    let (p15_start, p15_end) = page_byte_span(&corrupt_p15.key_directory, 15);
    corrupt_p15.key_directory[usize::midpoint(p15_start, p15_end)] ^= 0xff;

    let mut work = IdentityWork::observed(4 << 20);
    let reopened_p15 =
        ReopenedIdentity::open(corrupt_p15.as_detached(), &binding, &mut work).expect("O(1) open");
    let hit_p0 = reopened_p15
        .lookup(&trace_key_for_u64(2), None, &mut work)
        .expect("untouched page 0 lookup succeeds despite corrupt page 15");
    assert_eq!(&*hit_p0, &[0]);
    drop(hit_p0);
    assert_eq!(work.held_bytes(), 0);

    assert!(matches!(
        reopened_p15.lookup(&trace_key_for_u64(2_048), None, &mut work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    assert!(matches!(
        reopened_p15.lookup(&trace_key_for_u64(2_047), None, &mut work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // Even in `lookup_many` where key `2` matches first, touching corrupt page 15
    // fails terminally with zero partial output and zero held bytes.
    assert!(matches!(
        reopened_p15.lookup_many(
            &[&trace_key_for_u64(2), &trace_key_for_u64(2_048)],
            None,
            &mut work,
        ),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 2) Corrupt page 8 (root page probed during page binary search):
    // Absent key `1` (normally on page 0) still probes page 8 first and fails
    // terminally with `Corrupt` rather than returning a silent empty miss.
    let mut corrupt_p8 = base.clone();
    let (p8_start, _) = page_byte_span(&corrupt_p8.key_directory, 8);
    corrupt_p8.key_directory[p8_start + 12] ^= 0xff;
    let reopened_p8 =
        ReopenedIdentity::open(corrupt_p8.as_detached(), &binding, &mut work).expect("O(1) open");
    assert!(matches!(
        reopened_p8.lookup(&trace_key_for_u64(1), None, &mut work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 3) Corrupting a page's `page_ends` offset slot fails on access.
    let mut corrupt_offset = base;
    corrupt_offset.key_directory[20 + 8 * 4] ^= 0x01;
    let reopened_off = ReopenedIdentity::open(corrupt_offset.as_detached(), &binding, &mut work)
        .expect("O(1) open");
    assert!(matches!(
        reopened_off.lookup(&trace_key_for_u64(1), None, &mut work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 4) Multi-page Bloom parity with `Sbbf` and per-page Bloom isolation.
    let (bloom_batch, bloom_binding) = build_trace_key_batch(2_048);
    let bloom_owned = encode_owned_for_regression(&bloom_batch, &bloom_binding, true);
    let bloom_bytes = bloom_owned.bloom.as_ref().expect("bloom").clone();
    let bitset_len = usize::try_from(u32::from_le_bytes(
        bloom_bytes[8..12].try_into().expect("bitset_len"),
    ))
    .expect("usize");
    let num_blocks = bitset_len / SBBF_BLOCK_BYTES;
    let blocks_per_page = num_blocks.min(32);
    let page_count = num_blocks / blocks_per_page;
    assert!(page_count >= 2, "expected multi-page Bloom bitset");
    let page_stride = blocks_per_page * SBBF_BLOCK_BYTES + 4;

    // Reconstruct raw unpaged bitset and verify `Sbbf::new` agrees with borrowed probe
    // on every present and absent key.
    let mut raw_bitset = Vec::with_capacity(bitset_len);
    for p in 0..page_count {
        let p_start = 16 + p * page_stride;
        raw_bitset.extend_from_slice(&bloom_bytes[p_start..p_start + blocks_per_page * 32]);
    }
    let sbbf = Sbbf::new(&raw_bitset);
    let mut sbbf_check_bytes = filter_bytes(2_048, BLOOM_FPP).expect("filter_bytes");
    assert!(sbbf_check_bytes >= bitset_len);
    sbbf_check_bytes = raw_bitset.len();
    assert_eq!(sbbf_check_bytes, bitset_len);

    for i in 0..2_048_u64 {
        let key = trace_key_for_u64((i + 1) * 2);
        let hash = sbbf_hash_value(&BloomValue::Bytes(&key));
        let block_idx = sbbf_block_index(num_blocks, hash);
        let block_bytes: [u8; 32] = raw_bitset[block_idx * 32..(block_idx + 1) * 32]
            .try_into()
            .expect("32 bytes");
        assert!(sbbf_check_block(&block_bytes, hash));
        assert!(sbbf.check(key.as_slice()));

        let miss_key = trace_key_for_u64((i + 1) * 2 + 1);
        let miss_hash = sbbf_hash_value(&BloomValue::Bytes(&miss_key));
        let miss_block_idx = sbbf_block_index(num_blocks, miss_hash);
        let miss_block: [u8; 32] = raw_bitset[miss_block_idx * 32..(miss_block_idx + 1) * 32]
            .try_into()
            .expect("32 bytes");
        assert_eq!(
            sbbf_check_block(&miss_block, miss_hash),
            sbbf.check(miss_key.as_slice())
        );
    }

    // Corrupt Bloom page 0, keep page 1 intact: a key hashing to page 1 still
    // succeeds while a key hashing to page 0 fails terminally with `Corrupt`.
    let key_in_p0 = (0..10_000_u64)
        .map(trace_key_for_u64)
        .find(|k| {
            sbbf_block_index(num_blocks, sbbf_hash_value(&BloomValue::Bytes(k))) / blocks_per_page
                == 0
        })
        .expect("key in bloom page 0");
    let key_in_p1 = (0..10_000_u64)
        .map(|i| trace_key_for_u64(i * 2 + 1))
        .find(|k| {
            sbbf_block_index(num_blocks, sbbf_hash_value(&BloomValue::Bytes(k))) / blocks_per_page
                == 1
        })
        .expect("missing key in bloom page 1");

    let mut corrupt_bloom = bloom_owned;
    corrupt_bloom.bloom.as_mut().expect("bloom")[16 + 5] ^= 0xff;
    let reopened_corrupt_bloom =
        ReopenedIdentity::open(corrupt_bloom.as_detached(), &bloom_binding, &mut work)
            .expect("O(1) Bloom open");
    let p1_res = reopened_corrupt_bloom
        .lookup(&key_in_p1, None, &mut work)
        .expect("untouched Bloom page 1 probe succeeds");
    assert!(p1_res.is_empty());
    assert!(matches!(
        reopened_corrupt_bloom.lookup(&key_in_p0, None, &mut work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);
}

/// Verifies that oversized or padded metadata slices reject in strict O(1)
/// time before computing CRC32C, touching zero payload bytes and allocating
/// zero heap bytes.
///
/// # Panics
///
/// Panics when oversized metadata succeeds or touches/checksums payload bytes.
#[test]
fn oversized_metadata_rejects_before_crc_in_constant_time() {
    let (batch, binding) = build_trace_key_batch(16);
    let owned = encode_owned_for_regression(&batch, &binding, false);

    // 1) Appended 1 KiB trailing garbage (within `MAX_METADATA_BYTES`) mismatches
    // `expected_len` before CRC32C is computed.
    let mut small_padded = owned.clone();
    small_padded
        .metadata
        .resize(small_padded.metadata.len() + 1_024, 0xaa);
    let mut small_pad_work = IdentityWork::observed(0);
    let (small_pad_res, small_pad_alloc) = count_thread_allocation_stats(|| {
        ReopenedIdentity::open(small_padded.as_detached(), &binding, &mut small_pad_work)
    });
    assert!(matches!(small_pad_res, Err(IdentityError::Corrupt { .. })));
    let small_pad_obs = small_pad_work.observations().expect("small pad obs");
    assert_eq!(small_pad_obs.bytes_touched, 0);
    assert!(small_pad_alloc.total_calls() <= 1 && small_pad_alloc.allocated_bytes <= 128);
    assert_eq!(small_pad_work.held_bytes(), 0);

    // 2) Appended 1 MiB trailing garbage rejects at `MAX_METADATA_BYTES` in O(1).
    let mut padded = owned.clone();
    padded
        .metadata
        .resize(padded.metadata.len() + (1 << 20), 0xaa);
    let mut pad_work = IdentityWork::observed(0);
    let (pad_res, pad_alloc) = count_thread_allocation_stats(|| {
        ReopenedIdentity::open(padded.as_detached(), &binding, &mut pad_work)
    });
    assert!(matches!(pad_res, Err(IdentityError::Corrupt { .. })));
    let pad_obs = pad_work.observations().expect("pad obs");
    assert_eq!(pad_obs.bytes_touched, 0);
    assert!(pad_alloc.total_calls() <= 1 && pad_alloc.allocated_bytes <= 128);
    assert_eq!(pad_work.held_bytes(), 0);

    // 3) Crafted 128 KiB metadata with matching `col_len` exceeds `MAX_METADATA_BYTES`.
    let mut crafted = owned;
    let huge_len = 128 * 1024;
    crafted.metadata.resize(huge_len, b'a');
    let col_len_u32 = u32::try_from(huge_len - 59).expect("u32");
    crafted.metadata[43..47].copy_from_slice(&col_len_u32.to_le_bytes());
    crafted.metadata[51..55].copy_from_slice(&0_u32.to_le_bytes());
    let mut crafted_work = IdentityWork::observed(0);
    let (crafted_res, crafted_alloc) = count_thread_allocation_stats(|| {
        ReopenedIdentity::open(crafted.as_detached(), &binding, &mut crafted_work)
    });
    assert!(matches!(crafted_res, Err(IdentityError::Corrupt { .. })));
    let crafted_obs = crafted_work.observations().expect("crafted obs");
    assert_eq!(crafted_obs.bytes_touched, 0);
    assert!(crafted_alloc.total_calls() <= 1 && crafted_alloc.allocated_bytes <= 128);
    assert_eq!(crafted_work.held_bytes(), 0);
}

/// Verifies multi-page variable-length `gen_ai_conversation_id` lookups across
/// `150` distinct variable-length keys (3 pages with a partial final page of
/// `22` keys), checking page boundaries (`0`, `63`, `64`, `127`, `128`, `149`),
/// duplicate rows, null exclusion, absent keys, and partial-page corruption
/// against exact batch evaluation.
///
/// # Panics
///
/// Panics when reopened variable-length lookups diverge from exact evaluation
/// or miss page corruption.
#[test]
fn multipage_variable_length_conversation_id_boundary_lookups() {
    let distinct_count = 150usize;
    let keys: Vec<String> = (0..distinct_count)
        .map(|i| format!("conv-{i:04}-{}", "z".repeat((i % 9) + 1)))
        .collect();

    // Include null rows and duplicate rows on page boundaries (`0`, `63`, `64`,
    // `127`, `128`, `149`) in non-sorted batch row order.
    let boundary_indices = [0usize, 63, 64, 127, 128, 149];
    let mut rows: Vec<Option<String>> =
        Vec::with_capacity(distinct_count + boundary_indices.len() + 2);
    rows.push(None);
    for &b in boundary_indices.iter().rev() {
        rows.push(Some(keys[b].clone()));
    }
    for key in keys.iter().rev() {
        rows.push(Some(key.clone()));
    }
    rows.push(None);

    let arr = StringArray::from(rows);
    let batch = RecordBatch::try_from_iter([("gen_ai_conversation_id", Arc::new(arr) as ArrayRef)])
        .expect("varlen conv batch");
    let binding = span_conversation_id_binding(None).expect("conv binding");

    for enable_bloom in [false, true] {
        let owned = encode_owned_for_regression(&batch, &binding, enable_bloom);
        let mut work = IdentityWork::observed(4 << 20);
        let reopened =
            ReopenedIdentity::open(owned.as_detached(), &binding, &mut work).expect("open conv");

        // Exact parity on all boundary keys and representative mid-page keys.
        for idx in [0, 1, 31, 63, 64, 95, 127, 128, 139, 149] {
            work.reset_observations();
            let got = reopened
                .lookup(keys[idx].as_bytes(), None, &mut work)
                .expect("lookup varlen key");
            let mut exact_work = IdentityWork::bounded(4 << 20);
            let expected = exact_lookup(
                &batch,
                &binding,
                keys[idx].as_bytes(),
                None,
                &mut exact_work,
            )
            .expect("exact varlen key");
            assert_eq!(&*got, &*expected, "mismatch for key index {idx}");
            if boundary_indices.contains(&idx) {
                assert_eq!(got.len(), 2, "boundary key {idx} must return both rows");
            } else {
                assert_eq!(got.len(), 1);
            }
            let obs = work.observations().expect("obs");
            assert!(obs.directory_pages_read >= 1 && obs.directory_pages_read <= 2);
        }

        // Absent keys: before first, mid-page, between pages 0/1, between pages 1/2, after last.
        let absent = [
            "conv-0000",              // before first
            "conv-0030-a",            // mid page 0
            "conv-0063-zzzzzzzzzzzz", // between page 0 and page 1
            "conv-0127-zzzzzzzzzzzz", // between page 1 and page 2
            "conv-9999-z",            // after last
        ];
        for miss in absent {
            work.reset_observations();
            let got = reopened
                .lookup(miss.as_bytes(), None, &mut work)
                .expect("absent varlen lookup");
            let mut exact_work = IdentityWork::bounded(4 << 20);
            let expected = exact_lookup(&batch, &binding, miss.as_bytes(), None, &mut exact_work)
                .expect("exact absent varlen");
            assert!(got.is_empty());
            assert!(expected.is_empty());
            let obs = work.observations().expect("obs");
            if enable_bloom {
                assert_eq!(obs.directory_pages_read, 0);
            } else {
                assert!(obs.directory_pages_read >= 1 && obs.directory_pages_read <= 2);
            }
        }
        assert_eq!(work.held_bytes(), 0);
    }

    // Corrupting the partial final page (page 2) leaves page-0/1 selective
    // queries unaffected when untouched, while failing page-2 lookups terminally.
    let mut corrupt_partial = encode_owned_for_regression(&batch, &binding, false);
    let page_count = distinct_count.div_ceil(DIR_PAGE_KEYS);
    assert_eq!(page_count, 3);
    let pages_base = 20 + page_count * 4;
    let p2_rel_start = usize::try_from(u32::from_le_bytes(
        corrupt_partial.key_directory[20 + 4..20 + 8]
            .try_into()
            .expect("p2 start"),
    ))
    .expect("usize");
    let p2_rel_end = usize::try_from(u32::from_le_bytes(
        corrupt_partial.key_directory[20 + 8..20 + 12]
            .try_into()
            .expect("p2 end"),
    ))
    .expect("usize");
    let p2_mid = usize::midpoint(pages_base + p2_rel_start, pages_base + p2_rel_end);
    corrupt_partial.key_directory[p2_mid] ^= 0xff;

    let mut err_work = IdentityWork::observed(4 << 20);
    let reopened_partial =
        ReopenedIdentity::open(corrupt_partial.as_detached(), &binding, &mut err_work)
            .expect("O(1) open");
    // Page 0 lookup visits pages 1 -> 0 without touching partial page 2.
    let p0_hit = reopened_partial
        .lookup(keys[63].as_bytes(), None, &mut err_work)
        .expect("untouched page 0 succeeds despite corrupt page 2");
    assert_eq!(p0_hit.len(), 2);
    drop(p0_hit);

    for bad_idx in [128usize, 149] {
        assert!(matches!(
            reopened_partial.lookup(keys[bad_idx].as_bytes(), None, &mut err_work),
            Err(IdentityError::Corrupt { .. })
        ));
        assert_eq!(err_work.held_bytes(), 0);
    }
    assert!(matches!(
        reopened_partial.lookup(b"conv-9999-z", None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);
}

/// Verifies that encoding large row/key volumes and `lookup_many` over many
/// Bloom-pruned negative keys meter cancellation checks at `WorkUnit` bounds
/// during serialization and Bloom probing, and release all reservations cleanly.
///
/// # Panics
///
/// Panics when serialization or negative Bloom probing skips `WorkUnit`
/// polling, exceeds `WorkUnit` interval limits, or leaks reservations.
#[test]
fn encoding_and_negative_lookup_many_meter_work_units_under_cancellation() {
    // 1) Encode 18,000 rows / 2,500 distinct keys (> 2 * WorkUnit::Rows and
    // > 2 * WorkUnit::Keys) cleanly first to verify all WorkUnit intervals stay
    // bounded and obtain exact post-collection serialization poll counts.
    let total_rows = 18_000usize;
    let distinct_keys = 2_500usize;
    let row_ids_data: Vec<[u8; 16]> = (0..total_rows)
        .map(|i| trace_key_for_u64(u64::try_from((i % distinct_keys) + 1).expect("small")))
        .collect();
    let arr = FixedSizeBinaryArray::try_from_iter(row_ids_data.iter().copied()).expect("arr");
    let batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(arr) as ArrayRef)]).expect("batch");
    let binding = span_trace_id_binding(None).expect("binding");

    let mut baseline_enc_work = IdentityWork::observed(32 << 20);
    baseline_enc_work.record_intervals_for_test();
    let encoded_ok = EncodedIdentity::encode(
        &batch,
        &binding,
        IdentityBuildOptions { enable_bloom: true },
        &mut baseline_enc_work,
    )
    .expect("baseline encode succeeds");
    let enc_base_obs = baseline_enc_work.observations().expect("base enc obs");
    let enc_total_polls = enc_base_obs.polls;
    let enc_total_rows_work = enc_base_obs.completed_units(WorkUnit::Rows);
    let enc_total_keys_work = enc_base_obs.completed_units(WorkUnit::Keys);
    assert!(
        enc_total_rows_work > total_rows * 2,
        "serialization must meter row work well beyond collection ({enc_total_rows_work})"
    );
    assert!(
        enc_total_keys_work > distinct_keys,
        "directory + Bloom serialization must meter key work ({enc_total_keys_work})"
    );
    assert!(
        enc_base_obs
            .intervals_including_exit(WorkUnit::Rows)
            .iter()
            .all(|&u| u <= WorkUnit::Rows.limit())
    );
    assert!(
        enc_base_obs
            .intervals_including_exit(WorkUnit::Keys)
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );
    let owned = encoded_ok.into_owned_ranges();
    assert_eq!(baseline_enc_work.held_bytes(), 0);

    // Cancel late inside serialization (past input collection and row_ids, inside
    // directory/Bloom serialization) and verify bounded intervals + full release.
    let mut enc_cancel_work = IdentityWork::observed(32 << 20);
    enc_cancel_work.record_intervals_for_test();
    enc_cancel_work.cancel_at_poll_for_test(enc_total_polls - 2);
    let enc_res = EncodedIdentity::encode(
        &batch,
        &binding,
        IdentityBuildOptions { enable_bloom: true },
        &mut enc_cancel_work,
    );
    assert!(matches!(enc_res, Err(IdentityError::Cancelled { .. })));
    let enc_cancel_obs = enc_cancel_work.observations().expect("cancel enc obs");
    assert!(
        enc_cancel_obs.completed_units(WorkUnit::Rows) > total_rows,
        "cancellation must occur during serialization after input collection ({} > {total_rows})",
        enc_cancel_obs.completed_units(WorkUnit::Rows)
    );
    assert!(
        enc_cancel_obs.completed_units(WorkUnit::Keys) > 0
            && enc_cancel_obs.completed_units(WorkUnit::Keys) < enc_total_keys_work,
        "key/Bloom serialization must make positive progress and abort before completion ({}/{enc_total_keys_work})",
        enc_cancel_obs.completed_units(WorkUnit::Keys)
    );
    assert!(
        enc_cancel_obs
            .intervals_including_exit(WorkUnit::Rows)
            .iter()
            .all(|&u| u <= WorkUnit::Rows.limit())
    );
    assert!(
        enc_cancel_obs
            .intervals_including_exit(WorkUnit::Keys)
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );
    assert_eq!(enc_cancel_work.held_bytes(), 0);

    // 2) Negative `lookup_many` over 3,000 missing keys (> 2 * WorkUnit::Keys):
    // measure complete negative pass first, then cancel strictly inside the
    // Bloom-pruning loop (after initial validation finishes and bloom_pruned > 0).
    let missing_count = 3_000usize;
    let missing_owned: Vec<[u8; 16]> = (0..u64::try_from(missing_count).expect("u64"))
        .map(|i| trace_key_for_u64(100_000 + i))
        .collect();
    let missing_refs: Vec<&[u8]> = missing_owned.iter().map(<[u8; 16]>::as_slice).collect();

    let mut base_lookup_work = IdentityWork::observed(4 << 20);
    let reopened =
        ReopenedIdentity::open(owned.as_detached(), &binding, &mut base_lookup_work).expect("open");
    base_lookup_work.reset_observations();
    base_lookup_work.record_intervals_for_test();
    let full_miss = reopened
        .lookup_many(&missing_refs, None, &mut base_lookup_work)
        .expect("complete negative lookup_many");
    assert!(full_miss.is_empty());
    drop(full_miss);
    let base_lookup_obs = base_lookup_work.observations().expect("base lookup obs");
    let lookup_total_polls = base_lookup_obs.polls;
    assert!(base_lookup_obs.bloom_pruned > missing_count / 2);
    assert!(
        base_lookup_obs
            .intervals_including_exit(WorkUnit::Keys)
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );

    let mut lookup_work = IdentityWork::observed(4 << 20);
    lookup_work.reset_observations();
    lookup_work.record_intervals_for_test();
    lookup_work.cancel_at_poll_for_test(lookup_total_polls - 1);
    let res = reopened.lookup_many(&missing_refs, None, &mut lookup_work);
    assert!(matches!(res, Err(IdentityError::Cancelled { .. })));
    let obs = lookup_work.observations().expect("obs");
    assert!(obs.polls >= lookup_total_polls - 1);
    assert!(
        obs.bloom_pages_validated > 0 && obs.bloom_pages_validated < missing_refs.len(),
        "negative lookup_many must probe positive Bloom pages before aborting ({}/{})",
        obs.bloom_pages_validated,
        missing_refs.len()
    );
    assert!(
        obs.bloom_pruned > 0 && obs.bloom_pruned < missing_refs.len(),
        "negative lookup_many must record positive Bloom-pruned misses before aborting ({}/{})",
        obs.bloom_pruned,
        missing_refs.len()
    );
    assert!(
        obs.completed_units(WorkUnit::Keys) > missing_refs.len()
            && obs.completed_units(WorkUnit::Keys)
                < base_lookup_obs.completed_units(WorkUnit::Keys),
        "cancellation must occur inside the Bloom-probe loop after key validation ({}..{})",
        missing_refs.len(),
        base_lookup_obs.completed_units(WorkUnit::Keys)
    );
    assert!(
        obs.intervals_including_exit(WorkUnit::Keys)
            .iter()
            .all(|&u| u <= WorkUnit::Keys.limit())
    );
    assert_eq!(lookup_work.held_bytes(), 0);
}

/// Verifies that corrupted `key_directory` offset-table slots are rejected via
/// per-offset-page CRC32C before slicing directory pages, and that CRC
/// hashing across large `row_ids` coordinate slices (`> 64 KiB`) checks
/// cancellation in bounded intervals.
///
/// # Panics
///
/// Panics if offset corruption succeeds silently, chunked CRC cancellation fails
/// to stop early, or any memory reservation remains held.
#[test]
fn corrupt_directory_offset_table_and_bounded_crc_cancellation() {
    let key_count = 1_024usize;
    let (batch, binding) = build_trace_key_batch(key_count);
    let mut bad_offset = encode_owned_for_regression(&batch, &binding, false);
    // Flip high bit in page_ends[8] (out-of-bounds offset), caught by offset-table CRC before slicing.
    bad_offset.key_directory[20 + 8 * 4 + 3] ^= 0x80;

    let mut err_work = IdentityWork::observed(4 << 20);
    let reopened_bad = ReopenedIdentity::open(bad_offset.as_detached(), &binding, &mut err_work)
        .expect("O(1) open");
    assert!(matches!(
        reopened_bad.lookup(&trace_key_for_u64(2), None, &mut err_work),
        Err(IdentityError::Corrupt { .. })
    ));
    assert_eq!(err_work.held_bytes(), 0);

    // 20_000 rows sharing one key => 80_000 bytes (> 64 KiB) row_ids coordinate slice.
    let dup_rows = 20_000usize;
    let dup_key = trace_key_for_u64(77);
    let vals: Vec<&[u8]> = vec![dup_key.as_slice(); dup_rows];
    let arr = FixedSizeBinaryArray::try_from_iter(vals.into_iter()).expect("fixed binary");
    let dup_batch =
        RecordBatch::try_from_iter([("trace_id", Arc::new(arr) as ArrayRef)]).expect("batch");
    let owned_big = encode_owned_for_regression(&dup_batch, &binding, false);

    let mut cancel_work = IdentityWork::observed(8 << 20);
    let reopened_big =
        ReopenedIdentity::open(owned_big.as_detached(), &binding, &mut cancel_work).expect("open");
    cancel_work.cancel_at_poll_for_test(2);
    let res = reopened_big.lookup(&dup_key, None, &mut cancel_work);
    assert!(matches!(res, Err(IdentityError::Cancelled { .. })));
    assert_eq!(cancel_work.held_bytes(), 0);

    // Repeated short CRC hashes (1 KiB each) must accumulate toward the 64 KiB
    // cancellation boundary instead of resetting per invocation.
    let mut short_work = IdentityWork::observed(4 << 20);
    let chunk = vec![0x5A_u8; 1_024];
    short_work.cancel_at_poll_for_test(1);
    let mut cancelled_at = None;
    for iter in 0..80 {
        if let Err(err) = short_work.hash_crc32c_chunked(0, &chunk) {
            assert!(matches!(err, IdentityError::Cancelled { .. }));
            cancelled_at = Some(iter);
            break;
        }
    }
    assert_eq!(
        cancelled_at,
        Some(64),
        "64 x 1 KiB short hashes hit the 64 KiB CRC check boundary on call 64"
    );
    assert_eq!(short_work.held_bytes(), 0);
}

/// Verifies that each variable-length directory CRC and UTF-8 helper
/// (`compute_dir_page_crc`, `DirPageView::key_at`, `KeyShape::validate_bytes_metered`)
/// cancels via `IdentityWork` when processing inputs past the cancellation threshold
/// while staying uncanceled on small inputs, alongside public caller paths
/// (`EncodedIdentity::encode`, `exact_lookup_many`, and `ReopenedIdentity::lookup`).
///
/// # Panics
///
/// Panics if any helper misses cancellation on a 70 KiB input, cancels on a small
/// input, or fails uncanceled >64 KiB lookup.
#[test]
fn directory_crc_and_utf8_key_validation_cancel_across_64kib_boundary() {
    let huge_key = "k".repeat(70_000);
    let binding = span_conversation_id_binding(None).expect("binding");
    let arr = StringArray::from(vec![huge_key.as_str(), "small_other"]);
    let batch = RecordBatch::try_from_iter([(binding.column_name(), Arc::new(arr) as ArrayRef)])
        .expect("batch");

    let mut encode_cancel = IdentityWork::observed(8 << 20);
    encode_cancel.cancel_at_poll_for_test(1);
    let encode_err = EncodedIdentity::encode(
        &batch,
        &binding,
        IdentityBuildOptions::default(),
        &mut encode_cancel,
    )
    .expect_err("encode >64 KiB key must cancel on poll 1");
    assert!(matches!(encode_err, IdentityError::Cancelled { .. }));
    assert_eq!(encode_cancel.held_bytes(), 0);

    let mut ok_work = IdentityWork::observed(8 << 20);
    let owned = EncodedIdentity::encode(
        &batch,
        &binding,
        IdentityBuildOptions::default(),
        &mut ok_work,
    )
    .expect("encode ok");

    // 1. Isolate `compute_dir_page_crc` right at its call boundary.
    let page_body = vec![b'k'; 70_000];
    let mut crc_cancel = IdentityWork::observed(8 << 20);
    crc_cancel.cancel_at_poll_for_test(1);
    let crc_err = compute_dir_page_crc(0, 1, &page_body, &mut crc_cancel)
        .expect_err("compute_dir_page_crc >64 KiB must cancel at poll 1");
    assert!(matches!(crc_err, IdentityError::Cancelled { .. }));
    assert_eq!(crc_cancel.observations().expect("obs").polls, 1);

    let mut crc_ok = IdentityWork::observed(8 << 20);
    let _crc = compute_dir_page_crc(0, 1, &page_body, &mut crc_ok).expect("crc ok");
    assert!(crc_ok.observations().expect("obs").polls >= 1);

    let mut crc_small = IdentityWork::observed(8 << 20);
    crc_small.cancel_at_poll_for_test(1);
    let _small_crc = compute_dir_page_crc(0, 1, b"k", &mut crc_small).expect("small crc ok");

    // 2. Isolate `DirPageView::key_at` right at its call boundary after opening the page.
    let detached = owned.as_detached();
    let mut open_work = IdentityWork::observed(8 << 20);
    let dir_page = open_dir_page(
        detached.key_directory,
        binding.key_shape(),
        2,
        1,
        0,
        &mut open_work,
    )
    .expect("open dir page");
    let mut key_cancel = IdentityWork::observed(8 << 20);
    key_cancel.cancel_at_poll_for_test(1);
    let key_err = dir_page
        .key_at(0, &mut key_cancel)
        .expect_err("DirPageView::key_at >64 KiB UTF-8 must cancel at poll 1");
    assert!(matches!(key_err, IdentityError::Cancelled { .. }));
    assert_eq!(key_cancel.observations().expect("obs").polls, 1);

    let mut key_ok = IdentityWork::observed(8 << 20);
    assert_eq!(
        dir_page.key_at(0, &mut key_ok).expect("key_at ok"),
        huge_key.as_bytes()
    );
    assert!(key_ok.observations().expect("obs").polls >= 1);

    // 3. Isolate `KeyShape::validate_bytes_metered` right at its call boundary AND via public callers.
    let mut shape_helper_cancel = IdentityWork::observed(8 << 20);
    shape_helper_cancel.cancel_at_poll_for_test(1);
    let shape_helper_err = binding
        .key_shape()
        .validate_bytes_metered(huge_key.as_bytes(), &mut shape_helper_cancel)
        .expect_err("validate_bytes_metered >64 KiB UTF-8 must cancel at poll 1");
    assert!(matches!(shape_helper_err, IdentityError::Cancelled { .. }));
    assert_eq!(shape_helper_cancel.observations().expect("obs").polls, 1);

    let mut shape_helper_ok = IdentityWork::observed(8 << 20);
    assert_eq!(
        binding
            .key_shape()
            .validate_bytes_metered(huge_key.as_bytes(), &mut shape_helper_ok)
            .expect("validate_bytes_metered ok"),
        huge_key.as_bytes()
    );
    assert!(shape_helper_ok.observations().expect("obs").polls >= 1);

    let small_arr = StringArray::from(vec!["small_only"]);
    let small_batch =
        RecordBatch::try_from_iter([(binding.column_name(), Arc::new(small_arr) as ArrayRef)])
            .expect("small batch");
    let mut shape_cancel = IdentityWork::observed(8 << 20);
    shape_cancel.cancel_at_poll_for_test(2);
    let shape_err = exact_lookup_many(
        &small_batch,
        &binding,
        &[huge_key.as_bytes()],
        None,
        &mut shape_cancel,
    )
    .expect_err("caller UTF-8 key validation >64 KiB must cancel in exact_lookup_many");
    assert!(matches!(shape_err, IdentityError::Cancelled { .. }));
    assert_eq!(shape_cancel.held_bytes(), 0);

    let mut lookup_cancel = IdentityWork::observed(8 << 20);
    let reopened_cancel =
        ReopenedIdentity::open(detached, &binding, &mut lookup_cancel).expect("open cancel");
    lookup_cancel.cancel_at_poll_for_test(1);
    let lookup_err = reopened_cancel
        .lookup(huge_key.as_bytes(), None, &mut lookup_cancel)
        .expect_err("caller lookup of 70 KiB UTF-8 key must cancel");
    assert!(matches!(lookup_err, IdentityError::Cancelled { .. }));
    assert_eq!(lookup_cancel.held_bytes(), 0);

    let mut lookup_work = IdentityWork::observed(8 << 20);
    let reopened = ReopenedIdentity::open(detached, &binding, &mut lookup_work).expect("open");
    let found = reopened
        .lookup(huge_key.as_bytes(), None, &mut lookup_work)
        .expect("lookup 70 KiB UTF-8 key succeeds");
    assert_eq!(&*found, &[0]);
    drop(found);
    drop(owned);
    assert_eq!(ok_work.held_bytes(), 0);
    assert_eq!(lookup_work.held_bytes(), 0);
}
