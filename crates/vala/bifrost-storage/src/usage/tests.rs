//! Meter version 1 unit tests: logical widths, recursion, encodings, Variant
//! canonical JSON, inclusion, and summary combination.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Decimal128Array, DictionaryArray, FixedSizeBinaryArray,
    Float64Array, Int32Array, Int64Array, Int64Builder, LargeStringArray, ListArray, MapBuilder,
    NullArray, RecordBatch, RunArray, StringArray, StringBuilder, StringViewArray, StructArray,
    TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Int32Type, Schema, TimeUnit};
use wyrd_spec::DataTenantId;
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};
use wyrd_spec::vala::{RUN_ID, WYRD_INGESTED_AT};

use super::*;
use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;

/// 2025-11-25T10:00:00Z, an hour boundary, in microseconds.
const TEN: i64 = 1_764_064_800_000_000;

/// One ordinary tenant every test meters for, never the system owner.
fn tenant() -> DataTenantId {
    /// Minted once per test binary.
    static TENANT: std::sync::LazyLock<DataTenantId> =
        std::sync::LazyLock::new(DataTenantId::new_v7);
    *TENANT
}

/// A custom dataset table, metered as [`UsageSource::CustomData`].
fn dataset() -> TableRef {
    TableRef::new(BifrostNamespace::Datasets, "events")
}

/// One batch of `columns` plus the managed ingestion time `ingested`.
///
/// # Panics
/// Panics when the fixture batch cannot be built: a column's array length
/// differs from `ingested`'s or from another column's, or an array's type
/// differs from its field's.
fn batch(columns: Vec<(Field, ArrayRef)>, ingested: &[i64]) -> RecordBatch {
    let (mut fields, mut arrays): (Vec<Field>, Vec<ArrayRef>) = columns.into_iter().unzip();
    fields.push(Field::new(
        WYRD_INGESTED_AT,
        DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
        false,
    ));
    arrays.push(Arc::new(
        TimestampMicrosecondArray::from(ingested.to_vec()).with_timezone("+00:00"),
    ));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("fixture batch")
}

/// The single entry's bytes of a one-hour dataset meter.
///
/// # Panics
/// Panics when the fixture batch cannot be built, the meter refuses the
/// column or does not meter the dataset, or the summary holds other than one
/// hour-and-source entry.
fn bytes_of(field: Field, array: ArrayRef) -> u64 {
    let rows = array.len();
    let summary = meter_rows(
        tenant(),
        &dataset(),
        &[batch(vec![(field, array)], &vec![TEN; rows])],
    )
    .expect("metered")
    .expect("datasets are metered");
    assert_eq!(summary.entries.len(), 1, "one hour and source");
    summary.entries[0].bytes
}

/// Scalars count declared widths and content lengths; nulls count zero; units
/// are exact integer bytes.
#[test]
fn scalars_count_declared_widths_and_content_lengths() {
    assert_eq!(
        bytes_of(
            Field::new("b", DataType::Boolean, true),
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)]))
        ),
        2
    );
    assert_eq!(
        bytes_of(
            Field::new("i", DataType::Int64, true),
            Arc::new(Int64Array::from(vec![Some(1), None, Some(3)]))
        ),
        16
    );
    assert_eq!(
        bytes_of(
            Field::new("i", DataType::Int32, false),
            Arc::new(Int32Array::from(vec![1, 2]))
        ),
        8
    );
    assert_eq!(
        bytes_of(
            Field::new("f", DataType::Float64, false),
            Arc::new(Float64Array::from(vec![1.5]))
        ),
        8
    );
    assert_eq!(
        bytes_of(
            Field::new("d", DataType::Decimal128(10, 2), true),
            Arc::new(
                Decimal128Array::from(vec![Some(1), None])
                    .with_precision_and_scale(10, 2)
                    .expect("decimal")
            )
        ),
        16
    );
    // "héllo" is six UTF-8 bytes; the empty string counts zero but is not null.
    assert_eq!(
        bytes_of(
            Field::new("s", DataType::Utf8, true),
            Arc::new(StringArray::from(vec![Some("héllo"), Some(""), None]))
        ),
        6
    );
    assert_eq!(
        bytes_of(
            Field::new("bin", DataType::Binary, true),
            Arc::new(BinaryArray::from(vec![Some(&b"\x00\x01\x02"[..]), None]))
        ),
        3
    );
    assert_eq!(
        bytes_of(
            Field::new("id", DataType::FixedSizeBinary(16), true),
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    vec![Some([0_u8; 16]), None].into_iter(),
                    16
                )
                .expect("fixed")
            )
        ),
        16
    );
    assert_eq!(
        bytes_of(
            Field::new("n", DataType::Null, true),
            Arc::new(NullArray::new(4))
        ),
        0
    );
}

/// Timestamps and row counts are metered alongside logical bytes under the
/// current meter version.
#[test]
fn timestamps_and_rows_meter_with_version() {
    let summary = meter_rows(
        tenant(),
        &dataset(),
        &[batch(
            vec![(
                Field::new(
                    "ts",
                    DataType::Timestamp(TimeUnit::Microsecond, None),
                    false,
                ),
                Arc::new(TimestampMicrosecondArray::from(vec![1, 2, 3])) as ArrayRef,
            )],
            &[TEN, TEN, TEN],
        )],
    )
    .expect("metered")
    .expect("metered table");
    assert_eq!(summary.meter_version, USAGE_METER_VERSION);
    assert_eq!(
        summary.entries,
        vec![UsageEntry {
            accepted_at_micros: TEN,
            source: UsageSource::CustomData,
            bytes: 24,
            rows: 3,
            objects: 0,
        }]
    );
}

/// Equivalent transport representations — string spellings, views,
/// dictionaries, run-end encoding, and slices — count the same expanded bytes.
#[test]
fn encodings_and_slices_count_their_expanded_logical_values() {
    let values = vec![
        Some("alpha"),
        None,
        Some("alpha"),
        Some("be"),
        Some("alpha"),
    ];
    let plain = bytes_of(
        Field::new("s", DataType::Utf8, true),
        Arc::new(StringArray::from(values.clone())),
    );
    assert_eq!(plain, 17);
    assert_eq!(
        bytes_of(
            Field::new("s", DataType::LargeUtf8, true),
            Arc::new(LargeStringArray::from(values.clone()))
        ),
        plain
    );
    assert_eq!(
        bytes_of(
            Field::new("s", DataType::Utf8View, true),
            Arc::new(StringViewArray::from(values.clone()))
        ),
        plain
    );
    let dictionary: DictionaryArray<Int32Type> = values.iter().copied().collect();
    assert_eq!(
        bytes_of(
            Field::new(
                "s",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true
            ),
            Arc::new(dictionary)
        ),
        plain,
        "a dictionary counts each row's value, not its shared dictionary"
    );
    // Runs expand to [alpha, alpha, null, be, be] = 5 + 5 + 2 + 2.
    let runs = RunArray::<Int32Type>::try_new(
        &Int32Array::from(vec![2, 3, 5]),
        &StringArray::from(vec![Some("alpha"), None, Some("be")]),
    )
    .expect("runs");
    let runs: ArrayRef = Arc::new(runs);
    assert_eq!(
        bytes_of(
            Field::new("s", runs.data_type().clone(), true),
            Arc::clone(&runs)
        ),
        14
    );
    assert_eq!(
        bytes_of(
            Field::new("s", runs.data_type().clone(), true),
            runs.slice(1, 3)
        ),
        7,
        "a sliced run array counts its visible logical rows"
    );
    let sliced: ArrayRef = Arc::new(StringArray::from(values).slice(2, 3));
    assert_eq!(
        bytes_of(Field::new("s", DataType::Utf8, true), sliced),
        12,
        "a slice counts only its visible rows"
    );
}

/// Lists, structs, and maps recurse over visible values and keys; a null
/// container hides its children.
#[test]
fn containers_recurse_over_visible_values_and_keys() {
    let item = Arc::new(Field::new("item", DataType::Int64, true));
    let list = ListArray::from_iter_primitive::<arrow::datatypes::Int64Type, _, _>(vec![
        Some(vec![Some(1), None, Some(3)]),
        None,
        Some(vec![]),
    ]);
    assert_eq!(
        bytes_of(
            Field::new("l", DataType::List(item), true),
            Arc::new(list.clone())
        ),
        16
    );
    let sliced: ArrayRef = Arc::new(list.slice(1, 2));
    assert_eq!(
        bytes_of(Field::new("l", sliced.data_type().clone(), true), sliced),
        0,
        "a sliced list counts only the elements its visible rows reach"
    );
    let fields = vec![
        Arc::new(Field::new("a", DataType::Utf8, true)),
        Arc::new(Field::new("b", DataType::Int32, true)),
    ];
    let structs = StructArray::try_new(
        fields.clone().into(),
        vec![
            Arc::new(StringArray::from(vec![Some("xyz"), Some("hidden")])) as ArrayRef,
            Arc::new(Int32Array::from(vec![Some(1), Some(2)])),
        ],
        Some(vec![true, false].into()),
    )
    .expect("struct");
    assert_eq!(
        bytes_of(
            Field::new("s", DataType::Struct(fields.into()), true),
            Arc::new(structs)
        ),
        7,
        "a null struct row hides its children"
    );
    let mut map = MapBuilder::new(None, StringBuilder::new(), Int64Builder::new());
    map.keys().append_value("ab");
    map.values().append_value(1);
    map.keys().append_value("c");
    map.values().append_null();
    map.append(true).expect("entry");
    map.append(false).expect("null map");
    let map = map.finish();
    assert_eq!(
        bytes_of(
            Field::new("m", map.data_type().clone(), true),
            Arc::new(map)
        ),
        11,
        "keys count their length and values their width"
    );
}

/// A Variant counts its compact canonical JSON, sorted keys and array order
/// preserved, independent of how its object was spelled.
#[test]
fn variants_count_compact_canonical_json() {
    let variant = |json: Vec<Option<&str>>| -> ArrayRef {
        let text: ArrayRef = Arc::new(StringArray::from(json));
        let variant: ArrayRef = parquet_variant_compute::json_to_variant(&text)
            .expect("JSON encodes")
            .into();
        arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage casts to the stored shape")
    };
    let field = || wyrd_types::variant::variant_field("v", true);
    let spaced = variant(vec![Some(r#"{ "b" : [1, 2],  "a" : "x" }"#), None]);
    let compact = variant(vec![Some(r#"{"a":"x","b":[1,2]}"#), None]);
    // {"a":"x","b":[1,2]} is 19 bytes; the null row counts zero.
    assert_eq!(bytes_of(field(), spaced), 19);
    assert_eq!(bytes_of(field(), compact), 19);
}

/// A shredded Variant, as audit details stage, counts the compact canonical
/// JSON it reconstructs, exactly as its unshredded value does.
///
/// # Panics
/// Panics when the JSON fixture cannot be encoded as a Variant, the shredding
/// layout cannot be built, the Variant cannot be shredded, metering fails as
/// in [`bytes_of`], or the metered bytes are not the reconstructed 30.
#[test]
fn shredded_variants_count_as_their_reconstructed_json() {
    use parquet_variant_compute::{ShreddedSchemaBuilder, VariantType, shred_variant};
    let text: ArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"a":"x","b":[1,2]}"#),
        Some(r#"{"b":[1,2]}"#),
        None,
    ]));
    let variant = parquet_variant_compute::json_to_variant(&text).expect("JSON encodes");
    let layout = ShreddedSchemaBuilder::new()
        .with_path("a", &DataType::Utf8)
        .expect("layout")
        .build();
    let shredded: ArrayRef = shred_variant(&variant, &layout).expect("shred").into();
    let field =
        Field::new("detail", shredded.data_type().clone(), true).with_extension_type(VariantType);
    // {"a":"x","b":[1,2]} is 19 bytes, {"b":[1,2]} 11; the null row zero.
    assert_eq!(bytes_of(field, shredded), 30);
}

/// Managed bookkeeping columns count zero; generated evidence is tenant
/// intake; the usage table and the system owner are never metered; sources
/// derive only from table identity and stay within the closed set.
#[test]
fn inclusion_excludes_bookkeeping_and_keeps_sources_closed() {
    let rows = batch(
        vec![
            (
                Field::new("s", DataType::Utf8, false),
                Arc::new(StringArray::from(vec!["abc"])) as ArrayRef,
            ),
            (
                Field::new(RUN_ID, DataType::Utf8, true),
                Arc::new(StringArray::from(vec!["run-identity-not-counted"])),
            ),
        ],
        &[TEN],
    );
    let metered = |table: TableRef| {
        meter_rows(tenant(), &table, std::slice::from_ref(&rows)).expect("metered")
    };
    let evidence = metered(TableRef::new(BifrostNamespace::Verification, "evidence"))
        .expect("generated evidence is tenant intake");
    assert_eq!(evidence.entries[0].source, UsageSource::Verification);
    assert_eq!(evidence.entries[0].bytes, 3, "managed run_id counts zero");
    for table in [
        "usage_hourly",
        "storage_hourly",
        "audit_log",
        "query_profiles",
        "destination_tests",
    ] {
        assert_eq!(
            metered(TableRef::new(BifrostNamespace::Audit, table)),
            None,
            "{table} is Wyrd's own record, not tenant ingress"
        );
    }
    assert_eq!(
        meter_rows(
            DataTenantId::SYSTEM_OWNER,
            &TableRef::new(BifrostNamespace::Audit, "audit_log"),
            std::slice::from_ref(&rows)
        )
        .expect("decided"),
        None,
        "platform bookkeeping is not tenant ingress"
    );
    let cases = [
        (BifrostNamespace::Traces, UsageSource::Traces),
        (BifrostNamespace::Logs, UsageSource::Logs),
        (BifrostNamespace::Metrics, UsageSource::Metrics),
        (BifrostNamespace::Drift, UsageSource::Verification),
        (BifrostNamespace::Gateway, UsageSource::Gateway),
        (BifrostNamespace::Datasets, UsageSource::CustomData),
        (BifrostNamespace::Storage, UsageSource::OtherManaged),
        (BifrostNamespace::Rum, UsageSource::OtherManaged),
    ];
    for (namespace, source) in cases {
        assert_eq!(
            usage_source(tenant(), &TableRef::new(namespace, "any_table")),
            Some(source)
        );
    }
}

/// Every namespace but Wyrd's own `bifrost.system` meters under a closed
/// source: a new namespace must name its category in `usage_source`'s
/// exhaustive match, so none is silently dropped.
#[test]
fn every_namespace_meters_under_a_closed_source() {
    for namespace in BifrostNamespace::ALL {
        let source = usage_source(tenant(), &TableRef::new(namespace, "any_table"));
        assert_eq!(
            source.is_some_and(|source| UsageSource::ALL.contains(&source)),
            namespace != BifrostNamespace::Audit,
            "{namespace:?} must meter under a closed source"
        );
    }
}

/// Rows keep the instant each was accepted at, never their event time or a
/// rounded hour, so a price change inside an hour separates them; rows of one
/// submission share one entry.
#[test]
fn a_generation_splits_by_acceptance_instant() {
    let minute = 60_000_000;
    let summary = meter_rows(
        tenant(),
        &dataset(),
        &[batch(
            vec![(
                Field::new("s", DataType::Utf8, false),
                Arc::new(StringArray::from(vec!["a", "bb", "ccc"])) as ArrayRef,
            )],
            &[TEN + 10 * minute, TEN + 10 * minute, TEN + 50 * minute],
        )],
    )
    .expect("metered")
    .expect("metered table");
    let accepted: Vec<(i64, u64)> = summary
        .entries
        .iter()
        .map(|entry| (entry.accepted_at_micros, entry.bytes))
        .collect();
    assert_eq!(
        accepted,
        vec![(TEN + 10 * minute, 3), (TEN + 50 * minute, 3)]
    );
}

/// The object inventory is storage bookkeeping, never ingress: neither its
/// metadata nor the content length of a completed intake row is metered, so
/// standalone uploads add no Bifrost ingress.
#[test]
fn object_inventory_rows_add_no_ingress() {
    let rows = batch(
        vec![
            (
                Field::new("size_bytes", DataType::Int64, false),
                Arc::new(Int64Array::from(vec![1_000_000, 1_000_000, 0])) as ArrayRef,
            ),
            (
                Field::new("state", DataType::Utf8, false),
                Arc::new(StringArray::from(vec!["completed", "completed", "deleted"])),
            ),
            (
                Field::new(crate::tables::storage::INTAKE_ID, DataType::Utf8, true),
                Arc::new(StringArray::from(vec![Some("upload-1"), None, None])),
            ),
        ],
        &[TEN, TEN, TEN],
    );
    let objects = TableRef::new(BifrostNamespace::Storage, "objects");
    assert_eq!(
        usage_source(tenant(), &objects),
        None,
        "the inventory is not an ingress source"
    );
    assert_eq!(
        meter_rows(tenant(), &objects, &[rows]).expect("decided"),
        None,
        "inventory rows meter nothing"
    );
}

/// Combining adds matching keys and refuses mixed meter versions.
#[test]
fn summaries_combine_by_key_and_never_mix_versions() {
    let entry = |accepted_at, source, bytes| UsageEntry {
        accepted_at_micros: accepted_at,
        source,
        bytes,
        rows: 1,
        objects: 0,
    };
    let left = UsageSummary {
        meter_version: 1,
        entries: vec![entry(TEN, UsageSource::Logs, 5)],
    };
    let right = UsageSummary {
        meter_version: 1,
        entries: vec![
            entry(TEN, UsageSource::Logs, 7),
            entry(TEN, UsageSource::Traces, 1),
            entry(TEN + 1, UsageSource::Logs, 5),
        ],
    };
    let combined = UsageSummary::combine([&left, &right]).expect("same version");
    assert_eq!(
        combined.entries,
        vec![
            entry(TEN, UsageSource::Traces, 1),
            UsageEntry {
                rows: 2,
                ..entry(TEN, UsageSource::Logs, 12)
            },
            entry(TEN + 1, UsageSource::Logs, 5),
        ],
        "only one instant's entries add up, sorted by instant, then source"
    );
    let other = UsageSummary {
        meter_version: 2,
        entries: Vec::new(),
    };
    assert!(UsageSummary::combine([&left, &other]).is_err());
}

/// A type the meter has no rule for is refused, never approximated.
#[test]
fn an_unsupported_type_is_refused() {
    let union = arrow::array::UnionArray::try_new(
        vec![(0_i8, Arc::new(Field::new("a", DataType::Int32, false)))]
            .into_iter()
            .collect(),
        vec![0_i8].into(),
        None,
        vec![Arc::new(Int32Array::from(vec![1])) as ArrayRef],
    )
    .expect("union");
    let refused = meter_rows(
        tenant(),
        &dataset(),
        &[batch(
            vec![(
                Field::new("u", union.data_type().clone(), false),
                Arc::new(union) as ArrayRef,
            )],
            &[TEN],
        )],
    )
    .expect_err("unsupported");
    assert!(matches!(refused, UsageMeterError::UnsupportedType { .. }));
}

/// O(columns) ingress byte estimation matches authored fixed/variable widths,
/// skips managed columns and excluded tables, and measures Variant buffers
/// without per-row JSON reconstruction.
#[test]
fn estimate_ingress_bytes_matches_authored_columns_and_skips_managed_and_excluded() {
    let rb = batch(
        vec![
            (
                Field::new("value", DataType::Int64, false),
                Arc::new(Int64Array::from(vec![1_i64, 2, 3])) as ArrayRef,
            ),
            (
                Field::new("label", DataType::Utf8, false),
                Arc::new(StringArray::from(vec!["a", "bb", "ccc"])) as ArrayRef,
            ),
        ],
        &[TEN, TEN, TEN],
    );
    // Authored bytes = 3 * 8 + (1 + 2 + 3) = 30; managed `wyrd_ingested_at` counts 0.
    assert_eq!(
        estimate_ingress_bytes(tenant(), &dataset(), std::slice::from_ref(&rb)),
        30
    );
    // Excluded system/storage tables return 0.
    let objects = TableRef::new(BifrostNamespace::Storage, "objects");
    assert_eq!(estimate_ingress_bytes(tenant(), &objects, &[rb]), 0);
}

/// Reconciling a live generation's persistence-lane canonical `meter_rows`
/// against the append-time O(columns) estimate converges both ordinary and
/// Variant batches to the exact canonical byte count.
#[test]
fn reconcile_live_generation_ingress_converges_variant_and_ordinary_to_canonical() {
    use std::sync::atomic::{AtomicI64, Ordering};

    struct RecordingObserver(AtomicI64);
    impl IngressBudgetObserver for RecordingObserver {
        fn record(&self, _tenant: DataTenantId, _receipt_micros: i64, bytes: u64) {
            self.0.fetch_add(bytes.cast_signed(), Ordering::AcqRel);
        }
        fn reconcile(&self, _tenant: DataTenantId, _receipt_micros: i64, delta: i64) {
            self.0.fetch_add(delta, Ordering::AcqRel);
        }
    }

    let text: ArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{ "b" : [1, 2],  "a" : "x" }"#),
        None,
    ]));
    let raw_variant: ArrayRef = parquet_variant_compute::json_to_variant(&text)
        .expect("JSON encodes")
        .into();
    let variant = arrow::compute::cast(&raw_variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts");
    let rb = batch(
        vec![
            (
                Field::new("value", DataType::Int64, false),
                Arc::new(Int64Array::from(vec![10_i64, 20])) as ArrayRef,
            ),
            (wyrd_types::variant::variant_field("detail", true), variant),
        ],
        &[TEN, TEN],
    );

    let observer = RecordingObserver(AtomicI64::new(0));
    let estimated = estimate_ingress_bytes(tenant(), &dataset(), std::slice::from_ref(&rb));
    observer.record(tenant(), TEN, estimated);
    let summary = meter_rows(tenant(), &dataset(), std::slice::from_ref(&rb))
        .expect("meter_rows succeeds")
        .expect("metered dataset");
    let canonical: u64 = summary.entries.iter().map(|e| e.bytes).sum();
    // 2 * 8 (Int64) + 19 (`{"a":"x","b":[1,2]}`) = 35 canonical bytes.
    assert_eq!(canonical, 35);

    reconcile_live_generation_ingress(
        &observer,
        tenant(),
        &dataset(),
        std::slice::from_ref(&rb),
        &summary,
    );
    assert_eq!(
        observer.0.load(Ordering::Acquire),
        canonical.cast_signed(),
        "estimate + persistence-lane delta must equal exact canonical meter_rows total"
    );
}

/// Multi-day generations reconcile each UTC day bucket independently even when
/// offsetting errors make the combined generation total equal its estimate.
#[test]
fn reconcile_live_generation_ingress_does_not_mask_offsetting_multi_day_deltas() {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct PerDayObserver(Mutex<BTreeMap<i64, i64>>);
    impl PerDayObserver {
        fn day(micros: i64) -> i64 {
            micros.div_euclid(86_400_000_000)
        }
    }
    impl IngressBudgetObserver for PerDayObserver {
        fn record(&self, _tenant: DataTenantId, receipt_micros: i64, bytes: u64) {
            *self
                .0
                .lock()
                .expect("lock")
                .entry(Self::day(receipt_micros))
                .or_default() += bytes.cast_signed();
        }
        fn reconcile(&self, _tenant: DataTenantId, receipt_micros: i64, delta: i64) {
            *self
                .0
                .lock()
                .expect("lock")
                .entry(Self::day(receipt_micros))
                .or_default() += delta;
        }
    }

    let make_variant_batch = |ts: i64, json: &str| {
        let text: ArrayRef = Arc::new(StringArray::from(vec![Some(json)]));
        let raw: ArrayRef = parquet_variant_compute::json_to_variant(&text)
            .expect("JSON encodes")
            .into();
        let variant = arrow::compute::cast(&raw, &wyrd_types::variant::variant_storage_type())
            .expect("Variant casts");
        batch(
            vec![(wyrd_types::variant::variant_field("detail", true), variant)],
            &[ts],
        )
    };
    let day1 = TEN;
    let day2 = TEN + 86_400_000_000;
    // Choose one batch where canonical JSON > binary value buffer and one where
    // canonical JSON < binary value buffer (or different signed deltas).
    let b1 = make_variant_batch(day1, r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6}"#);
    let b2 = make_variant_batch(day2, r#"{"k":"0123456789abcdef0123456789abcdef"}"#);
    let batches = [b1.clone(), b2.clone()];

    let est1 = estimate_ingress_bytes(tenant(), &dataset(), std::slice::from_ref(&b1));
    let est2 = estimate_ingress_bytes(tenant(), &dataset(), std::slice::from_ref(&b2));
    let can1: u64 = meter_rows(tenant(), &dataset(), std::slice::from_ref(&b1))
        .expect("m1")
        .expect("s1")
        .entries
        .iter()
        .map(|e| e.bytes)
        .sum();
    let can2: u64 = meter_rows(tenant(), &dataset(), std::slice::from_ref(&b2))
        .expect("m2")
        .expect("s2")
        .entries
        .iter()
        .map(|e| e.bytes)
        .sum();

    let summary = meter_rows(tenant(), &dataset(), &batches)
        .expect("combined meter")
        .expect("combined summary");
    let observer = PerDayObserver(Mutex::new(BTreeMap::new()));
    observer.record(tenant(), day1, est1);
    observer.record(tenant(), day2, est2);
    reconcile_live_generation_ingress(&observer, tenant(), &dataset(), &batches, &summary);

    let totals = observer.0.lock().expect("lock");
    assert_eq!(
        totals.get(&PerDayObserver::day(day1)),
        Some(&can1.cast_signed())
    );
    assert_eq!(
        totals.get(&PerDayObserver::day(day2)),
        Some(&can2.cast_signed())
    );
}
