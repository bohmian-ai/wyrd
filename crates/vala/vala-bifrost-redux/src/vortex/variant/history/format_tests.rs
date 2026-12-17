use arrow::array::Array;
use arrow::record_batch::RecordBatch;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value::Value};
use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

use super::{RegionSection, ReopenedRegion, SealOutcome, seal_region, u32_at};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::tables::fields::PARQUET_FIELD_ID;
use crate::tables::traces::{default_span_history_binding, span_history_binding};
use crate::vortex::variant::history::encode::encode_regions;
use crate::vortex::variant::history::{
    EncodedHistory, HistoryBinding, HistoryError, HistoryRegion, HistoryWork, LogicalField,
    ReopenedHistory,
};

/// Build a trace batch whose `gen_ai.input.messages` rows encode the given message slices.
///
/// # Panics
///
/// Panics if OTLP span projection fails or rejects any fixture span.
fn project_histories(messages: &[&[&str]]) -> RecordBatch {
    let spans = messages
        .iter()
        .enumerate()
        .map(|(i, msgs)| {
            let json_msgs: Vec<_> = msgs
                .iter()
                .map(|text| json!({"role": "user", "parts": [{"type": "text", "content": text}]}))
                .collect();
            Span {
                trace_id: vec![1; 16],
                span_id: vec![u8::try_from(i + 1).expect("small fixture"); 8],
                name: "chat".to_owned(),
                kind: 3,
                start_time_unix_nano: 1_700_000_000_000_000_000,
                end_time_unix_nano: 1_700_000_000_000_000_500,
                attributes: vec![KeyValue {
                    key: "gen_ai.input.messages".to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue(
                            serde_json::Value::Array(json_msgs).to_string(),
                        )),
                    }),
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

/// Stamp `PARQUET:field_id` onto the `attributes` column of `batch`.
///
/// # Panics
///
/// Panics if `attributes` is missing or rebuilding the stamped `RecordBatch` fails.
fn stamp_attributes(batch: &RecordBatch, id: i32) -> RecordBatch {
    let schema = batch.schema();
    let fields: Vec<_> = schema
        .fields()
        .iter()
        .map(|field| {
            if field.name() == "attributes" {
                let mut meta = field.metadata().clone();
                meta.insert(PARQUET_FIELD_ID.to_owned(), id.to_string());
                field.as_ref().clone().with_metadata(meta)
            } else {
                field.as_ref().clone()
            }
        })
        .collect();
    RecordBatch::try_new(
        std::sync::Arc::new(arrow::datatypes::Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )),
        batch.columns().to_vec(),
    )
    .expect("stamped batch")
}

/// Helper to seal `batch` into standalone `WYHR` bytes for unit tests.
///
/// # Panics
///
/// Panics if encoding fails or does not produce exactly one sealed region.
fn seal_single_region(batch: &RecordBatch, binding: &HistoryBinding) -> Vec<u8> {
    let mut work = HistoryWork::observed(16 << 20);
    let encoded = encode_regions(
        batch,
        binding,
        &mut work,
        |builder, binding, field_id, work, regions, dir, parts| match seal_region(
            builder, binding, field_id, work, parts,
        )? {
            SealOutcome::Sealed(sealed) => Ok(regions.push(dir, sealed).is_ok()),
            SealOutcome::Refused => Ok(false),
        },
    )
    .expect("encode");
    assert_eq!(encoded.regions.len(), 1);
    encoded.regions[0].as_bytes().to_vec()
}

/// Sealing drops scratch/lookups immediately, avoids duplicating unescaped text in
/// `text_payloads`, and reopens independently with exact payload ranges and parent links.
///
/// # Panics
///
/// Panics if encoding, reopening, range inspection, or corruption assertions fail.
#[test]
fn sealed_region_layout_zero_text_duplication_and_single_region_reopen() {
    let batch = project_histories(&[
        &["alpha"],
        &["alpha", "beta\nline"],
        &["alpha", "beta\nline", "gamma"],
    ]);
    let binding = default_span_history_binding();
    let mut work = HistoryWork::observed(16 << 20);
    let encoded = encode_regions(
        &batch,
        &binding,
        &mut work,
        |builder, binding, field_id, work, regions, dir, parts| match seal_region(
            builder, binding, field_id, work, parts,
        )? {
            SealOutcome::Sealed(sealed) => Ok(regions.push(dir, sealed).is_ok()),
            SealOutcome::Refused => Ok(false),
        },
    )
    .expect("encode");

    assert_eq!(encoded.regions.len(), 1);
    assert!(!encoded.canonical);
    // Working memory returned to 0 immediately upon sealing.
    assert_eq!(work.held_bytes() - work.retained_bytes(), 0);
    assert!(work.retained_bytes() > 0);

    let region_bytes = encoded.regions[0].as_bytes().to_vec();
    drop(encoded);
    drop(batch);
    assert_eq!(work.held_bytes(), 0);

    let mut read_work = HistoryWork::observed(16 << 20);
    let reopened = ReopenedRegion::open(&region_bytes, &binding, &mut read_work).expect("reopen");
    assert_eq!(reopened.region_number(), 0);
    assert_eq!(reopened.row_count(), 3);
    assert_eq!(reopened.distinct_parts(), 3);

    // Unescaped parts ("alpha", "gamma") leave text_payloads empty except for "beta\nline".
    let text_payloads = reopened.section_range(RegionSection::TextPayloads);
    assert_eq!(
        &region_bytes[text_payloads], b"beta\nline",
        "only JSON-unescaped text is duplicated into text_payloads"
    );

    let ep2 = reopened
        .endpoint(2, LogicalField::Input)
        .expect("ep2")
        .expect("present");
    let ep1 = reopened
        .endpoint(1, LogicalField::Input)
        .expect("ep1")
        .expect("present");
    assert_eq!(reopened.parent(ep2).expect("parent of ep2"), Some(ep1));

    let p0 = reopened
        .node_part_target(ep1, 0)
        .expect("slot")
        .expect("part");
    let p0_range = reopened.part_payload_range(p0).expect("range");
    assert_eq!(
        &region_bytes[p0_range],
        reopened.part_payload(p0).expect("payload")
    );
    assert!(
        reopened
            .section_range(RegionSection::PartPayloads)
            .contains(&reopened.part_payload_range(p0).expect("r").start)
    );
    assert_eq!(reopened.part_text(p0).expect("text"), Some("beta\nline"));

    // Standalone single-region decode and occurrences without neighbors.
    let decoded = reopened.decode_committed(&mut read_work).expect("decode");
    assert_eq!(decoded.row_indices(), &[0, 1, 2]);
    assert_eq!(decoded.value().len(), 3);
    let occs: Vec<_> = reopened
        .occurrences(&mut read_work)
        .expect("occs")
        .map(|r| r.expect("occ").text.to_owned())
        .collect();
    assert_eq!(
        occs,
        vec![
            "alpha",
            "beta\nline",
            "alpha",
            "gamma",
            "beta\nline",
            "alpha"
        ]
    );

    // Wrong binding rejects with Input, corrupted parent or part range fails with Corrupt.
    let wrong_binding =
        span_history_binding(None, "resource_attributes", binding.fields().to_vec())
            .expect("wrong binding");
    assert!(matches!(
        ReopenedRegion::open(&region_bytes, &wrong_binding, &mut read_work),
        Err(HistoryError::Input { .. })
    ));

    let mut bad_parent = region_bytes.clone();
    let parent_range = reopened.node_parent_field_range(ep2).expect("parent field");
    bad_parent[parent_range].copy_from_slice(&ep2.index.to_le_bytes());
    let damaged_parent =
        ReopenedRegion::open(&bad_parent, &binding, &mut read_work).expect("header ok");
    assert!(matches!(
        damaged_parent.decode_committed(&mut read_work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert!(matches!(
        damaged_parent
            .occurrences(&mut read_work)
            .expect("start")
            .collect::<Result<Vec<_>, _>>(),
        Err(HistoryError::Corrupt { .. })
    ));

    let part_range = reopened.part_payload_field_range(p0).expect("part field");
    let mut bad_part = region_bytes;
    bad_part[part_range.start..part_range.start + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&bad_part, &binding, &mut read_work),
        Err(HistoryError::Corrupt { .. })
    ));
}

/// Standalone regions preserve stamped `PARQUET:field_id`, reject mismatched IDs, accept renames
/// with matching ID, and perform zero heap allocations during zero-grant binding validation.
///
/// # Panics
///
/// Panics if encoding, zero-allocation assertions, or error assertions fail.
#[test]
fn region_binding_identity_and_zero_alloc_reopen() {
    let unstamped = project_histories(&[&["one"], &["one", "two"]]);
    let stamped = stamp_attributes(&unstamped, 14);
    let default_binding = default_span_history_binding();

    // Unstamped zero-optional-grant default path preserves name-based behavior.
    let mut zero_grant = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let a1_region = HistoryRegion::encode(&unstamped, &mut zero_grant).expect("a1 encode");
    assert_eq!(a1_region.binding().containing_field_id(), None);
    drop(a1_region);
    assert_eq!(zero_grant.held_bytes(), 0);

    // Encoding a stamped batch retains PARQUET:field_id even when caller passed default binding.
    let region_bytes = seal_single_region(&stamped, &default_binding);

    let mut read_work = HistoryWork::observed(0);
    let (res, allocs) = count_thread_allocations(|| {
        ReopenedRegion::open(&region_bytes, &default_binding, &mut read_work)
    });
    assert_eq!(allocs, 0, "region binding check must not heap allocate");
    let reopened = res.expect("open with default binding");
    assert_eq!(reopened.containing_field_id(), Some(14));

    // Same column name with mismatched stamped ID is rejected.
    let wrong_id = span_history_binding(Some(99), "attributes", default_binding.fields().to_vec())
        .expect("wrong id");
    let (mismatch, mismatch_allocs) =
        count_thread_allocations(|| ReopenedRegion::open(&region_bytes, &wrong_id, &mut read_work));
    assert_eq!(mismatch_allocs, 0);
    assert!(matches!(mismatch, Err(HistoryError::Input { .. })));

    // Renamed column with matching stamped ID succeeds.
    let long_binding = HistoryBinding::new(
        Some(14),
        "renamed_attributes",
        default_binding.fields().to_vec(),
    )
    .expect("renamed");
    let (renamed_res, renamed_allocs) = count_thread_allocations(|| {
        ReopenedRegion::open(&region_bytes, &long_binding, &mut read_work)
    });
    assert_eq!(renamed_allocs, 0);
    assert!(renamed_res.is_ok());

    // Malformed binding bytes reject with Corrupt and zero allocations.
    let mut bad_binding = region_bytes;
    let binding_off = u32_at(&bad_binding, 16, 0, "binding off").expect("off") as usize;
    bad_binding[binding_off] = 9;
    let (malformed, malformed_allocs) = count_thread_allocations(|| {
        ReopenedRegion::open(&bad_binding, &default_binding, &mut read_work)
    });
    assert_eq!(malformed_allocs, 0);
    assert!(matches!(malformed, Err(HistoryError::Corrupt { .. })));
}

/// Redirecting one part's payload range to alias an equal-width neighbor, overlapping, omitting,
/// or out-of-bounds ranges, or aliasing escaped text all return `HistoryError::Corrupt` at open
/// and release any read charges.
///
/// # Panics
///
/// Panics if undamaged verification or corruption assertions fail.
#[test]
fn packed_part_aliasing_overlap_omission_and_oob_return_corrupt() {
    let batch = project_histories(&[&["AAAA\n"], &["AAAA\n", "BBBB\n"]]);
    let binding = default_span_history_binding();
    let region_bytes = seal_single_region(&batch, &binding);

    let mut writer = HistoryWork::observed(16 << 20);
    let archive_raw = EncodedHistory::encode(&batch, &binding, &mut writer)
        .expect("archive encode")
        .into_raw_bytes();

    let mut work = HistoryWork::observed(16 << 20);
    let reopened = ReopenedRegion::open(&region_bytes, &binding, &mut work).expect("open");
    assert_eq!(reopened.distinct_parts(), 2);
    let ep1 = reopened
        .endpoint(1, LogicalField::Input)
        .expect("ep1")
        .expect("present");
    let p_first = reopened
        .node_part_target(ep1, 0)
        .expect("slot 0")
        .expect("part");
    let first_field = reopened
        .part_payload_field_range(p_first)
        .expect("first part field");
    // Locate the other part in parts_table.
    let parts_dir = reopened.section_range(RegionSection::PartsTable);
    let other_part_idx = u32::from(first_field.start == parts_dir.start);
    let p_other = crate::vortex::variant::history::PartId {
        region: 0,
        index: other_part_idx,
    };
    let other_field = reopened
        .part_payload_field_range(p_other)
        .expect("other part field");

    // Undamaged AB reconstructs cleanly across both standalone region and archive.
    let occs: Vec<_> = reopened
        .occurrences(&mut work)
        .expect("occs")
        .map(|r| r.expect("occ").text.to_owned())
        .collect();
    assert_eq!(occs, vec!["AAAA\n", "BBBB\n", "AAAA\n"]);

    let archive_ok = ReopenedHistory::open(&archive_raw, &binding, &mut work).expect("archive ok");
    let archive_occs: Vec<_> = archive_ok
        .occurrences(&mut work)
        .expect("archive occs")
        .map(|r| r.expect("occ").text.to_owned())
        .collect();
    assert_eq!(archive_occs, vec!["AAAA\n", "BBBB\n", "AAAA\n"]);
    let archive_region_off = archive_ok.region_byte_range(0).expect("region 0").start;
    drop(archive_ok);

    // 1. Equal-width in-bounds aliasing: verify genuine equal widths and distinct offsets,
    // then overwrite ONLY the second part's offset to equal the first (leaving length intact).
    let (earlier_field, second_field) = if other_field.start > first_field.start {
        (&first_field, &other_field)
    } else {
        (&other_field, &first_field)
    };
    let earlier_off = u32_at(&region_bytes, earlier_field.start, 0, "earlier off").expect("off");
    let earlier_len =
        u32_at(&region_bytes, earlier_field.start + 4, 0, "earlier len").expect("len");
    let second_off = u32_at(&region_bytes, second_field.start, 0, "second off").expect("off");
    let second_len = u32_at(&region_bytes, second_field.start + 4, 0, "second len").expect("len");
    assert_eq!(
        earlier_len, second_len,
        "parts must have equal encoded payload width"
    );
    assert_ne!(earlier_off, second_off, "parts must have distinct offsets");

    let mut aliased = region_bytes.clone();
    aliased[second_field.start..second_field.start + 4].copy_from_slice(&earlier_off.to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&aliased, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    let mut aliased_archive = archive_raw;
    let arch_field_off = archive_region_off + second_field.start;
    aliased_archive[arch_field_off..arch_field_off + 4].copy_from_slice(&earlier_off.to_le_bytes());
    assert!(matches!(
        ReopenedHistory::open(&aliased_archive, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);

    // 2. Overlapping range: shift second part offset 1 byte backward into first part.
    let mut overlapped = region_bytes.clone();
    let second_off = u32::from_le_bytes(
        region_bytes[second_field.start..second_field.start + 4]
            .try_into()
            .expect("4 bytes"),
    );
    overlapped[second_field.start..second_field.start + 4]
        .copy_from_slice(&(second_off - 1).to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&overlapped, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));

    // 3. Omitted bytes: shorten second part length by 1 byte.
    let mut omitted = region_bytes.clone();
    let second_len = u32::from_le_bytes(
        region_bytes[second_field.start + 4..second_field.start + 8]
            .try_into()
            .expect("4 bytes"),
    );
    omitted[second_field.start + 4..second_field.start + 8]
        .copy_from_slice(&(second_len - 1).to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&omitted, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));

    // 4. Out-of-bounds range: extend second part length beyond part_payloads.
    let mut oob = region_bytes.clone();
    oob[second_field.start + 4..second_field.start + 8]
        .copy_from_slice(&(second_len + 8).to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&oob, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));

    // 5. Escaped text range tampered to escape or alias part_payloads fails Corrupt.
    let text_entry = reopened
        .part_text_entry_range(p_first, 0)
        .expect("text entry");
    let mut bad_escaped = region_bytes;
    bad_escaped[text_entry.start + 1..text_entry.start + 5]
        .copy_from_slice(&(u32::MAX / 2).to_le_bytes());
    assert!(matches!(
        ReopenedRegion::open(&bad_escaped, &binding, &mut work),
        Err(HistoryError::Corrupt { .. })
    ));
    assert_eq!(work.held_bytes(), 0);
}

/// Escaped text reservations left in `HistoryWork` from a canonical walk are released on entry to
/// `ReopenedRegion::open` so subsequent opens succeed without holding stale bytes.
///
/// # Panics
///
/// Panics if fixture construction, occurrence iteration, or reopen fails.
#[test]
fn region_open_releases_stale_escapes() {
    let batch = project_histories(&[&["escaped\\nline"], &["escaped\\nline", "more\\ttext"]]);
    let binding = default_span_history_binding();
    let region_bytes = seal_single_region(&batch, &binding);

    let mut work = HistoryWork::observed_with(16 << 20, 16 << 20, CancellationToken::new());
    let mut zero_work = HistoryWork::observed_with(0, 16 << 20, CancellationToken::new());
    let canonical_only = HistoryRegion::encode(&batch, &mut zero_work).expect("canonical");
    let iter = canonical_only.occurrences(&mut work).expect("occs");
    let count = iter.count();
    assert_eq!(count, 3);
    assert!(
        work.held_bytes() > 0,
        "canonical escapes remain held until next exclusive work use"
    );

    let reopened = ReopenedRegion::open(&region_bytes, &binding, &mut work).expect("reopen");
    assert_eq!(
        work.held_bytes(),
        0,
        "open must release stale escape charge"
    );
    assert_eq!(reopened.row_count(), 2);
}
